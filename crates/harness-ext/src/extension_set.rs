//! One-call loading of every extension kind.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    AgentCatalog, CommandCatalog, Diagnostic, ExtEnv, Instructions, Severity, SkillCatalog,
    SkillTool,
    hooks::{HookConfig, HookRunner},
    memory::InstructionLimits,
    skills::DEFAULT_SKILL_INDEX_BYTES,
};

/// Where to load extensions from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadOptions {
    /// The project root.
    pub workspace: PathBuf,
    /// The directory the session works in, inside the workspace. Nested
    /// instruction files between the root and here apply.
    pub cwd: PathBuf,
    /// The user's personal directory, or `None` to load project files only.
    pub user_dir: Option<PathBuf>,
    pub instruction_limits: InstructionLimits,
}

/// Everything a user and a project have customised, loaded together.
#[derive(Clone, Debug)]
pub struct ExtensionSet {
    pub workspace: PathBuf,
    pub user_dir: Option<PathBuf>,
    pub skills: Arc<SkillCatalog>,
    pub commands: CommandCatalog,
    pub agents: AgentCatalog,
    pub hooks: HookConfig,
    pub instructions: Instructions,
    /// Every non-fatal problem found, grouped by kind in the order skills,
    /// commands, agents, hooks, instructions.
    pub diagnostics: Vec<Diagnostic>,
    env: ExtEnv,
}

impl ExtensionSet {
    /// Load skills, commands, agents, hooks, and instructions concurrently.
    ///
    /// `user_dir` overrides the user directory; when `None` it comes from
    /// `env` (`$HARNESS_HOME`, else `$HOME/.harness`), and when `env` names
    /// none either only project files are loaded.
    ///
    /// This never fails: a file that cannot be used is skipped and described
    /// in [`diagnostics`](Self::diagnostics), so one bad file cannot stop a
    /// session from starting.
    pub async fn load(workspace: &Path, user_dir: Option<&Path>, env: &ExtEnv) -> Self {
        let options = LoadOptions {
            workspace: workspace.to_path_buf(),
            cwd: workspace.to_path_buf(),
            user_dir: user_dir.map(Path::to_path_buf).or_else(|| env.user_dir()),
            instruction_limits: InstructionLimits::default(),
        };
        Self::load_with(options, env).await
    }

    /// Load with explicit options, for a session whose current directory is
    /// below the workspace root or that needs different instruction budgets.
    pub async fn load_with(options: LoadOptions, env: &ExtEnv) -> Self {
        let LoadOptions { workspace, cwd, user_dir, instruction_limits } = options;
        // Discovery is blocking filesystem work; each kind runs on the
        // blocking pool so they proceed in parallel off the async workers.
        let roots = || (workspace.clone(), user_dir.clone());
        let skills = {
            let (workspace, user_dir) = roots();
            spawn("skills", move || SkillCatalog::discover(&workspace, user_dir.as_deref()))
        };
        let commands = {
            let (workspace, user_dir) = roots();
            spawn("commands", move || CommandCatalog::discover(&workspace, user_dir.as_deref()))
        };
        let agents = {
            let (workspace, user_dir) = roots();
            spawn("agents", move || AgentCatalog::discover(&workspace, user_dir.as_deref()))
        };
        let hooks = {
            let (workspace, user_dir) = roots();
            spawn("hooks", move || HookConfig::load(&workspace, user_dir.as_deref()))
        };
        let instructions = {
            let (workspace, user_dir) = roots();
            spawn("instructions", move || {
                Instructions::load_with_limits(
                    &workspace,
                    &cwd,
                    user_dir.as_deref(),
                    instruction_limits,
                )
            })
        };
        let (skills, commands, agents, hooks, instructions) =
            tokio::join!(skills, commands, agents, hooks, instructions);

        let mut diagnostics = Vec::new();
        let set = Self {
            skills: Arc::new(take(skills, &mut diagnostics)),
            commands: take(commands, &mut diagnostics),
            agents: take(agents, &mut diagnostics),
            hooks: take(hooks, &mut diagnostics),
            instructions: take(instructions, &mut diagnostics),
            diagnostics: Vec::new(),
            workspace,
            user_dir,
            env: env.clone(),
        };
        for diagnostic in &diagnostics {
            match diagnostic.severity {
                Severity::Info => tracing::debug!(%diagnostic, "extension diagnostic"),
                Severity::Warning | Severity::Error => {
                    tracing::warn!(%diagnostic, "extension diagnostic");
                }
            }
        }
        Self { diagnostics, ..set }
    }

