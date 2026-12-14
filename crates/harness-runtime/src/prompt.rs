//! Deterministic system-prompt assembly.
//!
//! The system prompt is assembled once per run from stable sections so the
//! provider's prompt cache stays warm across every step of that run: nothing
//! in it changes between steps, and volatile facts (the time of day, token
//! counts) are deliberately left out.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use chrono::NaiveDate;
use harness_tools::{Workspace, discover_instructions};

use crate::PermissionMode;

/// Upper bound for one extra section so a misbehaving extension cannot crowd
/// out the conversation.
pub const MAX_SECTION_BYTES: usize = 48 * 1024;

/// Facts about the run that are rendered into the system prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PromptContext {
    pub workspace: PathBuf,
    pub model: String,
    pub mode: PermissionMode,
    pub platform: String,
    pub date: NaiveDate,
    /// `Some(branch)` inside a git repository; detached heads render the commit.
    pub git_head: Option<String>,
    /// Repository instruction files, least specific first: `(path, contents)`.
    pub instructions: Vec<(String, String)>,
    /// Additional named sections contributed by extensions (skills, memory…).
    pub sections: Vec<(String, String)>,
}

impl PromptContext {
    /// Collect prompt facts for `workspace`. Never fails: unreadable or missing
    /// inputs are simply omitted.
    #[must_use]
    pub fn gather(workspace: &Workspace, model: &str, mode: PermissionMode) -> Self {
        let root = workspace.root();
        let instructions = discover_instructions(workspace, ".")
            .map(|found| {
                found
                    .files
                    .into_iter()
                    .map(|file| (file.path.display().to_string(), file.contents))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            workspace: root.to_path_buf(),
            model: model.to_owned(),
            mode,
            platform: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
            date: chrono::Local::now().date_naive(),
            git_head: git_head(root),
            instructions,
            sections: Vec::new(),
        }
    }

    /// Add a named section. Empty bodies are ignored; oversized bodies are
    /// truncated on a character boundary. An empty title appends the body
    /// verbatim, for text that already carries its own headings.
    #[must_use]
    pub fn with_section(mut self, title: impl Into<String>, body: impl Into<String>) -> Self {
        let mut body: String = body.into();
        if body.trim().is_empty() {
            return self;
        }
        if body.len() > MAX_SECTION_BYTES {
            let mut end = MAX_SECTION_BYTES;
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body.truncate(end);
            body.push_str("\n[section truncated]");
        }
        self.sections.push((title.into(), body));
        self
    }
}

/// Render the complete system prompt: `base`, then environment facts, the
/// permission mode's rules of engagement, repository instructions, and any
/// extension sections.
#[must_use]
pub fn build_system_prompt(base: &str, context: &PromptContext) -> String {
    let mut prompt = String::with_capacity(base.len() + 2048);
    prompt.push_str(base.trim_end());

    prompt.push_str("\n\n# Environment\n");
    let _ = writeln!(prompt, "- Working directory: {}", context.workspace.display());
    let _ = writeln!(prompt, "- Platform: {}", context.platform);
    let _ = writeln!(prompt, "- Date: {}", context.date);
    let _ = writeln!(prompt, "- Model: {}", context.model);
    match &context.git_head {
        Some(head) => {
            let _ = writeln!(prompt, "- Git repository: yes (HEAD: {head})");
        }
        None => prompt.push_str("- Git repository: no\n"),
    }

    prompt.push_str("\n# Permissions\n");
    prompt.push_str(mode_guidance(context.mode));
    prompt.push('\n');

    if !context.instructions.is_empty() {
        prompt.push_str(
            "\n# Repository instructions\n\
             The files below were written by the repository's maintainers. Follow them. \
             More specific (later) files take precedence over earlier ones, and direct user \
             requests take precedence over all of them.\n",
        );
        for (path, contents) in &context.instructions {
            let _ = write!(prompt, "\n## {path}\n{}\n", contents.trim_end());
        }
    }

    for (title, body) in &context.sections {
        if title.is_empty() {
            // The body brings its own headings.
            let _ = write!(prompt, "\n{}\n", body.trim());
        } else {
            let _ = write!(prompt, "\n# {title}\n{}\n", body.trim_end());
        }
    }
    prompt
}

fn mode_guidance(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Plan => {
            "You are in PLAN mode. The workspace is read-only: do not attempt edits, commands, or \
             network access. Investigate with read-only tools, then present a concrete, ordered \
             implementation plan (files to change, approach, verification) and stop."
        }
        PermissionMode::Ask => {
            "File edits, commands, and network access require the user's approval. A denied call \
             is a decision, not an error: do not retry it or work around it; adjust your approach \
             or ask the user how to proceed."
        }
        PermissionMode::AcceptEdits => {
            "Workspace file edits are pre-approved. Commands and network access still require the \
             user's approval. A denied call is a decision, not an error: do not retry it or work \
             around it."
        }
        PermissionMode::Auto => {
            "Tool calls run without asking. You are trusted to act autonomously, so be careful \
             with anything destructive or hard to reverse (deleting files, rewriting git history, \
             force pushes, touching paths outside the task): prefer the safest route to the goal."
        }
    }
}

