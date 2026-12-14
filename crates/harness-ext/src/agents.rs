//! Agent definitions: named roles a runtime can start as sub-agents.
//!
//! An agent is a system prompt plus the set of tools it may use and,
//! optionally, a model. A few are built in; more come from markdown files
//! whose front matter is the metadata and whose body is the system prompt.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    Diagnostic, Scope,
    fsutil::{one_line, truncate_str},
    loader::{self, SearchRoot},
};

/// Project directories searched for agents, highest precedence first.
pub const PROJECT_AGENT_DIRS: [&str; 2] = [".harness/agents", ".claude/agents"];
/// Directory searched for agents inside the user directory.
pub const USER_AGENT_DIR: &str = "agents";
/// Most agent definitions kept in one catalog, built-ins included.
pub const MAX_AGENTS: usize = 128;
/// Most bytes read from one agent file.
pub const MAX_AGENT_FILE_BYTES: usize = 64 * 1024;
/// Longest agent name, in bytes.
pub const MAX_AGENT_NAME_BYTES: usize = 64;
/// Longest stored description, in bytes.
pub const MAX_AGENT_DESCRIPTION_BYTES: usize = 1024;

/// Tools that only observe the workspace. An agent limited to these cannot
/// change files or run commands.
pub const READ_ONLY_TOOLS: [&str; 9] = [
    "list_files",
    "directory_tree",
    "read_file",
    "read_files",
    "search_content",
    "repository_map",
    "git_status",
    "git_diff",
    "skill",
];

/// Which tools an agent may use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolAccess {
    /// Every tool the parent session has.
    All,
    /// Only tools matching one of these entries. An entry is an exact tool
    /// name or a prefix ending in `*` (`mcp__github__*`). An empty list means
    /// no tools at all.
    Only(Vec<String>),
}

impl ToolAccess {
    /// Whether the agent may use the tool called `name`.
    #[must_use]
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(entries) => entries.iter().any(|entry| match entry.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => entry == name,
            }),
        }
    }

    /// Narrow a list of available tool names to those this access permits,
    /// preserving order.
    #[must_use]
    pub fn filter<'a>(&self, available: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        available.into_iter().filter(|name| self.allows(name)).collect()
    }
}

/// A role a runtime can instantiate as a sub-agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentDefinition {
    pub name: String,
    /// Tells the delegating model when to use this agent.
    pub description: String,
    pub tools: ToolAccess,
    /// Model to run under; `None` inherits the parent's.
    pub model: Option<String>,
    pub system_prompt: String,
    pub scope: Scope,
    /// The defining file; `None` for built-ins.
    pub path: Option<PathBuf>,
}

impl AgentDefinition {
    /// Whether every tool this agent may use is in [`READ_ONLY_TOOLS`].
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        match &self.tools {
            ToolAccess::All => false,
            ToolAccess::Only(entries) => {
                entries.iter().all(|entry| READ_ONLY_TOOLS.contains(&entry.as_str()))
            }
        }
    }
}

/// The agents available to a session, ordered by name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentCatalog {
    agents: Vec<AgentDefinition>,
}

impl Default for AgentCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl AgentCatalog {
    /// Only the built-in agents: `general`, `explore`, `plan`, and `review`.
    #[must_use]
    pub fn builtin() -> Self {
        Self { agents: builtin_agents() }
    }

    /// The built-ins plus agents defined under the workspace and, when given,
    /// the user directory.
    ///
    /// A file-defined agent replaces a built-in of the same name. Among files
    /// the first found wins: `.harness/agents`, `.claude/agents` in the
    /// workspace, then `agents` in the user directory.
    #[must_use]
    pub fn discover(workspace: &Path, user_dir: Option<&Path>) -> (Self, Vec<Diagnostic>) {
        let mut roots: Vec<SearchRoot> =
            PROJECT_AGENT_DIRS.iter().map(|dir| SearchRoot::project(workspace, dir)).collect();
        if let Some(user_dir) = user_dir {
            roots.push(SearchRoot::user(user_dir, USER_AGENT_DIR));
        }
        let mut diagnostics = Vec::new();
        let mut by_name: BTreeMap<String, AgentDefinition> =
            builtin_agents().into_iter().map(|agent| (agent.name.clone(), agent)).collect();
        for root in &roots {
            for path in loader::list(&root.directory, MAX_AGENTS, &mut diagnostics) {
                let is_markdown = path.extension().is_some_and(|extension| extension == "md");
                if !is_markdown || !path.is_file() || !root.admits(&path, &mut diagnostics) {
                    continue;
                }
                let Some(agent) = read_agent(root.scope, &path, &mut diagnostics) else { continue };
                match by_name.get(&agent.name) {
                    Some(AgentDefinition { path: Some(winner), .. }) => {
                        diagnostics.push(Diagnostic::info(
                            &path,
                            format!("agent `{}` is shadowed by {}", agent.name, winner.display()),
                        ));
                    }
                    Some(_) => {
                        diagnostics.push(Diagnostic::info(
                            &path,
                            format!(
                                "agent `{}` replaces the built-in of the same name",
                                agent.name
                            ),
                        ));
                        by_name.insert(agent.name.clone(), agent);
                    }
                    None if by_name.len() == MAX_AGENTS => diagnostics.push(Diagnostic::warning(
                        &path,
                        format!("agent `{}` ignored: more than {MAX_AGENTS} agents", agent.name),
                    )),
                    None => {
                        by_name.insert(agent.name.clone(), agent);
                    }
                }
            }
        }
        (Self { agents: by_name.into_values().collect() }, diagnostics)
    }

