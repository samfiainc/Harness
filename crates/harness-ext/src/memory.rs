//! Layered instruction ("memory") files composed into one system-prompt
//! section.
//!
//! Instructions are gathered from general to specific: the user directory,
//! then the workspace root, then each directory on the way down to the
//! current directory. Later files are more specific and take precedence. A
//! file may pull in others with an `@import path` line.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Diagnostic, Scope,
    fsutil::{ConfineError, confine, read_bounded, sorted_entries},
};

/// Instruction file names looked for in each directory, in load order.
pub const INSTRUCTION_FILE_NAMES: [&str; 3] = ["AGENTS.md", "CLAUDE.md", "HARNESS.md"];
/// Directory of additional rule files, relative to each project directory.
pub const PROJECT_RULES_DIR: &str = ".harness/rules";
/// Directory of additional rule files inside the user directory.
pub const USER_RULES_DIR: &str = "rules";
/// Start of a line that includes another file.
pub const IMPORT_DIRECTIVE: &str = "@import";

/// Budgets applied while composing instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InstructionLimits {
    /// Most bytes read from any one file, imported or not.
    pub max_file_bytes: usize,
    /// Most bytes read from all files together.
    pub max_total_bytes: usize,
    /// Most files read, counting imports.
    pub max_files: usize,
    /// Deepest chain of imports followed. Zero disables imports.
    pub max_import_depth: usize,
    /// Most rule files taken from one rules directory.
    pub max_rules_per_dir: usize,
}

impl Default for InstructionLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024,
            max_total_bytes: 256 * 1024,
            max_files: 64,
            max_import_depth: 5,
            max_rules_per_dir: 32,
        }
    }
}

/// One top-level instruction file with its imports expanded in place.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstructionFile {
    pub scope: Scope,
    /// Canonical path of the file.
    pub path: PathBuf,
    /// Short provenance shown in the rendered header, for example
    /// `project: services/api/AGENTS.md` or `user: rules/style.md`.
    pub label: String,
    /// The file's text with every import expanded.
    pub content: String,
    /// Canonical paths of files imported into `content`, in order.
    pub imports: Vec<PathBuf>,
    /// Whether this file or one of its imports was cut by a limit.
    pub truncated: bool,
}

/// The instruction files that apply to a session, general to specific.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Instructions {
    pub files: Vec<InstructionFile>,
    /// Whether any content was omitted because of a limit.
    pub truncated: bool,
}

impl Instructions {
    /// Compose instructions for a session working in `cwd` inside `workspace`
    /// with the default [`InstructionLimits`].
    #[must_use]
    pub fn load(workspace: &Path, cwd: &Path, user_dir: Option<&Path>) -> (Self, Vec<Diagnostic>) {
        Self::load_with_limits(workspace, cwd, user_dir, InstructionLimits::default())
    }