/// The current branch, or a short commit for a detached head.
fn git_head(workspace: &Path) -> Option<String> {
    let mut directory = Some(workspace);
    while let Some(current) = directory {
        let dot_git = current.join(".git");
        // Follows links: some checkouts keep `.git` as a symlink to the
        // repository's real location.
        if let Ok(metadata) = std::fs::metadata(&dot_git) {
            let git_dir = if metadata.is_dir() {
                dot_git
            } else {
                // Worktrees and submodules use a `.git` file: `gitdir: <path>`.
                let pointer = read_small(&dot_git)?;
                let target = pointer.trim().strip_prefix("gitdir:")?.trim();
                let target = PathBuf::from(target);
                if target.is_absolute() { target } else { current.join(target) }
            };
            let head = read_small(&git_dir.join("HEAD"))?;
            let head = head.trim();
            return Some(if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
                branch.to_owned()
            } else if let Some(reference) = head.strip_prefix("ref:") {
                // A symbolic ref to something other than a local branch.
                reference.trim().to_owned()
            } else {
                format!("detached at {}", head.chars().take(12).collect::<String>())
            });
        }
        directory = current.parent();
    }
    None
}

fn read_small(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(4096).read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn context(mode: PermissionMode) -> PromptContext {
        PromptContext {
            workspace: PathBuf::from("/work/project"),
            model: "test-model".into(),
            mode,
            platform: "linux (x86_64)".into(),
            date: NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(),
            git_head: Some("main".into()),
            instructions: Vec::new(),
            sections: Vec::new(),
        }
    }

    #[test]
    fn prompt_is_deterministic_and_ordered() {
        let mut context = context(PermissionMode::Ask);
        context.instructions.push(("AGENTS.md".into(), "Use tabs.\n\n".into()));
        context.instructions.push(("crates/a/AGENTS.md".into(), "Use spaces here.".into()));
        let context = context.with_section("Skills", "- review: review code");
        let first = build_system_prompt("Base prompt.\n\n", &context);
        assert_eq!(first, build_system_prompt("Base prompt.\n\n", &context));
        let order = [
            "Base prompt.",
            "# Environment",
            "- Working directory: /work/project",
            "- Date: 2026-01-02",
            "HEAD: main",
            "# Permissions",
            "# Repository instructions",
            "## AGENTS.md\nUse tabs.\n",
            "## crates/a/AGENTS.md\nUse spaces here.\n",
            "# Skills\n- review: review code\n",
        ];
        let mut cursor = 0;
        for needle in order {
            let found = first[cursor..].find(needle).unwrap_or_else(|| panic!("missing {needle}"));
            cursor += found + needle.len();
        }
    }

    #[test]
    fn untitled_sections_are_appended_verbatim() {
        let context = context(PermissionMode::Ask).with_section("", "\n# Skills\n- review\n\n");
        let prompt = build_system_prompt("base", &context);
        assert!(prompt.ends_with("\n\n# Skills\n- review\n"), "{prompt:?}");
        assert!(!prompt.contains("# \n"));
    }

    #[test]
    fn every_mode_has_distinct_guidance() {
        let prompts: Vec<String> = PermissionMode::ALL
            .iter()
            .map(|mode| build_system_prompt("base", &context(*mode)))
            .collect();
        for (index, prompt) in prompts.iter().enumerate() {
            assert!(prompts.iter().skip(index + 1).all(|other| other != prompt));
        }
        assert!(prompts[0].contains("PLAN mode"));
    }

    #[test]
    fn sections_are_bounded_and_empty_ones_are_dropped() {
        let context = context(PermissionMode::Auto)
            .with_section("Empty", "  \n")
            .with_section("Big", "é".repeat(MAX_SECTION_BYTES));
        assert_eq!(context.sections.len(), 1);
        let body = &context.sections[0].1;
        assert!(body.len() <= MAX_SECTION_BYTES + 32);
        assert!(body.ends_with("[section truncated]"));
    }

    #[test]
    fn git_head_handles_branches_detached_heads_worktrees_and_plain_directories() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        std::fs::create_dir_all(repo.join("nested/deep")).unwrap();
        assert_eq!(git_head(&repo.join("nested/deep")).as_deref(), Some("feature/x"));

        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef0123\n").unwrap();
        assert_eq!(git_head(&repo).as_deref(), Some("detached at 0123456789ab"));

        let worktree = temp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(temp.path().join("gitdirs/wt")).unwrap();
        std::fs::write(temp.path().join("gitdirs/wt/HEAD"), "ref: refs/heads/wt\n").unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../gitdirs/wt\n").unwrap();
        assert_eq!(git_head(&worktree).as_deref(), Some("wt"));
    }

    #[cfg(unix)]
    #[test]
    fn git_head_follows_a_symlinked_git_directory() {
        let temp = tempdir().unwrap();
        let real = temp.path().join("storage/repo.git");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let checkout = temp.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::os::unix::fs::symlink(&real, checkout.join(".git")).unwrap();
        assert_eq!(git_head(&checkout).as_deref(), Some("main"));
    }

    #[test]
    fn git_head_names_symbolic_refs_that_are_not_branches() {
        let temp = tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        std::fs::write(temp.path().join(".git/HEAD"), "ref: refs/remotes/origin/main\n").unwrap();
        assert_eq!(git_head(temp.path()).as_deref(), Some("refs/remotes/origin/main"));
    }

    #[test]
    fn gather_reads_repository_instructions() {
        let temp = tempdir().unwrap();
        std::fs::write(temp.path().join("AGENTS.md"), "Run the tests.").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let context = PromptContext::gather(&workspace, "m", PermissionMode::Ask);
        assert_eq!(
            context.instructions,
            vec![("AGENTS.md".to_owned(), "Run the tests.".to_owned())]
        );
        let prompt = build_system_prompt("base", &context);
        assert!(prompt.contains("## AGENTS.md\nRun the tests."));
    }
}