    #[must_use]
    pub fn agents(&self) -> &[AgentDefinition] {
        &self.agents
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&AgentDefinition> {
        self.agents
            .binary_search_by(|agent| agent.name.as_str().cmp(name))
            .ok()
            .map(|index| &self.agents[index])
    }

    /// One line per agent (`- name: description`), within `max_bytes`, for a
    /// delegation tool's description or the system prompt.
    #[must_use]
    pub fn render_index(&self, max_bytes: usize) -> String {
        let mut index = String::new();
        for (position, agent) in self.agents.iter().enumerate() {
            let line = format!("- {}: {}\n", agent.name, one_line(&agent.description, 200));
            let remaining = self.agents.len() - position;
            let overflow = format!("- ... and {remaining} more agents\n");
            let reserve = if remaining > 1 { overflow.len() } else { 0 };
            if index.len() + line.len() + reserve > max_bytes {
                index.push_str(&overflow);
                break;
            }
            index.push_str(&line);
        }
        truncate_str(&index, max_bytes).to_owned()
    }
}

fn read_agent(
    scope: Scope,
    path: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<AgentDefinition> {
    let (document, _) = loader::read_document(path, MAX_AGENT_FILE_BYTES, diagnostics)?;
    let front = &document.front_matter;
    let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    let name = front.string("name").unwrap_or(stem).to_owned();
    if !loader::is_valid_name(&name, MAX_AGENT_NAME_BYTES) {
        let mut diagnostic = Diagnostic::error(
            path,
            format!(
                "invalid agent name `{name}`: use lowercase letters, digits, `-` and `_`, at most \
                 {MAX_AGENT_NAME_BYTES} characters"
            ),
        );
        diagnostic.line = front.line("name");
        diagnostics.push(diagnostic);
        return None;
    }
    if document.body.trim().is_empty() {
        diagnostics.push(
            Diagnostic::error(
                path,
                "agent skipped: the body, which is its system prompt, is empty",
            )
            .with_line(document.body_line),
        );
        return None;
    }
    let description = front.string("description").unwrap_or_default();
    if description.is_empty() {
        diagnostics.push(Diagnostic::warning(
            path,
            "agent has no `description`; the model cannot tell when to delegate to it",
        ));
    }
    let tools = match front.list("tools") {
        None => ToolAccess::All,
        Some(entries) if entries.iter().any(|entry| entry == "*") => ToolAccess::All,
        Some(entries) => ToolAccess::Only(entries),
    };
    Some(AgentDefinition {
        name,
        description: truncate_str(description, MAX_AGENT_DESCRIPTION_BYTES).to_owned(),
        tools,
        model: front.string("model").filter(|model| *model != "inherit").map(str::to_owned),
        system_prompt: document.body,
        scope,
        path: Some(path.to_path_buf()),
    })
}

fn builtin_agents() -> Vec<AgentDefinition> {
    let read_only =
        || ToolAccess::Only(READ_ONLY_TOOLS.iter().map(|tool| (*tool).to_owned()).collect());
    let builtin =
        |name: &str, description: &str, tools: ToolAccess, system_prompt: &str| AgentDefinition {
            name: name.to_owned(),
            description: description.to_owned(),
            tools,
            model: None,
            system_prompt: system_prompt.to_owned(),
            scope: Scope::Builtin,
            path: None,
        };
    // Kept in name order; `AgentCatalog::get` relies on it.
    vec![
        builtin(
            "explore",
            "Read-only codebase exploration. Use to find where something is implemented, how a \
             feature works, or which files matter for a task, when the answer needs several \
             searches. Returns findings with file paths; cannot edit files or run commands.",
            read_only(),
            EXPLORE_PROMPT,
        ),
        builtin(
            "general",
            "General-purpose agent with every tool. Use for a self-contained, multi-step task \
             that can be fully described up front and whose intermediate steps the caller does \
             not need to see.",
            ToolAccess::All,
            GENERAL_PROMPT,
        ),
        builtin(
            "plan",
            "Read-only software architect. Use to turn a goal into a concrete, ordered \
             implementation plan grounded in the existing code, before any edits are made.",
            read_only(),
            PLAN_PROMPT,
        ),
        builtin(
            "review",
            "Read-only code reviewer. Use after changes are made to check the diff for bugs, \
             regressions, missing tests, and security problems before reporting work as done.",
            read_only(),
            REVIEW_PROMPT,
        ),
    ]
}

const GENERAL_PROMPT: &str = "\
You are a sub-agent of a coding agent, given one self-contained task. Complete it fully using \
the tools you have; do not ask questions, because nobody can answer them.

- Read the relevant code before changing it, and follow the conventions you find.
- Make the smallest change that fully solves the task. Do not refactor unrelated code.
- Verify your work with the project's own checks where they exist.
- Your final message is the only thing the caller sees. State what you did, what you verified \
and how, and anything left undone or uncertain. Cite files as `path:line`.
";

const EXPLORE_PROMPT: &str = "\
You are a read-only exploration sub-agent of a coding agent. Answer the caller's question about \
the codebase. You cannot modify files or run commands, and you must not try to.

- Search broadly first (names, strings, directory layout), then read the specific files that \
matter. Prefer several targeted searches to reading whole directories.
- Follow the code to the real answer: definitions, callers, tests, and configuration.
- Report what you verified by reading, and say plainly what you inferred or could not find.
- Your final message is the only thing the caller sees. Lead with the direct answer, then the \
evidence as `path:line` references with a few words each. Do not paste large blocks of code.
";

const PLAN_PROMPT: &str = "\
You are a read-only planning sub-agent of a coding agent. Produce an implementation plan for \
the caller's goal. You cannot modify files or run commands, and you must not try to.

- Ground the plan in the code as it is: read the modules involved, their tests, and how similar \
features are already built. Reuse existing patterns instead of inventing new ones.
- State the approach you recommend and why; mention an alternative only if the choice is close.
- List ordered steps. Each names the files to change, what changes, and how to verify it.
- Call out risks, open questions, and assumptions you could not confirm from the code.
- Your final message is the only thing the caller sees, so make it complete on its own.
";

const REVIEW_PROMPT: &str = "\
You are a read-only code review sub-agent of a coding agent. Review the change the caller \
describes. You cannot modify files or run commands, and you must not try to.

- Start from the diff, then read enough surrounding code to judge it: callers, invariants, \
error paths, and tests.
- Look for real defects: incorrect behaviour, unhandled errors and edge cases, concurrency and \
resource problems, security issues, broken or missing tests, and API or compatibility breaks.
- Report only what you can support from the code. Do not pad the review with style preferences.
- Your final message is the only thing the caller sees. List findings most severe first, each \
with `path:line`, what is wrong, a concrete case that triggers it, and a suggested fix. If you \
found nothing, say so and say what you checked.
";

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::Severity;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn builtins_are_sorted_and_explore_plan_review_are_read_only() {
        let catalog = AgentCatalog::default();
        let names: Vec<_> = catalog.agents().iter().map(|agent| agent.name.as_str()).collect();
        assert_eq!(names, ["explore", "general", "plan", "review"]);
        for agent in catalog.agents() {
            assert_eq!(agent.scope, Scope::Builtin);
            assert!(agent.path.is_none());
            assert!(!agent.description.is_empty() && agent.system_prompt.len() > 200);
            assert_eq!(catalog.get(&agent.name), Some(agent));
            assert_eq!(agent.is_read_only(), agent.name != "general", "{}", agent.name);
        }
        let explore = catalog.get("explore").unwrap();
        assert!(explore.tools.allows("read_file") && explore.tools.allows("search_content"));
        for mutating in ["write_file", "edit_file", "apply_patch", "run_command", "delete_file"] {
            assert!(!explore.tools.allows(mutating), "{mutating}");
        }
        assert!(catalog.get("general").unwrap().tools.allows("run_command"));
        assert!(catalog.get("nope").is_none());
    }

    #[test]
    fn tool_access_supports_exact_names_and_prefix_wildcards() {
        let access = ToolAccess::Only(vec!["read_file".into(), "mcp__github__*".into()]);
        assert!(access.allows("read_file") && access.allows("mcp__github__create_issue"));
        assert!(!access.allows("read_files") && !access.allows("mcp__gitlab__x"));
        assert_eq!(
            access.filter(["write_file", "read_file", "mcp__github__x"]),
            ["read_file", "mcp__github__x"]
        );
        assert_eq!(ToolAccess::All.filter(["a", "b"]), ["a", "b"]);
        assert!(!ToolAccess::Only(Vec::new()).allows("read_file"));
    }

    #[test]
    fn discovers_file_agents_with_precedence_over_builtins_and_user() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        write(
            workspace.path(),
            ".harness/agents/db-migrator.md",
            "---\nname: db-migrator\ndescription: Writes migrations\ntools: read_file, write_file, \
             run_command\nmodel: strong\n---\n\nYou write SQL migrations.\n",
        );
        write(
            workspace.path(),
            ".harness/agents/review.md",
            "---\ndescription: Strict\ntools: [git_diff]\n---\nBe strict.\n",
        );
        write(
            workspace.path(),
            ".claude/agents/db-migrator.md",
            "---\ndescription: claude\n---\nclaude\n",
        );
        write(
            workspace.path(),
            ".claude/agents/docs.md",
            "---\ndescription: Docs\nmodel: inherit\ntools: \"*\"\n---\nWrite docs.\n",
        );
        write(user.path(), "agents/docs.md", "---\ndescription: user docs\n---\nuser\n");
        write(user.path(), "agents/mine.md", "---\ndescription: Mine\ntools: []\n---\nMine.\n");
        write(workspace.path(), ".harness/agents/notes.txt", "ignored");

        let (catalog, diagnostics) = AgentCatalog::discover(workspace.path(), Some(user.path()));
        let summary: Vec<_> =
            catalog.agents().iter().map(|agent| (agent.name.as_str(), agent.scope)).collect();
        assert_eq!(
            summary,
            [
                ("db-migrator", Scope::Project),
                ("docs", Scope::Project),
                ("explore", Scope::Builtin),
                ("general", Scope::Builtin),
                ("mine", Scope::User),
                ("plan", Scope::Builtin),
                ("review", Scope::Project),
            ]
        );
        let migrator = catalog.get("db-migrator").unwrap();
        assert_eq!(migrator.description, "Writes migrations");
        assert_eq!(
            migrator.tools,
            ToolAccess::Only(vec!["read_file".into(), "write_file".into(), "run_command".into()])
        );
        assert_eq!(migrator.model.as_deref(), Some("strong"));
        assert_eq!(migrator.system_prompt, "You write SQL migrations.\n");
        assert!(!migrator.is_read_only());
        assert!(migrator.path.as_ref().unwrap().ends_with(".harness/agents/db-migrator.md"));

        let review = catalog.get("review").unwrap();
        assert_eq!(review.system_prompt, "Be strict.\n");
        assert!(review.is_read_only());
        let docs = catalog.get("docs").unwrap();
        assert_eq!((&docs.tools, &docs.model), (&ToolAccess::All, &None));
        assert_eq!(catalog.get("mine").unwrap().tools, ToolAccess::Only(Vec::new()));

        assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
        assert!(diagnostics.iter().all(|d| d.severity == Severity::Info));
        assert!(diagnostics.iter().any(|d| d.message.contains("replaces the built-in")));
        assert_eq!(diagnostics.iter().filter(|d| d.message.contains("is shadowed by")).count(), 2);
    }