    /// The tool that loads a skill by name, or `None` when there are no
    /// skills and the tool would only waste prompt space.
    #[must_use]
    pub fn skill_tool(&self) -> Option<SkillTool> {
        (!self.skills.is_empty()).then(|| SkillTool::new(Arc::clone(&self.skills)))
    }

    /// A hook runner over the loaded configuration. Project hooks stay
    /// disabled until `trusted_project_fingerprint` equals
    /// [`HookConfig::project_fingerprint`]; pass what the user last approved
    /// for this workspace, or `None`.
    #[must_use]
    pub fn hook_runner(&self, trusted_project_fingerprint: Option<&str>) -> HookRunner {
        let runner = HookRunner::new(self.hooks.clone(), &self.workspace, self.env.clone());
        match trusted_project_fingerprint {
            Some(fingerprint) => runner.trust_project(fingerprint),
            None => runner,
        }
    }

    /// The text to append to the base system prompt: the instruction files
    /// followed by the skill index. Empty when there is neither.
    #[must_use]
    pub fn system_prompt_sections(&self) -> String {
        let sections =
            [self.instructions.render(), self.skills.render_index(DEFAULT_SKILL_INDEX_BYTES)];
        sections
            .iter()
            .map(|section| section.trim_end())
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Whether any diagnostic is an error, meaning some file was unusable.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|diagnostic| diagnostic.severity == Severity::Error)
    }
}

fn take<T>((value, found): (T, Vec<Diagnostic>), diagnostics: &mut Vec<Diagnostic>) -> T {
    diagnostics.extend(found);
    value
}

