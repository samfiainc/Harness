//! Skills: reusable instruction bundles discovered on disk and loaded on demand.
//!
//! A skill is a directory containing a `SKILL.md` file, optionally with other
//! bundled files beside it. Only the name and a one-line description of each
//! skill go into the system prompt (the [index](SkillCatalog::render_index));
//! the full body enters the context only when the model asks for it through
//! the [`SkillTool`]. This is progressive disclosure: many skills cost few
//! tokens until one is used.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::{
    Diagnostic, Scope,
    fsutil::{one_line, truncate_str},
    loader::{self, SearchRoot},
};

/// File that defines a skill inside its directory.
pub const SKILL_FILE_NAME: &str = "SKILL.md";
/// Most skills kept in one catalog.
pub const MAX_SKILLS: usize = 256;
/// Most bytes read from one `SKILL.md`.
pub const MAX_SKILL_FILE_BYTES: usize = 64 * 1024;
/// Longest skill name, in bytes.
pub const MAX_SKILL_NAME_BYTES: usize = 64;
/// Longest stored description, in bytes.
pub const MAX_SKILL_DESCRIPTION_BYTES: usize = 1024;
/// Longest description shown on one index line, in bytes.
pub const MAX_INDEX_DESCRIPTION_BYTES: usize = 200;
/// Default budget for the rendered index, in bytes.
pub const DEFAULT_SKILL_INDEX_BYTES: usize = 8 * 1024;
/// Most bundled files listed when a skill is loaded.
pub const MAX_BUNDLED_FILES: usize = 200;
/// Deepest directory level searched for bundled files.
pub const MAX_BUNDLED_DEPTH: usize = 4;

/// Project directories searched for skills, highest precedence first.
pub const PROJECT_SKILL_DIRS: [&str; 3] = [".harness/skills", ".claude/skills", ".agents/skills"];
/// Directory searched for skills inside the user directory.
pub const USER_SKILL_DIR: &str = "skills";

/// Metadata for one discovered skill. The body is read by
/// [`SkillCatalog::load`], not kept in memory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Tools the skill asks to be allowed while it is active. Empty means the
    /// skill expresses no preference.
    pub allowed_tools: Vec<String>,
    /// Model the skill asks to run under, if any.
    pub model: Option<String>,
    pub scope: Scope,
    /// The skill's directory.
    pub directory: PathBuf,
    /// The `SKILL.md` file.
    pub path: PathBuf,
}

/// A skill's full content, read on demand.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedSkill {
    pub skill: Skill,
    /// Markdown body without front matter.
    pub body: String,
    /// Whether the body was cut at [`MAX_SKILL_FILE_BYTES`].
    pub truncated: bool,
    /// Other files in the skill directory, as `/`-separated paths relative to
    /// it, in name order.
    pub files: Vec<String>,
    /// Whether `files` omits entries because of a count or depth limit.
    pub files_truncated: bool,
}

#[derive(Debug, Error)]
pub enum SkillError {
    #[error("unknown skill `{name}`; available skills: {}", available_list(.available))]
    NotFound { name: String, available: Vec<String> },
    #[error("skill `{name}` could not be loaded: {message}")]
    Unreadable { name: String, message: String },
}

fn available_list(names: &[String]) -> String {
    if names.is_empty() { "(none)".to_owned() } else { names.join(", ") }
}

/// The set of skills visible to a session, ordered by name.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SkillCatalog {
    skills: Vec<Skill>,
}

