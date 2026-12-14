//! Custom slash commands: prompt templates stored as markdown files.
//!
//! `review.md` in a commands directory defines `/review`; a file in a
//! sub-directory is namespaced by it, so `frontend/review.md` defines
//! `/frontend:review`. Expanding a command substitutes arguments and attaches
//! referenced workspace files. Expansion is pure text processing: nothing in a
//! template is ever executed.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{
    Diagnostic, Scope,
    fsutil::{ConfineError, confine, one_line, read_bounded},
    loader::{self, SearchRoot},
};

/// Project directories searched for commands, highest precedence first.
pub const PROJECT_COMMAND_DIRS: [&str; 2] = [".harness/commands", ".claude/commands"];
/// Directory searched for commands inside the user directory.
pub const USER_COMMAND_DIR: &str = "commands";
/// Most commands kept in one catalog.
pub const MAX_COMMANDS: usize = 512;
/// Most bytes read from one command file.
pub const MAX_COMMAND_FILE_BYTES: usize = 64 * 1024;
/// Deepest sub-directory level searched for command files.
pub const MAX_COMMAND_DEPTH: usize = 4;
/// Longest single name segment, in bytes.
pub const MAX_COMMAND_SEGMENT_BYTES: usize = 64;
/// Most bytes of arguments accepted by one expansion.
pub const MAX_ARGUMENT_BYTES: usize = 32 * 1024;
/// Most `@path` references attached by one expansion.
pub const MAX_FILE_REFERENCES: usize = 16;
/// Most bytes attached from one referenced file.
pub const MAX_REFERENCE_FILE_BYTES: usize = 32 * 1024;
/// Most bytes attached from all referenced files together.
pub const MAX_REFERENCE_TOTAL_BYTES: usize = 128 * 1024;

/// One custom slash command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// Name without the leading slash, namespaced with `:` (`frontend:review`).
    pub name: String,
    pub description: String,
    /// Shown to the user as a hint for what to type after the name.
    pub argument_hint: Option<String>,
    /// Tools the command asks to be allowed while it runs.
    pub allowed_tools: Vec<String>,
    /// Model the command asks to run under, if any.
    pub model: Option<String>,
    pub scope: Scope,
    pub path: PathBuf,
    /// The prompt template (the markdown body).
    pub template: String,
}

/// A command expanded into a prompt ready to send as a user message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpandedCommand {
    pub name: String,
    /// The template with arguments substituted and referenced files appended.
    pub prompt: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    /// Files attached because the prompt referenced them with `@path`.
    pub files: Vec<AttachedFile>,
    /// Problems that did not prevent expansion, such as a reference to a
    /// missing file.
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttachedFile {
    /// The path as written in the prompt.
    pub reference: String,
    /// The canonical path that was read.
    pub path: PathBuf,
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Debug, Eq, PartialEq, Error)]
pub enum CommandError {
    #[error("unknown command `/{name}`{}", suggestion(.similar))]
    NotFound { name: String, similar: Vec<String> },
    #[error("arguments are {actual} bytes; the limit is {MAX_ARGUMENT_BYTES}")]
    ArgumentsTooLarge { actual: usize },
}

fn suggestion(similar: &[String]) -> String {
    if similar.is_empty() {
        String::new()
    } else {
        format!(
            "; did you mean {}?",
            similar.iter().map(|name| format!("`/{name}`")).collect::<Vec<_>>().join(", ")
        )
    }
}

/// The set of custom commands visible to a session, ordered by name.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommandCatalog {
    commands: Vec<Command>,
}

impl CommandCatalog {
    /// Discover commands under the workspace and, when given, the user
    /// directory.
    ///
    /// When two commands share a name the one found first wins, in this order:
    /// `.harness/commands`, `.claude/commands` in the workspace, then
    /// `commands` in the user directory.
    #[must_use]
    pub fn discover(workspace: &Path, user_dir: Option<&Path>) -> (Self, Vec<Diagnostic>) {
        let mut roots: Vec<SearchRoot> =
            PROJECT_COMMAND_DIRS.iter().map(|dir| SearchRoot::project(workspace, dir)).collect();
        if let Some(user_dir) = user_dir {
            roots.push(SearchRoot::user(user_dir, USER_COMMAND_DIR));
        }
        let mut diagnostics = Vec::new();
        let mut by_name = BTreeMap::new();
        for root in &roots {
            collect(root, &root.directory, &mut Vec::new(), &mut by_name, &mut diagnostics);
        }
        (Self { commands: by_name.into_values().collect() }, diagnostics)
    }