/// Run a loader on the blocking pool. A loader that panics yields its default
/// value and an error diagnostic rather than taking startup down with it.
async fn spawn<T, F>(name: &'static str, loader: F) -> (T, Vec<Diagnostic>)
where
    T: Default + Send + 'static,
    F: FnOnce() -> (T, Vec<Diagnostic>) + Send + 'static,
{
    match tokio::task::spawn_blocking(loader).await {
        Ok(loaded) => loaded,
        Err(error) => (
            T::default(),
            vec![Diagnostic::new(Severity::Error, format!("loading {name} failed: {error}"))],
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harness_tools::Tool;
    use tempfile::tempdir;

    use super::*;
    use crate::{HARNESS_HOME_VAR, Scope};

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[tokio::test]
    async fn loads_every_kind_from_project_and_user_directories() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let root = workspace.path();
        write(
            root,
            ".harness/skills/pdf/SKILL.md",
            "---\nname: pdf\ndescription: PDFs\n---\nbody\n",
        );
        write(
            user.path(),
            "skills/notes/SKILL.md",
            "---\nname: notes\ndescription: Notes\n---\nbody\n",
        );
        write(root, ".harness/commands/frontend/review.md", "Review $ARGUMENTS\n");
        write(
            root,
            ".harness/agents/migrator.md",
            "---\ndescription: Migrations\n---\nYou migrate.\n",
        );
        write(
            root,
            ".harness/hooks.json",
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
        );
        write(root, "AGENTS.md", "Project rule.\n");
        write(user.path(), "AGENTS.md", "User rule.\n");

        let set = ExtensionSet::load(root, Some(user.path()), &ExtEnv::new()).await;
        assert!(set.diagnostics.is_empty(), "{:?}", set.diagnostics);
        assert!(!set.has_errors());
        assert_eq!(set.skills.len(), 2);
        assert_eq!(set.skills.get("notes").unwrap().scope, Scope::User);
        assert!(set.commands.get("frontend:review").is_some());
        assert_eq!(set.agents.agents().len(), 5);
        assert_eq!(set.instructions.files.len(), 2);
        assert_eq!(set.skill_tool().unwrap().spec().name, "skill");

        let prompt = set.system_prompt_sections();
        let instructions = prompt.find("# Instructions").unwrap();
        let skills = prompt.find("\n\n# Skills\n").unwrap();
        assert!(instructions < skills);
        assert!(prompt.contains("## user: AGENTS.md\n\nUser rule."));
        assert!(prompt.ends_with("- notes: Notes\n- pdf: PDFs"));

        let fingerprint = set.hooks.project_fingerprint().unwrap().to_owned();
        assert!(set.hook_runner(None).requires_trust());
        assert!(set.hook_runner(Some("stale")).requires_trust());
        let trusted = set.hook_runner(Some(&fingerprint));
        assert!(!trusted.requires_trust());
        assert_eq!(trusted.project_dir(), root);
    }

    #[tokio::test]
    async fn bad_files_become_diagnostics_and_never_abort_loading() {
        let workspace = tempdir().unwrap();
        let root = workspace.path();
        write(root, ".harness/skills/broken/SKILL.md", "---\nname: broken\n");
        write(
            root,
            ".harness/skills/good/SKILL.md",
            "---\nname: good\ndescription: Good\n---\nbody\n",
        );
        write(root, ".harness/commands/Bad Name.md", "x");
        write(root, ".harness/agents/empty.md", "---\ndescription: d\n---\n");
        write(root, ".harness/hooks.json", "{ not json");
        fs::write(root.join("AGENTS.md"), [0xff, 0xfe]).unwrap();
        write(root, "HARNESS.md", "Still loaded.\n");

        let set = ExtensionSet::load(root, None, &ExtEnv::new()).await;
        assert!(set.has_errors());
        assert_eq!(set.diagnostics.len(), 5, "{:#?}", set.diagnostics);
        let files: Vec<_> = set
            .diagnostics
            .iter()
            .map(|d| d.path.as_ref().unwrap().file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        // Grouped by kind: skills, commands, agents, hooks, instructions.
        assert_eq!(files, ["SKILL.md", "Bad Name.md", "empty.md", "hooks.json", "AGENTS.md"]);
        assert_eq!(set.skills.len(), 1);
        assert!(set.commands.is_empty());
        assert_eq!(set.agents.agents().len(), 4);
        assert!(set.hooks.is_empty());
        assert_eq!(set.instructions.files.len(), 1);
    }

    #[tokio::test]
    async fn an_empty_workspace_loads_only_builtins() {
        let workspace = tempdir().unwrap();
        let set = ExtensionSet::load(workspace.path(), None, &ExtEnv::new()).await;
        assert!(set.diagnostics.is_empty());
        assert!(set.skills.is_empty() && set.commands.is_empty() && set.hooks.is_empty());
        assert!(set.skill_tool().is_none());
        assert_eq!(set.system_prompt_sections(), "");
        assert_eq!(set.user_dir, None);
        assert!(!set.hook_runner(None).requires_trust());
    }

    #[tokio::test]
    async fn user_directory_comes_from_the_environment_unless_given() {
        let workspace = tempdir().unwrap();
        let home = tempdir().unwrap();
        let explicit = tempdir().unwrap();
        write(home.path(), ".harness/AGENTS.md", "from home\n");
        write(explicit.path(), "AGENTS.md", "from explicit\n");
        let home_env = ExtEnv::new().with("HOME", home.path().to_str().unwrap());

        let set = ExtensionSet::load(workspace.path(), None, &home_env).await;
        assert_eq!(set.user_dir.as_deref(), Some(home.path().join(".harness").as_path()));
        assert_eq!(set.instructions.files[0].content, "from home\n");

        let overridden = home_env.clone().with(HARNESS_HOME_VAR, explicit.path().to_str().unwrap());
        let set = ExtensionSet::load(workspace.path(), None, &overridden).await;
        assert_eq!(set.instructions.files[0].content, "from explicit\n");

        let set = ExtensionSet::load(workspace.path(), Some(explicit.path()), &home_env).await;
        assert_eq!(set.instructions.files[0].content, "from explicit\n");
    }

    #[tokio::test]
    async fn load_with_applies_nested_instructions_and_limits() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), "AGENTS.md", "root\n");
        write(workspace.path(), "api/AGENTS.md", "api\n");
        let options = LoadOptions {
            workspace: workspace.path().to_path_buf(),
            cwd: workspace.path().join("api"),
            user_dir: None,
            instruction_limits: InstructionLimits::default(),
        };
        let set = ExtensionSet::load_with(options.clone(), &ExtEnv::new()).await;
        assert_eq!(set.instructions.files.len(), 2);

        let limited = LoadOptions {
            instruction_limits: InstructionLimits { max_files: 1, ..InstructionLimits::default() },
            ..options
        };
        let set = ExtensionSet::load_with(limited, &ExtEnv::new()).await;
        assert_eq!(set.instructions.files.len(), 1);
        assert!(set.instructions.truncated);
    }
}