impl SkillCatalog {
    /// Discover skills under the workspace and, when given, the user directory.
    ///
    /// Each immediate sub-directory of a skills directory that contains a
    /// `SKILL.md` is one skill. When two skills share a name the one found
    /// first wins, in this order: `.harness/skills`, `.claude/skills`,
    /// `.agents/skills` in the workspace, then `skills` in the user directory.
    /// Shadowed and malformed skills are reported, never fatal.
    #[must_use]
    pub fn discover(workspace: &Path, user_dir: Option<&Path>) -> (Self, Vec<Diagnostic>) {
        let mut roots: Vec<SearchRoot> =
            PROJECT_SKILL_DIRS.iter().map(|dir| SearchRoot::project(workspace, dir)).collect();
        if let Some(user_dir) = user_dir {
            roots.push(SearchRoot::user(user_dir, USER_SKILL_DIR));
        }

        let mut diagnostics = Vec::new();
        let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
        for root in &roots {
            for directory in loader::list(&root.directory, MAX_SKILLS, &mut diagnostics) {
                let path = directory.join(SKILL_FILE_NAME);
                if !path.is_file() || !root.admits(&path, &mut diagnostics) {
                    continue;
                }
                let Some(skill) = read_skill(root.scope, &directory, &path, &mut diagnostics)
                else {
                    continue;
                };
                if let Some(winner) = by_name.get(&skill.name) {
                    diagnostics.push(Diagnostic::info(
                        &path,
                        format!("skill `{}` is shadowed by {}", skill.name, winner.path.display()),
                    ));
                } else if by_name.len() == MAX_SKILLS {
                    diagnostics.push(Diagnostic::warning(
                        &path,
                        format!("skill `{}` ignored: more than {MAX_SKILLS} skills", skill.name),
                    ));
                } else {
                    by_name.insert(skill.name.clone(), skill);
                }
            }
        }
        (Self { skills: by_name.into_values().collect() }, diagnostics)
    }

    /// Build a catalog from already-constructed skills, keeping the first of
    /// any duplicated name.
    #[must_use]
    pub fn from_skills(skills: impl IntoIterator<Item = Skill>) -> Self {
        let mut by_name = BTreeMap::new();
        for skill in skills {
            by_name.entry(skill.name.clone()).or_insert(skill);
        }
        Self { skills: by_name.into_values().collect() }
    }

    #[must_use]
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills
            .binary_search_by(|skill| skill.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.skills[i])
    }

    /// Render the skill index for the system prompt within `max_bytes`.
    ///
    /// Each skill takes one line: its name and a one-line description. Skills
    /// that do not fit are counted in a final line instead of being silently
    /// dropped. Returns an empty string when there are no skills.
    #[must_use]
    pub fn render_index(&self, max_bytes: usize) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        const HEADER: &str = "# Skills\n\nSkills are instruction bundles for specific kinds of \
            task. When a task matches one, call the `skill` tool with its name to load its full \
            instructions before proceeding.\n\n";
        let mut index = String::from(HEADER);
        for (position, skill) in self.skills.iter().enumerate() {
            let description = one_line(&skill.description, MAX_INDEX_DESCRIPTION_BYTES);
            let line = format!("- {}: {description}\n", skill.name);
            let remaining = self.skills.len() - position;
            let overflow =
                format!("- ... and {remaining} more; ask for a skill by name to load it\n");
            let reserve = if remaining > 1 { overflow.len() } else { 0 };
            if index.len() + line.len() + reserve > max_bytes {
                index.push_str(&overflow);
                break;
            }
            index.push_str(&line);
        }
        truncate_str(&index, max_bytes).to_owned()
    }

    /// Read a skill's full body and list its bundled files.
    pub fn load(&self, name: &str) -> Result<LoadedSkill, SkillError> {
        let skill = self.get(name.trim()).ok_or_else(|| SkillError::NotFound {
            name: name.to_owned(),
            available: self.skills.iter().map(|skill| skill.name.clone()).collect(),
        })?;
        let mut diagnostics = Vec::new();
        let (document, truncated) = loader::read_document(
            &skill.path,
            MAX_SKILL_FILE_BYTES,
            &mut diagnostics,
        )
        .ok_or_else(|| SkillError::Unreadable {
            name: skill.name.clone(),
            message: diagnostics.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
        })?;
        let mut files = Vec::new();
        let mut files_truncated = false;
        bundled_files(&skill.directory, "", 0, &mut files, &mut files_truncated);
        Ok(LoadedSkill {
            skill: skill.clone(),
            body: document.body,
            truncated,
            files,
            files_truncated,
        })
    }
}