    /// Build a catalog from already-constructed commands, keeping the first of
    /// any duplicated name.
    #[must_use]
    pub fn from_commands(commands: impl IntoIterator<Item = Command>) -> Self {
        let mut by_name = BTreeMap::new();
        for command in commands {
            by_name.entry(command.name.clone()).or_insert(command);
        }
        Self { commands: by_name.into_values().collect() }
    }

    #[must_use]
    pub fn commands(&self) -> &[Command] {
        &self.commands
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    /// Look a command up by name, with or without the leading slash.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Command> {
        let name = name.strip_prefix('/').unwrap_or(name);
        self.commands
            .binary_search_by(|command| command.name.as_str().cmp(name))
            .ok()
            .map(|index| &self.commands[index])
    }

    /// Expand user input such as `/frontend:review src/app.ts` if it invokes a
    /// known command. Returns `None` when the input is not a slash command or
    /// names no command in this catalog, so the caller can treat it as an
    /// ordinary prompt or a built-in command.
    pub fn expand_input(
        &self,
        input: &str,
        workspace: &Path,
    ) -> Option<Result<ExpandedCommand, CommandError>> {
        let (name, arguments) = parse_invocation(input)?;
        self.get(name)?;
        Some(self.expand(name, arguments, workspace))
    }

    /// Expand a command with the given raw argument string.
    ///
    /// - `$ARGUMENTS` becomes the whole argument string.
    /// - `$1` to `$9` become positional arguments, split like a shell splits
    ///   words (quotes group, backslash escapes); missing ones become empty.
    /// - If the template uses neither, non-empty arguments are appended.
    /// - `@path` attaches that workspace file's contents after the prompt.
    ///
    /// Substitution is a single pass, so argument text is never re-expanded.
    pub fn expand(
        &self,
        name: &str,
        arguments: &str,
        workspace: &Path,
    ) -> Result<ExpandedCommand, CommandError> {
        let command = self.get(name).ok_or_else(|| {
            let name = name.strip_prefix('/').unwrap_or(name).to_owned();
            let similar = self.similar(&name);
            CommandError::NotFound { name, similar }
        })?;
        let arguments = arguments.trim();
        if arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(CommandError::ArgumentsTooLarge { actual: arguments.len() });
        }
        let mut prompt = substitute(&command.template, arguments);
        let mut warnings = Vec::new();
        let mut files = Vec::new();
        let mut attachments = String::new();
        let mut total = 0_usize;
        for reference in file_references(&prompt) {
            if files.len() == MAX_FILE_REFERENCES {
                warnings.push(format!(
                    "more than {MAX_FILE_REFERENCES} file references; `@{reference}` and later \
                     ones were not attached"
                ));
                break;
            }
            let remaining = MAX_REFERENCE_TOTAL_BYTES - total;
            if remaining == 0 {
                warnings.push(format!(
                    "attached files reached {MAX_REFERENCE_TOTAL_BYTES} bytes; `@{reference}` \
                     and later ones were not attached"
                ));
                break;
            }
            match attach(workspace, &reference, remaining.min(MAX_REFERENCE_FILE_BYTES)) {
                Ok((file, contents)) => {
                    total += file.bytes;
                    attachments.push_str(&format!("\n<file path=\"{reference}\">\n{contents}"));
                    if !contents.ends_with('\n') {
                        attachments.push('\n');
                    }
                    if file.truncated {
                        attachments.push_str("[truncated]\n");
                        warnings
                            .push(format!("`@{reference}` was truncated to {} bytes", file.bytes));
                    }
                    attachments.push_str("</file>\n");
                    files.push(file);
                }
                Err(message) => {
                    warnings.push(format!("`@{reference}` was not attached: {message}"))
                }
            }
        }
        if !attachments.is_empty() {
            if !prompt.ends_with('\n') {
                prompt.push('\n');
            }
            prompt.push_str(&attachments);
        }
        Ok(ExpandedCommand {
            name: command.name.clone(),
            prompt,
            allowed_tools: command.allowed_tools.clone(),
            model: command.model.clone(),
            files,
            warnings,
        })
    }

    fn similar(&self, name: &str) -> Vec<String> {
        let leaf = name.rsplit(':').next().unwrap_or(name);
        self.commands
            .iter()
            .filter(|command| {
                let other = command.name.rsplit(':').next().unwrap_or(&command.name);
                !leaf.is_empty()
                    && (other == leaf || other.starts_with(leaf) || leaf.starts_with(other))
            })
            .take(3)
            .map(|command| command.name.clone())
            .collect()
    }
}