    /// Compose instructions under explicit limits.
    ///
    /// Load order is fixed, so the result is deterministic:
    ///
    /// 1. the user directory: `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, then
    ///    `rules/*.md` by name;
    /// 2. the workspace root, then each directory down to `cwd`: the same
    ///    three files, then `.harness/rules/*.md` by name.
    ///
    /// A file reachable twice (through a symlink or an import) is included
    /// once, at its first position. Project files and their imports must
    /// resolve inside the workspace; imports from user files must resolve
    /// inside the user directory.
    #[must_use]
    pub fn load_with_limits(
        workspace: &Path,
        cwd: &Path,
        user_dir: Option<&Path>,
        limits: InstructionLimits,
    ) -> (Self, Vec<Diagnostic>) {
        let mut composer = Composer {
            limits,
            remaining_bytes: limits.max_total_bytes,
            remaining_files: limits.max_files,
            seen: HashSet::new(),
            diagnostics: Vec::new(),
            exhausted: false,
        };
        let mut instructions = Self::default();

        if let Some(user_dir) = user_dir.and_then(|directory| dunce::canonicalize(directory).ok()) {
            composer.directory(
                Scope::User,
                &user_dir,
                &user_dir,
                USER_RULES_DIR,
                &mut instructions,
            );
        }
        match dunce::canonicalize(workspace) {
            Ok(root) => {
                for directory in directories_to(&root, cwd, &mut composer.diagnostics) {
                    composer.directory(
                        Scope::Project,
                        &root,
                        &directory,
                        PROJECT_RULES_DIR,
                        &mut instructions,
                    );
                }
            }
            Err(error) => composer
                .diagnostics
                .push(Diagnostic::error(workspace, format!("cannot resolve workspace: {error}"))),
        }
        instructions.truncated =
            composer.exhausted || instructions.files.iter().any(|file| file.truncated);
        (instructions, composer.diagnostics)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Render every file as one system-prompt section with a provenance
    /// header per file. Returns an empty string when there are no files.
    #[must_use]
    pub fn render(&self) -> String {
        if self.files.is_empty() {
            return String::new();
        }
        let mut section = String::from(
            "# Instructions\n\nThe files below are standing instructions from the user and the \
             project. Follow them. They run from general to specific: when two conflict, the \
             later one wins.\n",
        );
        for file in &self.files {
            section.push_str(&format!("\n## {}\n\n{}", file.label, file.content.trim_end()));
            section.push('\n');
            if file.truncated {
                section.push_str(
                    "\n[truncated: this file or one of its imports exceeded a size limit]\n",
                );
            }
        }
        if self.truncated && !self.files.iter().any(|file| file.truncated) {
            section
                .push_str("\n[more instruction files were omitted: the size limit was reached]\n");
        }
        section
    }
}

/// The workspace root followed by each directory on the path to `cwd`.
fn directories_to(root: &Path, cwd: &Path, diagnostics: &mut Vec<Diagnostic>) -> Vec<PathBuf> {
    let mut directories = vec![root.to_path_buf()];
    let cwd = match dunce::canonicalize(cwd) {
        Ok(cwd) if cwd.is_dir() => cwd,
        _ => {
            diagnostics.push(Diagnostic::warning(
                cwd,
                "current directory does not exist; only workspace-root instructions were loaded",
            ));
            return directories;
        }
    };
    let Ok(relative) = cwd.strip_prefix(root) else {
        diagnostics.push(Diagnostic::warning(
            &cwd,
            "current directory is outside the workspace; only workspace-root instructions were loaded",
        ));
        return directories;
    };
    let mut directory = root.to_path_buf();
    for component in relative.components() {
        directory.push(component);
        directories.push(directory.clone());
    }
    directories
}

struct Composer {
    limits: InstructionLimits,
    remaining_bytes: usize,
    remaining_files: usize,
    /// Canonical paths already included anywhere.
    seen: HashSet<PathBuf>,
    diagnostics: Vec<Diagnostic>,
    /// Whether a file was skipped because a budget ran out.
    exhausted: bool,
}

impl Composer {
    fn directory(
        &mut self,
        scope: Scope,
        root: &Path,
        directory: &Path,
        rules_dir: &str,
        instructions: &mut Instructions,
    ) {
        let mut candidates: Vec<PathBuf> =
            INSTRUCTION_FILE_NAMES.iter().map(|name| directory.join(name)).collect();
        let rules = directory.join(rules_dir);
        match sorted_entries(&rules, self.limits.max_rules_per_dir) {
            Ok((entries, truncated)) => {
                if truncated {
                    self.diagnostics.push(Diagnostic::warning(
                        &rules,
                        format!(
                            "only the first {} rule files were loaded",
                            self.limits.max_rules_per_dir
                        ),
                    ));
                }
                candidates.extend(
                    entries
                        .into_iter()
                        .filter(|path| path.extension().is_some_and(|ext| ext == "md")),
                );
            }
            Err(error) => {
                self.diagnostics
                    .push(Diagnostic::error(&rules, format!("cannot list rules: {error}")));
            }
        }
        for candidate in candidates {
            if let Some(file) = self.top_level(scope, root, &candidate) {
                instructions.files.push(file);
            }
        }
    }

    fn top_level(
        &mut self,
        scope: Scope,
        root: &Path,
        candidate: &Path,
    ) -> Option<InstructionFile> {
        if fs::symlink_metadata(candidate).is_err() {
            return None;
        }
        let path = match dunce::canonicalize(candidate) {
            Ok(path) if path.is_file() => path,
            Ok(_) => return None,
            Err(error) => {
                self.diagnostics
                    .push(Diagnostic::error(candidate, format!("cannot resolve: {error}")));
                return None;
            }
        };
        if scope == Scope::Project && !path.starts_with(root) {
            self.diagnostics.push(Diagnostic::error(
                candidate,
                "skipped: resolves outside the workspace, so it is not loaded as a project instruction",
            ));
            return None;
        }
        if self.seen.contains(&path) {
            // The same file under another name, or already imported.
            return None;
        }
        let mut imports = Vec::new();
        let mut truncated = false;
        let mut chain = Vec::new();
        let content = self.include(&path, root, &mut chain, &mut imports, &mut truncated)?;
        let relative = candidate.strip_prefix(root).unwrap_or(candidate);
        let label = format!("{scope}: {}", relative.display().to_string().replace('\\', "/"));
        Some(InstructionFile { scope, path, label, content, imports, truncated })
    }