fn read_skill(
    scope: Scope,
    directory: &Path,
    path: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Skill> {
    let (document, _) = loader::read_document(path, MAX_SKILL_FILE_BYTES, diagnostics)?;
    let front = &document.front_matter;
    let directory_name = directory.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let name = front.string("name").unwrap_or(directory_name).to_owned();
    if !loader::is_valid_name(&name, MAX_SKILL_NAME_BYTES) {
        let mut diagnostic = Diagnostic::error(
            path,
            format!(
                "invalid skill name `{name}`: use lowercase letters, digits, `-` and `_`, at most \
                 {MAX_SKILL_NAME_BYTES} characters"
            ),
        );
        diagnostic.line = front.line("name");
        diagnostics.push(diagnostic);
        return None;
    }
    let description = match front.string("description") {
        Some(description) => description.to_owned(),
        None => {
            let fallback = one_line(
                document.body.lines().find(|line| !line.trim().is_empty()).unwrap_or(""),
                MAX_INDEX_DESCRIPTION_BYTES,
            );
            let fallback = fallback.trim_start_matches('#').trim().to_owned();
            diagnostics.push(Diagnostic::warning(
                path,
                "skill has no `description`; the model cannot tell when to use it",
            ));
            fallback
        }
    };
    if description.len() > MAX_SKILL_DESCRIPTION_BYTES {
        diagnostics.push(Diagnostic::warning(
            path,
            format!("description truncated to {MAX_SKILL_DESCRIPTION_BYTES} bytes"),
        ));
    }
    Some(Skill {
        name,
        description: truncate_str(&description, MAX_SKILL_DESCRIPTION_BYTES).to_owned(),
        allowed_tools: front.list("allowed-tools").unwrap_or_default(),
        model: front.string("model").map(str::to_owned),
        scope,
        directory: directory.to_path_buf(),
        path: path.to_path_buf(),
    })
}

/// Collect files below a skill directory without following symlinks.
fn bundled_files(
    directory: &Path,
    prefix: &str,
    depth: usize,
    files: &mut Vec<String>,
    truncated: &mut bool,
) {
    let Ok((entries, overflow)) = crate::fsutil::sorted_entries(directory, MAX_BUNDLED_FILES + 1)
    else {
        return;
    };
    *truncated |= overflow;
    for entry in entries {
        let Some(name) = entry.file_name().and_then(|name| name.to_str()) else { continue };
        let Ok(metadata) = fs::symlink_metadata(&entry) else { continue };
        let relative = format!("{prefix}{name}");
        if metadata.is_dir() {
            if depth + 1 >= MAX_BUNDLED_DEPTH {
                *truncated = true;
            } else {
                bundled_files(&entry, &format!("{relative}/"), depth + 1, files, truncated);
            }
        } else if metadata.is_file() && !(depth == 0 && name == SKILL_FILE_NAME) {
            if files.len() == MAX_BUNDLED_FILES {
                *truncated = true;
                return;
            }
            files.push(relative);
        }
    }
}

/// Name of the tool that loads a skill into context.
pub const SKILL_TOOL_NAME: &str = "skill";

/// Tool that loads a skill's full instructions by name.
#[derive(Clone, Debug)]
pub struct SkillTool {
    catalog: Arc<SkillCatalog>,
}

impl SkillTool {
    #[must_use]
    pub fn new(catalog: Arc<SkillCatalog>) -> Self {
        Self { catalog }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillArguments {
    name: String,
}

#[async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: SKILL_TOOL_NAME.to_owned(),
            description: "Load the full instructions of a skill listed in the Skills section of \
                          the system prompt. Call this before starting a task that a skill \
                          covers, then follow the returned instructions."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact skill name from the skill index."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let arguments: SkillArguments = serde_json::from_value(arguments)
            .map_err(|error| ToolError::invalid(SKILL_TOOL_NAME, error))?;
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let catalog = Arc::clone(&self.catalog);
        let loaded = tokio::task::spawn_blocking(move || catalog.load(&arguments.name))
            .await
            .map_err(|error| ToolError::Denied(format!("skill loading failed: {error}")))?
            .map_err(|error| ToolError::invalid(SKILL_TOOL_NAME, error))?;

        let mut text = format!(
            "# Skill: {}\n\nSkill directory: {}\n\n{}",
            loaded.skill.name,
            loaded.skill.directory.display(),
            loaded.body
        );
        if loaded.truncated {
            text.push_str("\n[skill instructions truncated]\n");
        }
        if !loaded.files.is_empty() {
            text.push_str("\nBundled files (paths relative to the skill directory):\n");
            for file in &loaded.files {
                text.push_str(&format!("- {file}\n"));
            }
            if loaded.files_truncated {
                text.push_str("- ... (more files not listed)\n");
            }
        }
        let fits = text.len() <= context.max_output_bytes;
        let output = truncate_str(&text, context.max_output_bytes).to_owned();
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "name": loaded.skill.name,
                "scope": loaded.skill.scope,
                "directory": loaded.skill.directory,
                "allowed_tools": loaded.skill.allowed_tools,
                "model": loaded.skill.model,
                "files": loaded.files,
            }))
            .truncated(!fits || loaded.truncated || loaded.files_truncated))
    }
}

