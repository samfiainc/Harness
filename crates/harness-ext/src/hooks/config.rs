//! Hook configuration: parsing, matching, and the project trust fingerprint.

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{Diagnostic, Scope, fsutil::read_bounded};

/// Hook configuration file name, relative to `.harness` in the workspace and
/// to the user directory.
pub const HOOKS_FILE_NAME: &str = "hooks.json";
/// Location of the project hook file inside the workspace.
pub const PROJECT_HOOKS_PATH: &str = ".harness/hooks.json";
/// Largest hook configuration file accepted, in bytes.
pub const MAX_HOOKS_FILE_BYTES: usize = 256 * 1024;
/// Most matcher groups kept per event from one file.
pub const MAX_GROUPS_PER_EVENT: usize = 64;
/// Most commands kept in one matcher group.
pub const MAX_HOOKS_PER_GROUP: usize = 16;
/// Timeout applied to a hook that does not set one.
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest timeout a hook may ask for.
pub const MAX_HOOK_TIMEOUT: Duration = Duration::from_secs(600);

const FINGERPRINT_DOMAIN: &[u8] = b"harness.hooks.v1\0";

/// A point in the agent lifecycle at which hooks run.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum HookEventName {
    /// Before a tool runs. May approve, block, ask, or rewrite the input.
    PreToolUse,
    /// After a tool ran.
    PostToolUse,
    /// When the user submits a prompt, before the model sees it.
    UserPromptSubmit,
    /// When a session starts or resumes.
    SessionStart,
    /// When the agent is about to stop. Blocking makes it continue.
    Stop,
    /// When a sub-agent is about to stop.
    SubagentStop,
    /// Before the conversation is compacted.
    PreCompact,
    /// When the agent raises a notification for the user.
    Notification,
}

impl HookEventName {
    pub const ALL: [Self; 8] = [
        Self::PreToolUse,
        Self::PostToolUse,
        Self::UserPromptSubmit,
        Self::SessionStart,
        Self::Stop,
        Self::SubagentStop,
        Self::PreCompact,
        Self::Notification,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::SessionStart => "SessionStart",
            Self::Stop => "Stop",
            Self::SubagentStop => "SubagentStop",
            Self::PreCompact => "PreCompact",
            Self::Notification => "Notification",
        }
    }
}

impl fmt::Display for HookEventName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HookEventName {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL.into_iter().find(|event| event.as_str() == value).ok_or(())
    }
}

/// Selects which occurrences of an event a group of hooks applies to.
///
/// The pattern is matched against the event's subject: the tool name for tool
/// events, the session source for `SessionStart`, the trigger for
/// `PreCompact`. An empty pattern or `*` matches everything. A pattern made
/// only of name characters, `|`, `*` and `?` is a set of globs
/// (`read_*|git_status`); anything else is a regular expression. Either form
/// must match the whole subject.
#[derive(Clone, Debug)]
pub struct Matcher {
    pattern: String,
    regex: Option<Regex>,
}

impl Matcher {
    /// A matcher that accepts every subject.
    #[must_use]
    pub fn any() -> Self {
        Self { pattern: String::new(), regex: None }
    }

    pub fn new(pattern: &str) -> Result<Self, regex::Error> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern == "*" {
            return Ok(Self { pattern: pattern.to_owned(), regex: None });
        }
        let is_glob = pattern
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '|' | '*' | '?'));
        let source = if is_glob {
            pattern
                .split('|')
                .map(|alternative| {
                    alternative
                        .chars()
                        .map(|c| match c {
                            '*' => ".*".to_owned(),
                            '?' => ".".to_owned(),
                            other => regex::escape(other.encode_utf8(&mut [0; 4])),
                        })
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("|")
        } else {
            pattern.to_owned()
        };
        let regex =
            regex::RegexBuilder::new(&format!("^(?:{source})$")).size_limit(1 << 20).build()?;
        Ok(Self { pattern: pattern.to_owned(), regex: Some(regex) })
    }

    /// The pattern as written in the configuration.
    #[must_use]
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Whether the matcher accepts `subject`. Events without a subject are
    /// accepted by every matcher.
    #[must_use]
    pub fn matches(&self, subject: Option<&str>) -> bool {
        match (&self.regex, subject) {
            (None, _) | (_, None) => true,
            (Some(regex), Some(subject)) => regex.is_match(subject),
        }
    }
}