/// Split `/name arguments` into its name and raw argument string.
///
/// Returns `None` unless the input starts with a slash immediately followed by
/// a name.
#[must_use]
pub fn parse_invocation(input: &str) -> Option<(&str, &str)> {
    let rest = input.trim_start().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, arguments) = rest.split_at(end);
    (!name.is_empty()).then_some((name, arguments.trim()))
}

fn collect(
    root: &SearchRoot,
    directory: &Path,
    namespace: &mut Vec<String>,
    by_name: &mut BTreeMap<String, Command>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for entry in loader::list(directory, MAX_COMMANDS, diagnostics) {
        let Some(file_name) = entry.file_name().and_then(|name| name.to_str()) else { continue };
        if file_name.starts_with('.') {
            continue;
        }
        if entry.is_dir() {
            if namespace.len() + 1 >= MAX_COMMAND_DEPTH {
                diagnostics.push(Diagnostic::warning(
                    &entry,
                    format!("ignored: commands nest at most {MAX_COMMAND_DEPTH} levels deep"),
                ));
            } else if !loader::is_valid_name(file_name, MAX_COMMAND_SEGMENT_BYTES) {
                diagnostics.push(Diagnostic::warning(&entry, invalid_segment(file_name)));
            } else if root.admits(&entry, diagnostics) {
                namespace.push(file_name.to_owned());
                collect(root, &entry, namespace, by_name, diagnostics);
                namespace.pop();
            }
            continue;
        }
        let Some(stem) = file_name.strip_suffix(".md") else { continue };
        if !loader::is_valid_name(stem, MAX_COMMAND_SEGMENT_BYTES) {
            diagnostics.push(Diagnostic::error(&entry, invalid_segment(stem)));
            continue;
        }
        if !root.admits(&entry, diagnostics) {
            continue;
        }
        let Some((document, _)) =
            loader::read_document(&entry, MAX_COMMAND_FILE_BYTES, diagnostics)
        else {
            continue;
        };
        let name = namespace.iter().map(String::as_str).chain([stem]).collect::<Vec<_>>().join(":");
        if let Some(winner) = by_name.get(&name) {
            diagnostics.push(Diagnostic::info(
                &entry,
                format!("command `/{name}` is shadowed by {}", winner.path.display()),
            ));
            continue;
        }
        if by_name.len() == MAX_COMMANDS {
            diagnostics.push(Diagnostic::warning(
                &entry,
                format!("command `/{name}` ignored: more than {MAX_COMMANDS} commands"),
            ));
            continue;
        }
        if document.body.trim().is_empty() {
            diagnostics.push(Diagnostic::warning(&entry, "command has an empty prompt template"));
        }
        let front = &document.front_matter;
        let description = front.string("description").map_or_else(
            || one_line(&document.body, 120),
            |description| one_line(description, 240),
        );
        by_name.insert(
            name.clone(),
            Command {
                name,
                description,
                argument_hint: front.string("argument-hint").map(str::to_owned),
                allowed_tools: front.list("allowed-tools").unwrap_or_default(),
                model: front.string("model").map(str::to_owned),
                scope: root.scope,
                path: entry,
                template: document.body,
            },
        );
    }
}