#[cfg(test)]
mod tests {
    use harness_tools::Workspace;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::Severity;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn skill_file(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\nBody of {name}.\n")
    }

    fn fixture() -> (TempDir, TempDir) {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        write(
            workspace.path(),
            ".harness/skills/review/SKILL.md",
            &skill_file("review", "harness"),
        );
        write(workspace.path(), ".claude/skills/review/SKILL.md", &skill_file("review", "claude"));
        write(workspace.path(), ".claude/skills/deploy/SKILL.md", &skill_file("deploy", "claude"));
        write(workspace.path(), ".agents/skills/deploy/SKILL.md", &skill_file("deploy", "agents"));
        write(workspace.path(), ".agents/skills/lint/SKILL.md", &skill_file("lint", "agents"));
        write(user.path(), "skills/lint/SKILL.md", &skill_file("lint", "user"));
        write(user.path(), "skills/notes/SKILL.md", &skill_file("notes", "user"));
        (workspace, user)
    }

    #[test]
    fn discovers_all_roots_with_project_precedence_and_reports_shadowing() {
        let (workspace, user) = fixture();
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), Some(user.path()));
        let summary: Vec<_> = catalog
            .skills()
            .iter()
            .map(|skill| (skill.name.as_str(), skill.description.as_str(), skill.scope))
            .collect();
        assert_eq!(
            summary,
            [
                ("deploy", "claude", Scope::Project),
                ("lint", "agents", Scope::Project),
                ("notes", "user", Scope::User),
                ("review", "harness", Scope::Project),
            ]
        );
        assert_eq!(diagnostics.len(), 3);
        assert!(diagnostics.iter().all(|d| d.severity == Severity::Info));
        assert!(diagnostics[0].message.contains("skill `review` is shadowed by"));
        assert!(diagnostics[2].path.as_ref().unwrap().starts_with(user.path()));
    }

    #[test]
    fn missing_directories_yield_an_empty_catalog() {
        let workspace = tempdir().unwrap();
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), None);
        assert!(catalog.is_empty());
        assert_eq!(catalog.len(), 0);
        assert!(diagnostics.is_empty());
        assert_eq!(catalog.render_index(DEFAULT_SKILL_INDEX_BYTES), "");
    }

    #[test]
    fn parses_optional_metadata_and_defaults_name_to_directory() {
        let workspace = tempdir().unwrap();
        write(
            workspace.path(),
            ".harness/skills/pdf-tools/SKILL.md",
            "---\ndescription: Work with PDFs\nallowed-tools: read_file, run_command(pdftotext:*)\n\
             model: fast\n---\nUse pdftotext.\n",
        );
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), None);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let skill = catalog.get("pdf-tools").unwrap();
        assert_eq!(skill.allowed_tools, ["read_file", "run_command(pdftotext:*)"]);
        assert_eq!(skill.model.as_deref(), Some("fast"));
        assert!(catalog.get("pdf").is_none());
    }

    #[test]
    fn bad_skills_are_reported_and_skipped() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/skills/broken/SKILL.md", "---\nname: broken\n");
        write(workspace.path(), ".harness/skills/Bad Name/SKILL.md", "no front matter\n");
        write(workspace.path(), ".harness/skills/named/SKILL.md", "---\nname: Not Valid\n---\n");
        write(
            workspace.path(),
            ".harness/skills/nodesc/SKILL.md",
            "---\nname: nodesc\n---\n# Does X\n",
        );
        write(workspace.path(), ".harness/skills/not-a-skill/README.md", "ignored");
        write(workspace.path(), ".harness/skills/stray.md", "ignored");
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), None);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.get("nodesc").unwrap().description, "Does X");
        let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == Severity::Error).collect();
        assert_eq!(errors.len(), 3, "{diagnostics:?}");
        assert!(errors.iter().any(|d| d.message.contains("never closed") && d.line == Some(1)));
        assert!(errors.iter().any(|d| d.message.contains("`Not Valid`") && d.line == Some(2)));
        assert!(diagnostics.iter().any(|d| d.severity == Severity::Warning));
    }

    #[test]
    fn long_descriptions_are_bounded() {
        let workspace = tempdir().unwrap();
        let long = "word ".repeat(400);
        write(workspace.path(), ".harness/skills/big/SKILL.md", &skill_file("big", &long));
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), None);
        assert_eq!(catalog.get("big").unwrap().description.len(), MAX_SKILL_DESCRIPTION_BYTES);
        assert!(diagnostics[0].message.contains("description truncated"));
        let index = catalog.render_index(DEFAULT_SKILL_INDEX_BYTES);
        let line = index.lines().find(|line| line.starts_with("- big: ")).unwrap();
        assert!(line.len() <= "- big: ".len() + MAX_INDEX_DESCRIPTION_BYTES);
        assert!(line.ends_with("..."));
    }

    #[cfg(unix)]
    #[test]
    fn project_skills_may_not_escape_the_workspace_but_user_skills_may_link() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        write(outside.path(), "shared/SKILL.md", &skill_file("shared", "outside"));
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        fs::create_dir_all(workspace.path().join(".harness/skills")).unwrap();
        fs::create_dir_all(user.path().join("skills")).unwrap();
        symlink(outside.path().join("shared"), workspace.path().join(".harness/skills/shared"))
            .unwrap();
        let (catalog, diagnostics) = SkillCatalog::discover(workspace.path(), None);
        assert!(catalog.is_empty());
        assert!(diagnostics[0].message.contains("outside the workspace"));

        symlink(outside.path().join("shared"), user.path().join("skills/shared")).unwrap();
        let (catalog, _) = SkillCatalog::discover(workspace.path(), Some(user.path()));
        assert_eq!(catalog.get("shared").unwrap().scope, Scope::User);
    }

    #[test]
    fn index_lists_names_and_one_line_descriptions() {
        let (workspace, user) = fixture();
        let (catalog, _) = SkillCatalog::discover(workspace.path(), Some(user.path()));
        let index = catalog.render_index(DEFAULT_SKILL_INDEX_BYTES);
        assert!(index.starts_with("# Skills\n\n"));
        assert!(
            index.ends_with("- deploy: claude\n- lint: agents\n- notes: user\n- review: harness\n")
        );
        assert!(!index.contains("Body of"));
    }

    #[test]
    fn index_respects_its_budget_and_counts_what_it_omits() {
        let skills = (0..50).map(|i| Skill {
            name: format!("skill-{i:02}"),
            description: "does a thing that takes some words to describe".into(),
            allowed_tools: Vec::new(),
            model: None,
            scope: Scope::User,
            directory: PathBuf::from("/nowhere"),
            path: PathBuf::from("/nowhere/SKILL.md"),
        });
        let catalog = SkillCatalog::from_skills(skills);
        let full = catalog.render_index(usize::MAX);
        assert_eq!(full.lines().filter(|line| line.starts_with("- skill-")).count(), 50);
        assert!(!full.contains("more;"));

        let budget = 1024;
        let index = catalog.render_index(budget);
        assert!(index.len() <= budget);
        let listed = index.lines().filter(|line| line.starts_with("- skill-")).count();
        assert!(listed > 0 && listed < 50);
        assert!(index.ends_with(&format!(
            "- ... and {} more; ask for a skill by name to load it\n",
            50 - listed
        )));
        assert!(catalog.render_index(10).len() <= 10);
    }

    #[test]
    fn load_returns_body_and_bundled_files() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/skills/pdf/SKILL.md", &skill_file("pdf", "PDFs"));
        write(workspace.path(), ".harness/skills/pdf/scripts/extract.py", "print()");
        write(workspace.path(), ".harness/skills/pdf/REFERENCE.md", "ref");
        write(workspace.path(), ".harness/skills/pdf/a/b/c/d/too-deep.txt", "x");
        let (catalog, _) = SkillCatalog::discover(workspace.path(), None);
        let loaded = catalog.load(" pdf ").unwrap();
        assert_eq!(loaded.body, "Body of pdf.\n");
        assert!(!loaded.truncated);
        assert_eq!(loaded.files, ["REFERENCE.md", "scripts/extract.py"]);
        assert!(loaded.files_truncated);
    }

    #[test]
    fn load_bounds_the_body_and_file_listing() {
        let workspace = tempdir().unwrap();
        let body = "x".repeat(MAX_SKILL_FILE_BYTES * 2);
        write(
            workspace.path(),
            ".harness/skills/huge/SKILL.md",
            &format!("---\nname: huge\ndescription: d\n---\n{body}"),
        );
        for i in 0..MAX_BUNDLED_FILES + 5 {
            write(workspace.path(), &format!(".harness/skills/huge/f{i:04}.txt"), "");
        }
        let (catalog, _) = SkillCatalog::discover(workspace.path(), None);
        let loaded = catalog.load("huge").unwrap();
        assert!(loaded.truncated);
        assert!(loaded.body.len() <= MAX_SKILL_FILE_BYTES);
        assert_eq!(loaded.files.len(), MAX_BUNDLED_FILES);
        assert!(loaded.files_truncated);
    }

    #[test]
    fn load_errors_are_actionable() {
        let (workspace, _) = fixture();
        let (catalog, _) = SkillCatalog::discover(workspace.path(), None);
        let error = catalog.load("nope").unwrap_err();
        assert_eq!(
            error.to_string(),
            "unknown skill `nope`; available skills: deploy, lint, review"
        );
        fs::remove_file(workspace.path().join(".harness/skills/review/SKILL.md")).unwrap();
        let error = catalog.load("review").unwrap_err();
        assert!(matches!(error, SkillError::Unreadable { .. }), "{error}");
        assert!(SkillCatalog::default().load("x").unwrap_err().to_string().ends_with("(none)"));
    }

    fn tool(workspace: &Path) -> (SkillTool, ToolContext) {
        let (catalog, _) = SkillCatalog::discover(workspace, None);
        (SkillTool::new(Arc::new(catalog)), ToolContext::new(Workspace::new(workspace).unwrap()))
    }

    #[tokio::test]
    async fn tool_loads_a_skill_into_context() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/skills/pdf/SKILL.md", &skill_file("pdf", "PDFs"));
        write(workspace.path(), ".harness/skills/pdf/extract.py", "");
        let (tool, context) = tool(workspace.path());
        assert_eq!(tool.spec().name, "skill");
        let output = tool.execute(json!({"name": "pdf"}), &context).await.unwrap();
        assert!(output.output.starts_with("# Skill: pdf\n\nSkill directory: "));
        assert!(output.output.contains("Body of pdf.\n"));
        assert!(output.output.ends_with("- extract.py\n"));
        assert!(!output.truncated);
        assert_eq!(output.structured["name"], "pdf");
        assert_eq!(output.structured["scope"], "project");
        assert_eq!(output.structured["files"], json!(["extract.py"]));
    }

    #[tokio::test]
    async fn tool_rejects_bad_arguments_unknown_skills_and_cancellation() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/skills/pdf/SKILL.md", &skill_file("pdf", "PDFs"));
        let (tool, context) = tool(workspace.path());
        let error = tool.execute(json!({"nam": "pdf"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::InvalidArguments { .. }));
        let error = tool.execute(json!({"name": "docx"}), &context).await.unwrap_err();
        assert!(error.to_string().contains("available skills: pdf"), "{error}");
        context.cancellation.cancel();
        let error = tool.execute(json!({"name": "pdf"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[tokio::test]
    async fn tool_output_respects_the_context_limit() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/skills/pdf/SKILL.md", &skill_file("pdf", "PDFs"));
        let (tool, mut context) = tool(workspace.path());
        context.max_output_bytes = 16;
        let output = tool.execute(json!({"name": "pdf"}), &context).await.unwrap();
        assert_eq!(output.output, "# Skill: pdf\n\nSk");
        assert!(output.truncated);
    }
}