impl PartialEq for Matcher {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Eq for Matcher {}

/// One shell command to run for a hook.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookCommand {
    /// Passed to `sh -c` (`cmd /C` on Windows).
    pub command: String,
    pub timeout: Duration,
}

/// Hooks sharing an event and a matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookGroup {
    pub event: HookEventName,
    pub matcher: Matcher,
    pub hooks: Vec<HookCommand>,
}

/// One parsed hook configuration file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookFile {
    pub scope: Scope,
    pub path: PathBuf,
    /// Hex SHA-256 over the exact bytes of the file. Any edit changes it.
    pub fingerprint: String,
    pub groups: Vec<HookGroup>,
}

/// Hook configuration from the user directory and the workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HookConfig {
    pub user: Option<HookFile>,
    pub project: Option<HookFile>,
}

impl HookConfig {
    /// Read `<user_dir>/hooks.json` and `<workspace>/.harness/hooks.json`.
    ///
    /// Missing files are fine. A file that is not valid JSON is skipped whole;
    /// an invalid entry inside a valid file is skipped alone. Both are
    /// reported as diagnostics.
    #[must_use]
    pub fn load(workspace: &Path, user_dir: Option<&Path>) -> (Self, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let user = user_dir.and_then(|directory| {
            read_file(Scope::User, &directory.join(HOOKS_FILE_NAME), &mut diagnostics)
        });
        let project =
            read_file(Scope::Project, &workspace.join(PROJECT_HOOKS_PATH), &mut diagnostics);
        (Self { user, project }, diagnostics)
    }

    /// Whether no hook is configured anywhere.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files().all(|file| file.groups.is_empty())
    }

    /// Fingerprint of the project hook file, if it defines any hook.
    ///
    /// Project hooks are arbitrary commands shipped with a repository. They
    /// must not run until the user has reviewed and trusted exactly this
    /// fingerprint; see [`requires_trust`](Self::requires_trust).
    #[must_use]
    pub fn project_fingerprint(&self) -> Option<&str> {
        self.project
            .as_ref()
            .filter(|file| !file.groups.is_empty())
            .map(|file| file.fingerprint.as_str())
    }

    /// Whether project hooks exist that `trusted` does not cover. `trusted` is
    /// the fingerprint the user last approved for this workspace, if any.
    #[must_use]
    pub fn requires_trust(&self, trusted: Option<&str>) -> bool {
        self.project_fingerprint().is_some_and(|fingerprint| Some(fingerprint) != trusted)
    }

    /// Configured files in execution order: user first, then project.
    pub fn files(&self) -> impl Iterator<Item = &HookFile> {
        self.user.iter().chain(self.project.iter())
    }
}

/// Compute the trust fingerprint of raw hook configuration bytes.
#[must_use]
pub fn fingerprint(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_DOMAIN);
    hasher.update(bytes);
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn read_file(scope: Scope, path: &Path, diagnostics: &mut Vec<Diagnostic>) -> Option<HookFile> {
    if !path.exists() {
        return None;
    }
    let read = match read_bounded(path, MAX_HOOKS_FILE_BYTES) {
        Ok(read) => read,
        Err(error) => {
            diagnostics.push(Diagnostic::error(path, format!("cannot read hooks: {error}")));
            return None;
        }
    };
    if read.truncated {
        diagnostics.push(Diagnostic::error(
            path,
            format!("hooks ignored: file is larger than {MAX_HOOKS_FILE_BYTES} bytes"),
        ));
        return None;
    }
    parse(scope, path, &read.text, diagnostics)
}