    /// Read `path` (canonical) and expand its imports. Returns `None` when
    /// nothing could be read.
    fn include(
        &mut self,
        path: &Path,
        root: &Path,
        chain: &mut Vec<PathBuf>,
        imports: &mut Vec<PathBuf>,
        truncated: &mut bool,
    ) -> Option<String> {
        if self.remaining_files == 0 || self.remaining_bytes == 0 {
            if !self.exhausted {
                self.diagnostics.push(Diagnostic::warning(
                    path,
                    format!(
                        "instruction budget reached ({} files, {} bytes); this and later files were omitted",
                        self.limits.max_files, self.limits.max_total_bytes
                    ),
                ));
            }
            self.exhausted = true;
            *truncated = true;
            return None;
        }
        let limit = self.limits.max_file_bytes.min(self.remaining_bytes);
        let read = match read_bounded(path, limit) {
            Ok(read) => read,
            Err(error) => {
                self.diagnostics.push(Diagnostic::error(path, format!("cannot read: {error}")));
                return None;
            }
        };
        self.remaining_files -= 1;
        self.remaining_bytes -= read.text.len();
        self.seen.insert(path.to_path_buf());
        if read.truncated {
            *truncated = true;
            self.diagnostics
                .push(Diagnostic::warning(path, format!("truncated to the first {limit} bytes")));
        }

        chain.push(path.to_path_buf());
        let base = path.parent().unwrap_or(root);
        let mut content = String::with_capacity(read.text.len());
        let mut in_fence = false;
        for (index, line) in read.text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
            }
            let target = (!in_fence)
                .then(|| trimmed.strip_prefix(IMPORT_DIRECTIVE))
                .flatten()
                .filter(|rest| rest.starts_with([' ', '\t']))
                .map(str::trim);
            let Some(target) = target else {
                content.push_str(line);
                content.push('\n');
                continue;
            };
            match self.import(target, base, root, chain, imports, truncated) {
                Ok(imported) => {
                    content.push_str(&format!("<!-- begin import: {target} -->\n"));
                    content.push_str(imported.trim_end());
                    content.push_str(&format!("\n<!-- end import: {target} -->\n"));
                }
                Err(skip) => {
                    content.push_str(&format!(
                        "<!-- import skipped: {target} ({}) -->\n",
                        skip.reason
                    ));
                    let mut diagnostic = Diagnostic::new(
                        skip.severity,
                        format!("import of `{target}` skipped: {}", skip.reason),
                    );
                    diagnostic.path = Some(path.to_path_buf());
                    diagnostic.line = Some(index + 1);
                    self.diagnostics.push(diagnostic);
                }
            }
        }
        chain.pop();
        Some(content)
    }

    fn import(
        &mut self,
        target: &str,
        base: &Path,
        root: &Path,
        chain: &mut Vec<PathBuf>,
        imports: &mut Vec<PathBuf>,
        truncated: &mut bool,
    ) -> Result<String, Skip> {
        let warn = |reason: String| Skip { severity: crate::Severity::Warning, reason };
        if chain.len() > self.limits.max_import_depth {
            return Err(warn(format!("imports nest deeper than {}", self.limits.max_import_depth)));
        }
        let path = confine(root, base, target).map_err(|error| {
            warn(match error {
                ConfineError::Outside => format!("the path is outside {}", root.display()),
                other => other.to_string(),
            })
        })?;
        if chain.contains(&path) {
            return Err(warn("import cycle".to_owned()));
        }
        if self.seen.contains(&path) {
            return Err(Skip {
                severity: crate::Severity::Info,
                reason: "already included above".to_owned(),
            });
        }
        if !path.is_file() {
            return Err(warn("not a regular file".to_owned()));
        }
        // Recorded before its own imports so the list reads in document order.
        let position = imports.len();
        imports.push(path.clone());
        match self.include(&path, root, chain, imports, truncated) {
            Some(content) => Ok(content),
            None => {
                imports.truncate(position);
                Err(warn("the file could not be read or the budget was reached".to_owned()))
            }
        }
    }
}

struct Skip {
    severity: crate::Severity,
    reason: String,
}

#[cfg(test)]
mod tests;