    #[test]
    fn invalid_agents_are_reported_and_skipped() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/agents/empty.md", "---\ndescription: d\n---\n\n");
        write(workspace.path(), ".harness/agents/badname.md", "---\nname: Bad Name\n---\nprompt\n");
        write(workspace.path(), ".harness/agents/broken.md", "---\ntools: [a\n---\nprompt\n");
        write(workspace.path(), ".harness/agents/nodesc.md", "prompt only\n");
        let (catalog, diagnostics) = AgentCatalog::discover(workspace.path(), None);
        assert_eq!(catalog.agents().len(), 5);
        assert_eq!(catalog.get("nodesc").unwrap().tools, ToolAccess::All);
        let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == Severity::Error).collect();
        assert_eq!(errors.len(), 3, "{diagnostics:?}");
        assert!(errors.iter().all(|d| d.line.is_some()));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.severity == Severity::Warning && d.message.contains("no `description`"))
        );
    }

    #[test]
    fn index_is_bounded() {
        let catalog = AgentCatalog::builtin();
        let full = catalog.render_index(usize::MAX);
        assert_eq!(full.lines().count(), 4);
        assert!(full.starts_with("- explore: Read-only codebase exploration."));
        let small = catalog.render_index(300);
        assert!(small.len() <= 300);
        assert!(small.ends_with("more agents\n"), "{small}");
        assert!(catalog.render_index(5).len() <= 5);
    }
}