fn invalid_segment(segment: &str) -> String {
    format!(
        "ignored: `{segment}` is not a valid command name; use lowercase letters, digits, `-` \
         and `_`, at most {MAX_COMMAND_SEGMENT_BYTES} characters"
    )
}

/// Replace `$ARGUMENTS` and `$1`..`$9` in one pass.
fn substitute(template: &str, arguments: &str) -> String {
    const ALL: &str = "ARGUMENTS";
    let positional = split_arguments(arguments);
    let mut output = String::with_capacity(template.len() + arguments.len());
    let mut used = false;
    let mut rest = template;
    while let Some(dollar) = rest.find('$') {
        output.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        if let Some(tail) = after.strip_prefix(ALL) {
            output.push_str(arguments);
            used = true;
            rest = tail;
        } else if let Some(digit) = after.chars().next().filter(|c| ('1'..='9').contains(c)) {
            let index = digit as usize - '1' as usize;
            output.push_str(positional.get(index).map_or("", String::as_str));
            used = true;
            rest = &after[1..];
        } else {
            output.push('$');
            rest = after;
        }
    }
    output.push_str(rest);
    if !used && !arguments.is_empty() {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("\nARGUMENTS: ");
        output.push_str(arguments);
        output.push('\n');
    }
    output
}

/// Split an argument string into words the way a POSIX shell would, without
/// any expansion: whitespace separates, quotes group, backslash escapes.
fn split_arguments(arguments: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote = None;
    let mut chars = arguments.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                in_word = true;
                word.push(chars.next().unwrap_or('\\'));
            }
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// Distinct `@path` references in `prompt`, in order of first appearance.
///
/// A reference starts with `@` at the start of a line or after whitespace or
/// an opening bracket, and runs to the next whitespace; trailing punctuation
/// is not part of the path. Fenced code blocks are skipped, so `@decorators`
/// in quoted code are left alone, and `user@example.com` is never a reference.
fn file_references(prompt: &str) -> Vec<String> {
    let mut references: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in prompt.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut previous = None;
        let mut chars = line.char_indices();
        while let Some((index, c)) = chars.next() {
            let boundary = previous
                .is_none_or(|p: char| p.is_whitespace() || matches!(p, '(' | '[' | '"' | '\''));
            previous = Some(c);
            if c != '@' || !boundary {
                continue;
            }
            let start = index + 1;
            let end =
                line[start..].find(char::is_whitespace).map_or(line.len(), |offset| start + offset);
            let reference = line[start..end]
                .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'']);
            if !reference.is_empty() && !references.iter().any(|known| known == reference) {
                references.push(reference.to_owned());
            }
            // Resume after the reference.
            while chars.clone().next().is_some_and(|(next, _)| next < end) {
                previous = chars.next().map(|(_, c)| c);
            }
        }
    }
    references
}

fn attach(
    workspace: &Path,
    reference: &str,
    limit: usize,
) -> Result<(AttachedFile, String), String> {
    let path = confine(workspace, workspace, reference).map_err(|error| match error {
        ConfineError::Outside => "the path is outside the workspace".to_owned(),
        other => other.to_string(),
    })?;
    if !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("not a regular file".to_owned());
    }
    let read = read_bounded(&path, limit).map_err(|error| error.to_string())?;
    let file = AttachedFile {
        reference: reference.to_owned(),
        path,
        bytes: read.text.len(),
        truncated: read.truncated,
    };
    Ok((file, read.text))
}

#[cfg(test)]
mod tests {
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::Severity;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn workspace_with(commands: &[(&str, &str)]) -> (TempDir, CommandCatalog) {
        let workspace = tempdir().unwrap();
        for (relative, contents) in commands {
            write(workspace.path(), &format!(".harness/commands/{relative}"), contents);
        }
        let (catalog, diagnostics) = CommandCatalog::discover(workspace.path(), None);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        (workspace, catalog)
    }