/// Parse hook configuration text. Exposed for callers that hold the
/// configuration somewhere other than the default files.
pub fn parse(
    scope: Scope,
    path: &Path,
    source: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<HookFile> {
    let root: Value = match serde_json::from_str(source) {
        Ok(root) => root,
        Err(error) => {
            diagnostics.push(
                Diagnostic::error(path, format!("hooks ignored: invalid JSON: {error}"))
                    .with_line(error.line()),
            );
            return None;
        }
    };
    // Accept both `{"hooks": {"PreToolUse": [...]}}` and `{"PreToolUse": [...]}`.
    let events = match root.get("hooks").unwrap_or(&root) {
        Value::Object(events) => events,
        _ => {
            diagnostics.push(Diagnostic::error(
                path,
                "hooks ignored: expected an object mapping event names to hook groups",
            ));
            return None;
        }
    };
    let mut groups = Vec::new();
    // Iterate in the canonical event order so the result does not depend on
    // the key order of the JSON object.
    for event in HookEventName::ALL {
        if let Some(value) = events.get(event.as_str()) {
            parse_event(event, value, path, &mut groups, diagnostics);
        }
    }
    for key in events.keys().filter(|key| key.parse::<HookEventName>().is_err()) {
        diagnostics.push(Diagnostic::warning(
            path,
            format!(
                "unknown hook event `{key}` ignored; known events: {}",
                HookEventName::ALL.map(HookEventName::as_str).join(", ")
            ),
        ));
    }
    Some(HookFile {
        scope,
        path: path.to_path_buf(),
        fingerprint: fingerprint(source.as_bytes()),
        groups,
    })
}

fn parse_event(
    event: HookEventName,
    value: &Value,
    path: &Path,
    groups: &mut Vec<HookGroup>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Value::Array(entries) = value else {
        diagnostics
            .push(Diagnostic::error(path, format!("{event}: expected an array of hook groups")));
        return;
    };
    if entries.len() > MAX_GROUPS_PER_EVENT {
        diagnostics.push(Diagnostic::warning(
            path,
            format!("{event}: only the first {MAX_GROUPS_PER_EVENT} hook groups are used"),
        ));
    }
    for (index, entry) in entries.iter().take(MAX_GROUPS_PER_EVENT).enumerate() {
        let place = format!("{event}[{index}]");
        let matcher = match entry.get("matcher") {
            None | Some(Value::Null) => Matcher::any(),
            Some(Value::String(pattern)) => match Matcher::new(pattern) {
                Ok(matcher) => matcher,
                Err(error) => {
                    diagnostics.push(Diagnostic::error(
                        path,
                        format!("{place}: group skipped, invalid matcher `{pattern}`: {error}"),
                    ));
                    continue;
                }
            },
            Some(_) => {
                diagnostics.push(Diagnostic::error(
                    path,
                    format!("{place}: group skipped, `matcher` must be a string"),
                ));
                continue;
            }
        };
        let Some(Value::Array(commands)) = entry.get("hooks") else {
            diagnostics.push(Diagnostic::error(
                path,
                format!("{place}: group skipped, missing `hooks` array"),
            ));
            continue;
        };
        if commands.len() > MAX_HOOKS_PER_GROUP {
            diagnostics.push(Diagnostic::warning(
                path,
                format!("{place}: only the first {MAX_HOOKS_PER_GROUP} hooks are used"),
            ));
        }
        let hooks: Vec<HookCommand> = commands
            .iter()
            .take(MAX_HOOKS_PER_GROUP)
            .enumerate()
            .filter_map(|(hook, value)| {
                parse_command(value, path, &format!("{place}.hooks[{hook}]"), diagnostics)
            })
            .collect();
        if !hooks.is_empty() {
            groups.push(HookGroup { event, matcher, hooks });
        }
    }
}

fn parse_command(
    value: &Value,
    path: &Path,
    place: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<HookCommand> {
    match value.get("type").and_then(Value::as_str) {
        Some("command") => {}
        other => {
            diagnostics.push(Diagnostic::warning(
                path,
                format!(
                    "{place}: hook skipped, unsupported type `{}`; only `command` is supported",
                    other.unwrap_or("(missing)")
                ),
            ));
            return None;
        }
    }
    let command = value.get("command").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if command.is_empty() {
        diagnostics.push(Diagnostic::error(
            path,
            format!("{place}: hook skipped, `command` must be a non-empty string"),
        ));
        return None;
    }
    let timeout = match value.get("timeout") {
        None | Some(Value::Null) => DEFAULT_HOOK_TIMEOUT,
        Some(timeout) => match timeout
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        {
            Some(seconds) if seconds > MAX_HOOK_TIMEOUT.as_secs_f64() => {
                diagnostics.push(Diagnostic::warning(
                    path,
                    format!("{place}: timeout capped at {} seconds", MAX_HOOK_TIMEOUT.as_secs()),
                ));
                MAX_HOOK_TIMEOUT
            }
            Some(seconds) => Duration::from_secs_f64(seconds),
            None => {
                diagnostics.push(Diagnostic::warning(
                    path,
                    format!(
                        "{place}: `timeout` must be a positive number of seconds; using {}",
                        DEFAULT_HOOK_TIMEOUT.as_secs()
                    ),
                ));
                DEFAULT_HOOK_TIMEOUT
            }
        },
    };
    Some(HookCommand { command: command.to_owned(), timeout })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::Severity;

    fn parsed(source: &str) -> (HookFile, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let file =
            parse(Scope::Project, Path::new("hooks.json"), source, &mut diagnostics).unwrap();
        (file, diagnostics)
    }

    #[test]
    fn parses_the_claude_code_shape() {
        let (file, diagnostics) = parsed(
            r#"{"hooks": {
                "PostToolUse": [{"matcher": "write_file|edit_file", "hooks": [
                    {"type": "command", "command": " cargo fmt ", "timeout": 30},
                    {"type": "command", "command": "true"}]}],
                "PreToolUse": [{"hooks": [{"type": "command", "command": "check", "timeout": 0.5}]}]
            }}"#,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(file.groups.len(), 2);
        // Canonical event order, not JSON key order.
        assert_eq!(file.groups[0].event, HookEventName::PreToolUse);
        assert_eq!(file.groups[0].matcher, Matcher::any());
        assert_eq!(file.groups[0].hooks[0].timeout, Duration::from_millis(500));
        assert_eq!(file.groups[1].matcher.pattern(), "write_file|edit_file");
        assert_eq!(
            file.groups[1].hooks,
            [
                HookCommand { command: "cargo fmt".into(), timeout: Duration::from_secs(30) },
                HookCommand { command: "true".into(), timeout: DEFAULT_HOOK_TIMEOUT },
            ]
        );
        assert_eq!(file.fingerprint.len(), 64);
    }

    #[test]
    fn accepts_events_at_the_top_level() {
        let (file, diagnostics) =
            parsed(r#"{"Stop": [{"hooks": [{"type": "command", "command": "notify"}]}]}"#);
        assert!(diagnostics.is_empty());
        assert_eq!(file.groups[0].event, HookEventName::Stop);
    }

    #[test]
    fn bad_entries_are_skipped_individually() {
        let (file, diagnostics) = parsed(
            r#"{"hooks": {
                "PreToolUse": [
                    {"matcher": "(", "hooks": [{"type": "command", "command": "a"}]},
                    {"matcher": 3, "hooks": [{"type": "command", "command": "b"}]},
                    {"matcher": "x"},
                    {"hooks": [
                        {"type": "prompt", "prompt": "p"},
                        {"command": "no type"},
                        {"type": "command", "command": "  "},
                        {"type": "command", "command": "slow", "timeout": 99999},
                        {"type": "command", "command": "neg", "timeout": -1},
                        {"type": "command", "command": "str", "timeout": "5"}]}],
                "Stop": {"not": "an array"},
                "OnSave": []
            }}"#,
        );
        assert_eq!(file.groups.len(), 1);
        let hooks = &file.groups[0].hooks;
        assert_eq!(
            hooks.iter().map(|hook| hook.command.as_str()).collect::<Vec<_>>(),
            ["slow", "neg", "str"]
        );
        assert_eq!(hooks[0].timeout, MAX_HOOK_TIMEOUT);
        assert_eq!(hooks[1].timeout, DEFAULT_HOOK_TIMEOUT);
        assert_eq!(hooks[2].timeout, DEFAULT_HOOK_TIMEOUT);
        assert_eq!(diagnostics.len(), 11, "{diagnostics:#?}");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("PreToolUse[0]")
                    && d.message.contains("invalid matcher"))
        );
        assert!(diagnostics.iter().any(|d| d.message.contains("unknown hook event `OnSave`")));
        assert!(diagnostics.iter().any(|d| d.message.contains("unsupported type `prompt`")));
    }

    #[test]
    fn invalid_documents_are_rejected_with_a_line() {
        let mut diagnostics = Vec::new();
        assert!(
            parse(Scope::User, Path::new("h.json"), "{\n  \"hooks\": [\n", &mut diagnostics)
                .is_none()
        );
        assert_eq!(diagnostics[0].severity, Severity::Error);
        assert!(diagnostics[0].line.is_some());
        assert!(
            parse(Scope::User, Path::new("h.json"), r#"{"hooks": []}"#, &mut diagnostics).is_none()
        );
        assert!(parse(Scope::User, Path::new("h.json"), "[]", &mut diagnostics).is_none());
        assert_eq!(diagnostics.len(), 3);
    }

    #[test]
    fn oversized_groups_are_truncated() {
        let hook = r#"{"type": "command", "command": "x"}"#;
        let hooks = vec![hook; MAX_HOOKS_PER_GROUP + 1].join(",");
        let group = format!(r#"{{"hooks": [{hooks}]}}"#);
        let groups = vec![group; MAX_GROUPS_PER_EVENT + 1].join(",");
        let (file, diagnostics) = parsed(&format!(r#"{{"Stop": [{groups}]}}"#));
        assert_eq!(file.groups.len(), MAX_GROUPS_PER_EVENT);
        assert_eq!(file.groups[0].hooks.len(), MAX_HOOKS_PER_GROUP);
        assert_eq!(diagnostics.len(), 1 + MAX_GROUPS_PER_EVENT);
    }

    #[test]
    fn matchers_support_globs_alternatives_and_regexes() {
        let all = Matcher::new(" * ").unwrap();
        assert!(all.matches(Some("anything")) && all.matches(None));
        assert!(Matcher::new("").unwrap().matches(Some("x")));

        let exact = Matcher::new("read_file|git_status").unwrap();
        assert!(exact.matches(Some("read_file")) && exact.matches(Some("git_status")));
        assert!(!exact.matches(Some("read_files")) && !exact.matches(Some("xread_file")));
        assert!(exact.matches(None));

        let glob = Matcher::new("mcp__*|read_file?").unwrap();
        assert!(
            glob.matches(Some("mcp__github__create_issue")) && glob.matches(Some("read_files"))
        );
        assert!(!glob.matches(Some("mcp_")) && !glob.matches(Some("read_file")));

        let regex = Matcher::new("mcp__.*__write.*|(edit|write)_file").unwrap();
        assert!(regex.matches(Some("mcp__fs__write_all")) && regex.matches(Some("edit_file")));
        assert!(!regex.matches(Some("edit_file_now")));
        assert!(Matcher::new("[").is_err());
    }

    #[test]
    fn loads_user_and_project_files_and_tracks_trust() {
        let workspace = tempdir().unwrap();
        let user = tempdir().unwrap();
        let (config, diagnostics) = HookConfig::load(workspace.path(), Some(user.path()));
        assert!(config.is_empty() && diagnostics.is_empty());
        assert!(!config.requires_trust(None));

        let body = r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "x"}]}]}}"#;
        fs::write(user.path().join("hooks.json"), body).unwrap();
        let (config, _) = HookConfig::load(workspace.path(), Some(user.path()));
        assert!(!config.is_empty());
        assert_eq!(config.project_fingerprint(), None);
        assert!(!config.requires_trust(None), "user hooks never need project trust");

        fs::create_dir(workspace.path().join(".harness")).unwrap();
        let project = workspace.path().join(".harness/hooks.json");
        fs::write(&project, body).unwrap();
        let (config, _) = HookConfig::load(workspace.path(), Some(user.path()));
        let trusted = config.project_fingerprint().unwrap().to_owned();
        assert_eq!(trusted, fingerprint(body.as_bytes()));
        assert!(config.requires_trust(None));
        assert!(config.requires_trust(Some("0000")));
        assert!(!config.requires_trust(Some(&trusted)));
        assert_eq!(
            config.files().map(|file| file.scope).collect::<Vec<_>>(),
            [Scope::User, Scope::Project]
        );

        fs::write(&project, format!("{body}\n")).unwrap();
        let (changed, _) = HookConfig::load(workspace.path(), None);
        assert!(changed.requires_trust(Some(&trusted)), "any edit invalidates trust");

        fs::write(&project, r#"{"hooks": {}}"#).unwrap();
        let (empty, _) = HookConfig::load(workspace.path(), None);
        assert!(!empty.requires_trust(None), "a file without hooks needs no trust");
    }

    #[test]
    fn unreadable_and_oversized_files_are_reported() {
        let workspace = tempdir().unwrap();
        fs::create_dir(workspace.path().join(".harness")).unwrap();
        let path = workspace.path().join(".harness/hooks.json");
        fs::write(&path, " ".repeat(MAX_HOOKS_FILE_BYTES + 1)).unwrap();
        let (config, diagnostics) = HookConfig::load(workspace.path(), None);
        assert!(config.project.is_none());
        assert!(diagnostics[0].message.contains("larger than"));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let (config, diagnostics) = HookConfig::load(workspace.path(), None);
        assert!(config.project.is_none());
        assert!(diagnostics[0].message.contains("cannot read hooks"));
    }

    #[test]
    fn event_names_round_trip() {
        for event in HookEventName::ALL {
            assert_eq!(event.as_str().parse(), Ok(event));
            assert_eq!(serde_json::to_value(event).unwrap(), event.as_str());
        }
        assert!("pretooluse".parse::<HookEventName>().is_err());
    }
}