    #[test]
    fn discovers_namespaced_commands_with_precedence() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        write(
            workspace.path(),
            ".harness/commands/review.md",
            "---\ndescription: Review a change\nargument-hint: <pr>\nallowed-tools: git_diff, \
             read_file\nmodel: strong\n---\nReview $1\n",
        );
        write(workspace.path(), ".harness/commands/frontend/review.md", "Review the UI\n");
        write(workspace.path(), ".harness/commands/frontend/a11y/audit.md", "Audit\n");
        write(workspace.path(), ".claude/commands/review.md", "claude review\n");
        write(workspace.path(), ".claude/commands/ship.md", "claude ship\n");
        write(user.path(), "commands/ship.md", "user ship\n");
        write(user.path(), "commands/notes.md", "user notes\n");
        write(workspace.path(), ".harness/commands/README.txt", "not a command");
        write(workspace.path(), ".harness/commands/.hidden.md", "hidden");

        let (catalog, diagnostics) = CommandCatalog::discover(workspace.path(), Some(user.path()));
        let names: Vec<_> = catalog
            .commands()
            .iter()
            .map(|command| (command.name.as_str(), command.scope))
            .collect();
        assert_eq!(
            names,
            [
                ("frontend:a11y:audit", Scope::Project),
                ("frontend:review", Scope::Project),
                ("notes", Scope::User),
                ("review", Scope::Project),
                ("ship", Scope::Project),
            ]
        );
        assert_eq!(catalog.len(), 5);
        let review = catalog.get("/review").unwrap();
        assert_eq!(review.description, "Review a change");
        assert_eq!(review.argument_hint.as_deref(), Some("<pr>"));
        assert_eq!(review.allowed_tools, ["git_diff", "read_file"]);
        assert_eq!(review.model.as_deref(), Some("strong"));
        assert_eq!(review.template, "Review $1\n");
        assert_eq!(catalog.get("frontend:review").unwrap().description, "Review the UI");
        assert_eq!(catalog.get("ship").unwrap().template, "claude ship\n");

        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(diagnostics.iter().all(|d| d.severity == Severity::Info));
        assert!(diagnostics[0].message.starts_with("command `/review` is shadowed by"));
    }

    #[test]
    fn invalid_names_malformed_files_and_deep_nesting_are_reported() {
        let workspace = tempdir().unwrap();
        write(workspace.path(), ".harness/commands/Bad Name.md", "x");
        write(workspace.path(), ".harness/commands/Bad Dir/ok.md", "x");
        write(workspace.path(), ".harness/commands/broken.md", "---\ndescription: \"open\n---\nx");
        write(workspace.path(), ".harness/commands/empty.md", "---\ndescription: d\n---\n");
        write(workspace.path(), ".harness/commands/a/b/c/d/deep.md", "x");
        let (catalog, diagnostics) = CommandCatalog::discover(workspace.path(), None);
        assert_eq!(
            catalog.commands().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["empty"]
        );
        assert_eq!(diagnostics.len(), 5, "{diagnostics:?}");
        assert!(diagnostics.iter().any(|d| d.line == Some(2) && d.message.contains("closing")));
        assert!(diagnostics.iter().any(|d| d.message.contains("nest at most")));
        assert!(diagnostics.iter().any(|d| d.message.contains("empty prompt template")));
    }

    #[test]
    fn parses_invocations() {
        assert_eq!(parse_invocation("/review"), Some(("review", "")));
        assert_eq!(
            parse_invocation("  /frontend:review  a  b \n"),
            Some(("frontend:review", "a  b"))
        );
        assert_eq!(parse_invocation("review"), None);
        assert_eq!(parse_invocation("/ review"), None);
        assert_eq!(parse_invocation(""), None);
    }

    #[test]
    fn substitutes_whole_and_positional_arguments() {
        let (workspace, catalog) = workspace_with(&[(
            "fix.md",
            "Fix issue $1 in $2 (priority $3$9). All: $ARGUMENTS. Cost: $5.00 and $0 and $ and $x\n",
        )]);
        let expanded = catalog
            .expand("fix", r#" 123 "src/my file.rs"  'hi gh' a\ b  "#, workspace.path())
            .unwrap();
        assert_eq!(
            expanded.prompt,
            "Fix issue 123 in src/my file.rs (priority hi gh). All: 123 \"src/my file.rs\"  'hi \
             gh' a\\ b. Cost: .00 and $0 and $ and $x\n"
        );
        assert_eq!(expanded.name, "fix");
        assert!(expanded.warnings.is_empty() && expanded.files.is_empty());
    }

    #[test]
    fn argument_text_is_never_re_expanded() {
        let (workspace, catalog) = workspace_with(&[("echo.md", "A=$1 B=$2 ALL=$ARGUMENTS")]);
        let expanded = catalog.expand("echo", "$2 $ARGUMENTS", workspace.path()).unwrap();
        assert_eq!(expanded.prompt, "A=$2 B=$ARGUMENTS ALL=$2 $ARGUMENTS\n");
    }

    #[test]
    fn arguments_are_appended_when_the_template_has_no_placeholder() {
        let (workspace, catalog) = workspace_with(&[("plan.md", "Make a plan.")]);
        assert_eq!(
            catalog.expand("plan", "for the parser", workspace.path()).unwrap().prompt,
            "Make a plan.\n\nARGUMENTS: for the parser\n"
        );
        assert_eq!(
            catalog.expand("plan", "  ", workspace.path()).unwrap().prompt,
            "Make a plan.\n"
        );
    }

    #[test]
    fn splits_arguments_like_a_shell_without_expansion() {
        assert_eq!(
            split_arguments(r#"a "b c" 'd "e"' f\ g "" h"i"j"#),
            ["a", "b c", "d \"e\"", "f g", "", "hij"]
        );
        assert_eq!(split_arguments("  "), Vec::<String>::new());
        assert_eq!(split_arguments("'unterminated quote"), ["unterminated quote"]);
        assert_eq!(split_arguments("$(rm -rf /) `id`"), ["$(rm", "-rf", "/)", "`id`"]);
        assert_eq!(split_arguments("trailing\\"), ["trailing\\"]);
    }

    #[test]
    fn attaches_referenced_workspace_files() {
        let (workspace, catalog) = workspace_with(&[(
            "explain.md",
            "Explain @src/lib.rs, then (@$1) and @src/lib.rs again. Mail me@example.com.\n\
             ```\n@decorator\n```\n",
        )]);
        write(workspace.path(), "src/lib.rs", "fn main() {}");
        write(workspace.path(), "notes.md", "note\n");
        let expanded = catalog.expand("explain", "notes.md", workspace.path()).unwrap();
        assert!(expanded.warnings.is_empty(), "{:?}", expanded.warnings);
        assert_eq!(
            expanded.files.iter().map(|f| (f.reference.as_str(), f.bytes)).collect::<Vec<_>>(),
            [("src/lib.rs", 12), ("notes.md", 5)]
        );
        assert!(expanded.prompt.ends_with(
            "```\n\n<file path=\"src/lib.rs\">\nfn main() {}\n</file>\n\n<file \
             path=\"notes.md\">\nnote\n</file>\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn references_cannot_leave_the_workspace() {
        let outside = tempdir().unwrap();
        write(outside.path(), "secret.txt", "classified");
        let (workspace, catalog) =
            workspace_with(&[("leak.md", "@../secret.txt @/etc/hosts @link @missing.rs @src @$1")]);
        fs::create_dir(workspace.path().join("src")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            workspace.path().join("link"),
        )
        .unwrap();
        let absolute = outside.path().join("secret.txt");
        let expanded =
            catalog.expand("leak", absolute.to_str().unwrap(), workspace.path()).unwrap();
        assert!(expanded.files.is_empty());
        assert!(!expanded.prompt.contains("classified"));
        assert_eq!(expanded.warnings.len(), 6, "{:?}", expanded.warnings);
        assert_eq!(
            expanded.warnings.iter().filter(|w| w.contains("outside the workspace")).count(),
            4
        );
        assert!(
            expanded
                .warnings
                .iter()
                .any(|w| w.contains("`@missing.rs`") && w.contains("not found"))
        );
        assert!(
            expanded
                .warnings
                .iter()
                .any(|w| w.contains("`@src`") && w.contains("not a regular file"))
        );
    }

    #[test]
    fn attachments_are_bounded_per_file_in_total_and_in_count() {
        let references: String =
            (0..MAX_FILE_REFERENCES + 2).map(|i| format!("@f{i}.txt ")).collect();
        let (workspace, catalog) = workspace_with(&[
            ("big.md", "@huge.txt"),
            ("many.md", &references),
            ("total.md", "@a @b @c @d @e @f"),
        ]);
        write(workspace.path(), "huge.txt", &"x".repeat(MAX_REFERENCE_FILE_BYTES + 10));
        for i in 0..MAX_FILE_REFERENCES + 2 {
            write(workspace.path(), &format!("f{i}.txt"), "x");
        }
        for name in ["a", "b", "c", "d", "e", "f"] {
            write(workspace.path(), name, &"y".repeat(MAX_REFERENCE_FILE_BYTES));
        }

        let big = catalog.expand("big", "", workspace.path()).unwrap();
        assert_eq!(big.files[0].bytes, MAX_REFERENCE_FILE_BYTES);
        assert!(big.files[0].truncated);
        assert!(big.prompt.ends_with("x\n[truncated]\n</file>\n"));
        assert_eq!(big.warnings.len(), 1);

        let many = catalog.expand("many", "", workspace.path()).unwrap();
        assert_eq!(many.files.len(), MAX_FILE_REFERENCES);
        assert!(many.warnings[0].contains("more than 16 file references"));

        let total = catalog.expand("total", "", workspace.path()).unwrap();
        assert_eq!(total.files.len(), MAX_REFERENCE_TOTAL_BYTES / MAX_REFERENCE_FILE_BYTES);
        assert_eq!(total.files.iter().map(|f| f.bytes).sum::<usize>(), MAX_REFERENCE_TOTAL_BYTES);
        assert!(total.warnings[0].contains("`@e`"));
    }

    #[test]
    fn expansion_never_runs_shell_syntax() {
        let workspace = tempdir().unwrap();
        let marker = workspace.path().join("marker");
        let template = format!("Status: !`touch {0}` $(touch {0}) $1", marker.display());
        write(workspace.path(), ".harness/commands/status.md", &template);
        let (catalog, _) = CommandCatalog::discover(workspace.path(), None);
        let argument = format!("`touch {}`", marker.display());
        let expanded = catalog.expand("status", &argument, workspace.path()).unwrap();
        assert!(expanded.prompt.contains("!`touch "));
        assert!(expanded.prompt.contains("$(touch "));
        assert!(!marker.exists());
    }

    #[test]
    fn unknown_commands_and_oversized_arguments_are_errors() {
        let (workspace, catalog) =
            workspace_with(&[("frontend/review.md", "x"), ("release.md", "x")]);
        assert_eq!(
            catalog.expand("/review", "", workspace.path()).unwrap_err().to_string(),
            "unknown command `/review`; did you mean `/frontend:review`?"
        );
        assert_eq!(
            catalog.expand("zzz", "", workspace.path()).unwrap_err().to_string(),
            "unknown command `/zzz`"
        );
        let error =
            catalog.expand("release", &"a".repeat(MAX_ARGUMENT_BYTES + 1), workspace.path());
        assert_eq!(error, Err(CommandError::ArgumentsTooLarge { actual: MAX_ARGUMENT_BYTES + 1 }));
    }

    #[test]
    fn expand_input_only_handles_known_slash_commands() {
        let (workspace, catalog) = workspace_with(&[("release.md", "Release $ARGUMENTS")]);
        let expanded = catalog.expand_input("/release v1.2", workspace.path()).unwrap().unwrap();
        assert_eq!(expanded.prompt, "Release v1.2\n");
        assert!(catalog.expand_input("/help", workspace.path()).is_none());
        assert!(catalog.expand_input("just a prompt", workspace.path()).is_none());
        assert!(CommandCatalog::from_commands([]).is_empty());
    }
}
