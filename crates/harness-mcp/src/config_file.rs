//! Loading, validating and merging `mcp.json` server definitions.
//!
//! Three files are consulted, later ones overriding earlier ones server by server:
//!
//! 1. `~/.harness/mcp.json` (user scope, trusted implicitly)
//! 2. `<workspace>/.mcp.json` (project scope)
//! 3. `<workspace>/.harness/mcp.json` (project scope)
//!
//! Project-scoped definitions come from repository content, so they carry a stable
//! [`fingerprint`](McpServerConfig::fingerprint) and [`requires_trust`](McpServerConfig::requires_trust)
//! so the caller can ask the user once before anything is spawned.

use std::{
    collections::BTreeMap,
    fmt, fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::header::{HeaderName, HeaderValue};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::{EnvLookup, McpError, expand_env};

/// Largest configuration file that will be read.
pub const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
/// Longest accepted server name; keeps `mcp__<server>__<tool>` names within provider limits.
pub const MAX_SERVER_NAME_BYTES: usize = 32;
/// Largest number of servers accepted from one file.
pub const MAX_SERVERS_PER_FILE: usize = 256;
/// Startup budget used when a server does not set `startup_timeout_ms`.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-request budget used when a server does not set `timeout_ms`.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_TIMEOUT_MS: u64 = 60 * 60 * 1000;

/// Where a server definition came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfigScope {
    /// The user's own `~/.harness/mcp.json`.
    User,
    /// A file inside the workspace; requires one-time trust before being started.
    Project,
}

impl ConfigScope {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// One configuration file to parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSource {
    pub path: PathBuf,
    pub scope: ConfigScope,
    /// Directory against which a relative `cwd` is resolved, and the default working directory
    /// for project-scoped stdio servers.
    pub base_dir: Option<PathBuf>,
}

/// How to reach a server. Values are fully expanded.
#[derive(Clone, PartialEq, Eq)]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP (MCP 2025-03-26 and later).
    Http { url: String, headers: BTreeMap<String, String> },
    /// Legacy HTTP+SSE (MCP 2024-11-05).
    Sse { url: String, headers: BTreeMap<String, String> },
}

impl McpTransportConfig {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Stdio { .. } => "stdio",
            Self::Http { .. } => "http",
            Self::Sse { .. } => "sse",
        }
    }
}

/// Environment values, header values and URL queries routinely hold credentials, so `Debug`
/// output never includes them.
impl fmt::Debug for McpTransportConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { command, args, env, cwd } => formatter
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &RedactedMap(env))
                .field("cwd", cwd)
                .finish(),
            Self::Http { url, headers } => formatter
                .debug_struct("Http")
                .field("url", &redact_url(url))
                .field("headers", &RedactedMap(headers))
                .finish(),
            Self::Sse { url, headers } => formatter
                .debug_struct("Sse")
                .field("url", &redact_url(url))
                .field("headers", &RedactedMap(headers))
                .finish(),
        }
    }
}

struct RedactedMap<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedMap<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_map().entries(self.0.keys().map(|key| (key, "<redacted>"))).finish()
    }
}

/// Strip credentials and query parameters from a URL for display.
pub(crate) fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            if parsed.query().is_some() {
                parsed.set_query(Some("<redacted>"));
            }
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

/// Allow and deny lists applied to the remote tool names a server advertises.
///
/// Patterns are exact names or globs where `*` matches any run of characters. A tool is exposed
/// when no deny pattern matches and either there is no allow list or an allow pattern matches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolFilter {
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
}

impl ToolFilter {
    #[must_use]
    pub fn permits(&self, tool: &str) -> bool {
        if self.deny.iter().any(|pattern| glob_matches(pattern, tool)) {
            return false;
        }
        match &self.allow {
            Some(allow) => allow.iter().any(|pattern| glob_matches(pattern, tool)),
            None => true,
        }
    }
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.as_bytes(), text.as_bytes());
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            backtrack = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star, matched)) = backtrack {
            p = star + 1;
            t = matched + 1;
            backtrack = Some((star, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

/// A validated, fully expanded server definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub scope: ConfigScope,
    /// The file this definition was read from.
    pub source: PathBuf,
    pub transport: McpTransportConfig,
    pub enabled: bool,
    /// Budget for spawning or connecting, initializing, and listing tools.
    pub startup_timeout: Duration,
    /// Budget for each request, including tool calls.
    pub request_timeout: Duration,
    pub tools: ToolFilter,
    fingerprint: String,
}

impl McpServerConfig {
    /// A stable digest (`sha256:<hex>`) of the server name and its definition exactly as written
    /// in the configuration file, before environment expansion. Any edit to the definition
    /// changes the fingerprint, so previously granted trust no longer applies.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Whether the user must approve this definition before it is started. Project-scoped
    /// definitions come from repository content and can run arbitrary commands.
    #[must_use]
    pub fn requires_trust(&self) -> bool {
        self.scope == ConfigScope::Project
    }

    /// A one-line, credential-free description suitable for a trust prompt.
    #[must_use]
    pub fn summary(&self) -> String {
        match &self.transport {
            McpTransportConfig::Stdio { command, args, .. } => {
                let mut line = command.clone();
                for argument in args {
                    line.push(' ');
                    line.push_str(argument);
                }
                format!("stdio: {line}")
            }
            McpTransportConfig::Http { url, .. } => format!("http: {}", redact_url(url)),
            McpTransportConfig::Sse { url, .. } => format!("sse: {}", redact_url(url)),
        }
    }
}

/// A problem that prevented one file or one server definition from being used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub source: PathBuf,
    pub scope: ConfigScope,
    /// The affected server, or `None` when the whole file was unusable.
    pub server: Option<String>,
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.server {
            Some(server) => {
                write!(formatter, "{}: server {server:?}: {}", self.source.display(), self.message)
            }
            None => write!(formatter, "{}: {}", self.source.display(), self.message),
        }
    }
}

/// The merged result of loading configuration: usable servers plus everything that was skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpServers {
    /// Valid definitions, sorted by name.
    pub servers: Vec<McpServerConfig>,
    pub issues: Vec<ConfigIssue>,
}

impl McpServers {
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&McpServerConfig> {
        self.servers.iter().find(|server| server.name == name)
    }

    /// Overlay `later` on top of `self`. A name defined in `later` replaces the earlier
    /// definition entirely, even when the later definition is invalid: a higher-precedence file
    /// is authoritative, and silently falling back to an older definition would hide the error.
    pub fn merge(&mut self, later: McpServers) {
        let overridden = |name: &str| {
            later.servers.iter().any(|server| server.name == name)
                || later.issues.iter().any(|issue| issue.server.as_deref() == Some(name))
        };
        self.servers.retain(|server| !overridden(&server.name));
        self.issues.retain(|issue| !issue.server.as_deref().is_some_and(overridden));
        self.servers.extend(later.servers);
        self.issues.extend(later.issues);
        self.servers.sort_by(|left, right| left.name.cmp(&right.name));
    }
}

/// The directories configuration is discovered in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpConfigLocations {
    pub user_home: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    /// The directory holding the user's `mcp.json` and trust store, when it
    /// is not `<user_home>/.harness`.
    pub user_dir: Option<PathBuf>,
}

impl McpConfigLocations {
    #[must_use]
    pub fn new(user_home: Option<PathBuf>, workspace: Option<PathBuf>) -> Self {
        Self { user_home, workspace, user_dir: None }
    }

    /// Read the user's configuration and trust store from `user_dir` itself
    /// (for example a relocated Harness data directory) rather than from
    /// `~/.harness`.
    #[must_use]
    pub fn in_user_dir(user_dir: impl Into<PathBuf>, workspace: Option<PathBuf>) -> Self {
        Self { user_home: None, workspace, user_dir: Some(user_dir.into()) }
    }

    /// The directory holding the user's `mcp.json`, if one is known.
    #[must_use]
    pub fn user_config_dir(&self) -> Option<PathBuf> {
        self.user_dir.clone().or_else(|| self.user_home.as_ref().map(|home| home.join(".harness")))
    }

    /// Locate the home directory through `HOME` (or `USERPROFILE` on Windows).
    #[must_use]
    pub fn from_env(workspace: Option<PathBuf>, env: &dyn EnvLookup) -> Self {
        let user_home = env
            .var("HOME")
            .or_else(|| env.var("USERPROFILE"))
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        Self { user_home, workspace, user_dir: None }
    }

    /// Candidate files in increasing order of precedence.
    #[must_use]
    pub fn sources(&self) -> Vec<ConfigSource> {
        let mut sources = Vec::new();
        if let Some(directory) = self.user_config_dir() {
            sources.push(ConfigSource {
                path: directory.join("mcp.json"),
                scope: ConfigScope::User,
                base_dir: None,
            });
        }
        if let Some(workspace) = &self.workspace {
            for path in [workspace.join(".mcp.json"), workspace.join(".harness").join("mcp.json")] {
                sources.push(ConfigSource {
                    path,
                    scope: ConfigScope::Project,
                    base_dir: Some(workspace.clone()),
                });
            }
        }
        sources
    }

    /// Default location of the trust store, `~/.harness/mcp-trust.json`.
    #[must_use]
    pub fn trust_store_path(&self) -> Option<PathBuf> {
        self.user_config_dir().map(|directory| directory.join("mcp-trust.json"))
    }
}

/// Load and merge every configuration file that exists.
///
/// This never fails as a whole: an unreadable file or an invalid definition becomes a
/// [`ConfigIssue`] so that one mistake cannot disable every other server.
#[must_use]
pub fn load_mcp_config(locations: &McpConfigLocations, env: &dyn EnvLookup) -> McpServers {
    let mut merged = McpServers::default();
    for source in locations.sources() {
        let text = match read_bounded(&source.path) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(message) => {
                merged.issues.push(ConfigIssue {
                    source: source.path.clone(),
                    scope: source.scope,
                    server: None,
                    message,
                });
                continue;
            }
        };
        match parse_mcp_config(&text, &source, env) {
            Ok(parsed) => merged.merge(parsed),
            Err(error) => merged.issues.push(ConfigIssue {
                source: source.path.clone(),
                scope: source.scope,
                server: None,
                message: match error {
                    McpError::Configuration(message) => message,
                    other => other.to_string(),
                },
            }),
        }
    }
    merged
}

fn read_bounded(path: &Path) -> Result<Option<String>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not be opened: {error}")),
    };
    let mut text = String::new();
    file.take(MAX_CONFIG_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("could not be read: {error}"))?;
    if text.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(format!("is larger than the {MAX_CONFIG_FILE_BYTES}-byte limit"));
    }
    Ok(Some(text))
}

/// Parse one configuration document.
///
/// Returns an error only when the document as a whole is unusable. Problems confined to one
/// server are reported in [`McpServers::issues`] and the remaining servers are still returned.
pub fn parse_mcp_config(
    text: &str,
    source: &ConfigSource,
    env: &dyn EnvLookup,
) -> Result<McpServers, McpError> {
    let root: Value = serde_json::from_str(text)
        .map_err(|error| McpError::Configuration(format!("is not valid JSON: {error}")))?;
    let Some(root) = root.as_object() else {
        return Err(McpError::Configuration(
            "must contain a JSON object such as {\"mcpServers\": {...}}".into(),
        ));
    };
    let definitions = match root.get("mcpServers") {
        None | Some(Value::Null) => return Ok(McpServers::default()),
        Some(Value::Object(definitions)) => definitions,
        Some(_) => {
            return Err(McpError::Configuration(
                "`mcpServers` must be an object mapping server names to definitions".into(),
            ));
        }
    };
    if definitions.len() > MAX_SERVERS_PER_FILE {
        return Err(McpError::Configuration(format!(
            "defines {} servers; at most {MAX_SERVERS_PER_FILE} are supported",
            definitions.len()
        )));
    }
    let mut parsed = McpServers::default();
    for (name, definition) in definitions {
        match parse_server(name, definition, source, env) {
            Ok(server) => parsed.servers.push(server),
            Err(message) => parsed.issues.push(ConfigIssue {
                source: source.path.clone(),
                scope: source.scope,
                server: Some(name.clone()),
                message,
            }),
        }
    }
    parsed.servers.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(parsed)
}

/// Check that a server name can be embedded unambiguously in `mcp__<server>__<tool>`.
pub fn validate_server_name(name: &str) -> Result<(), McpError> {
    let problem = if name.is_empty() {
        Some("must not be empty".to_owned())
    } else if name.len() > MAX_SERVER_NAME_BYTES {
        Some(format!("is {} bytes long; the limit is {MAX_SERVER_NAME_BYTES}", name.len()))
    } else if !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)) {
        Some("may only contain ASCII letters, digits, `_` and `-`".to_owned())
    } else if name.contains("__") {
        Some("must not contain `__`, which separates the server from the tool name".to_owned())
    } else if name.starts_with('_') || name.ends_with('_') {
        Some("must not start or end with `_`".to_owned())
    } else {
        None
    };
    match problem {
        Some(problem) => {
            Err(McpError::Configuration(format!("server name {name:?} {problem}; rename it")))
        }
        None => Ok(()),
    }
}

fn parse_server(
    name: &str,
    definition: &Value,
    source: &ConfigSource,
    env: &dyn EnvLookup,
) -> Result<McpServerConfig, String> {
    validate_server_name(name).map_err(|error| match error {
        McpError::Configuration(message) => message,
        other => other.to_string(),
    })?;
    let Some(object) = definition.as_object() else {
        return Err("definition must be a JSON object".into());
    };
    let fields = Fields { object, env };
    let transport = parse_transport(&fields, source)?;
    let enabled = match (fields.boolean("enabled")?, fields.boolean("disabled")?) {
        (Some(enabled), Some(disabled)) if enabled == disabled => {
            return Err("`enabled` and `disabled` contradict each other; keep only one".into());
        }
        (Some(enabled), _) => enabled,
        (None, Some(disabled)) => !disabled,
        (None, None) => true,
    };
    Ok(McpServerConfig {
        name: name.to_owned(),
        scope: source.scope,
        source: source.path.clone(),
        transport,
        enabled,
        startup_timeout: fields.millis("startup_timeout_ms")?.unwrap_or(DEFAULT_STARTUP_TIMEOUT),
        request_timeout: fields.millis("timeout_ms")?.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        tools: parse_tool_filter(object)?,
        fingerprint: fingerprint(name, definition),
    })
}

fn parse_transport(
    fields: &Fields<'_>,
    source: &ConfigSource,
) -> Result<McpTransportConfig, String> {
    let has_command = fields.object.contains_key("command");
    let has_url = fields.object.contains_key("url");
    let kind = match fields.string("type")? {
        Some("stdio") => "stdio",
        Some("http" | "streamable-http" | "streamable_http" | "streamableHttp") => "http",
        Some("sse") => "sse",
        Some(other) => {
            return Err(format!(
                "unsupported `type` {other:?}; use \"stdio\", \"http\" or \"sse\""
            ));
        }
        None if has_command && has_url => {
            return Err("defines both `command` and `url`; keep one or set `type`".into());
        }
        None if has_command => "stdio",
        None if has_url => "http",
        None => {
            return Err(
                "needs either `command` (stdio server) or `url` (HTTP server) to be set".into()
            );
        }
    };
    if kind == "stdio" {
        for key in ["url", "headers", "bearer_token"] {
            if fields.object.contains_key(key) {
                return Err(format!("`{key}` is not valid for a stdio server; remove it"));
            }
        }
        let command =
            fields.expanded("command")?.ok_or("a stdio server needs `command` to be set")?;
        if command.trim().is_empty() {
            return Err("`command` must not be empty".into());
        }
        let env = fields.string_map("env")?;
        for key in env.keys() {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(format!("`env` has an invalid variable name {key:?}"));
            }
        }
        let cwd = match (fields.expanded("cwd")?, &source.base_dir) {
            (Some(cwd), _) if cwd.is_empty() => return Err("`cwd` must not be empty".into()),
            (Some(cwd), Some(base)) => Some(base.join(cwd)),
            (Some(cwd), None) => Some(PathBuf::from(cwd)),
            (None, Some(base)) if source.scope == ConfigScope::Project => Some(base.clone()),
            (None, _) => None,
        };
        return Ok(McpTransportConfig::Stdio {
            command,
            args: fields.string_list("args")?,
            env,
            cwd,
        });
    }

    for key in ["command", "args", "env", "cwd"] {
        if fields.object.contains_key(key) {
            return Err(format!("`{key}` is not valid for an HTTP server; remove it"));
        }
    }
    let url = fields.expanded("url")?.ok_or("an HTTP server needs `url` to be set")?;
    let parsed = reqwest::Url::parse(&url)
        .map_err(|error| format!("`url` is not a valid URL ({error}): {}", redact_url(&url)))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "`url` must be an http:// or https:// URL with a host, got {}",
            redact_url(&url)
        ));
    }
    let mut headers = fields.string_map("headers")?;
    if let Some(token) = fields.expanded("bearer_token")? {
        if headers.keys().any(|name| name.eq_ignore_ascii_case("authorization")) {
            return Err(
                "sets both `bearer_token` and an `Authorization` header; keep only one".into()
            );
        }
        if token.is_empty() {
            return Err("`bearer_token` expanded to an empty string".into());
        }
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    }
    for (name, value) in &headers {
        if HeaderName::from_bytes(name.as_bytes()).is_err() {
            return Err(format!("`headers` has an invalid header name {name:?}"));
        }
        if HeaderValue::from_str(value).is_err() {
            return Err(format!(
                "header {name:?} has a value that is not valid in HTTP (control characters?)"
            ));
        }
    }
    Ok(if kind == "sse" {
        McpTransportConfig::Sse { url, headers }
    } else {
        McpTransportConfig::Http { url, headers }
    })
}

fn parse_tool_filter(object: &Map<String, Value>) -> Result<ToolFilter, String> {
    let filter = match object.get("tools") {
        None | Some(Value::Null) => return Ok(ToolFilter::default()),
        Some(Value::Object(filter)) => filter,
        Some(_) => {
            return Err("`tools` must be an object like {\"allow\": [...], \"deny\": [...]}".into());
        }
    };
    if let Some(unknown) = filter.keys().find(|key| !matches!(key.as_str(), "allow" | "deny")) {
        return Err(format!("`tools.{unknown}` is not supported; use `allow` and `deny`"));
    }
    let patterns = |key: &str| -> Result<Option<Vec<String>>, String> {
        let Some(value) = filter.get(key).filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let invalid = || format!("`tools.{key}` must be an array of non-empty tool name patterns");
        value
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(|pattern| match pattern.as_str() {
                Some(pattern) if !pattern.is_empty() => Ok(pattern.to_owned()),
                _ => Err(invalid()),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    };
    Ok(ToolFilter { allow: patterns("allow")?, deny: patterns("deny")?.unwrap_or_default() })
}

struct Fields<'a> {
    object: &'a Map<String, Value>,
    env: &'a dyn EnvLookup,
}

impl<'a> Fields<'a> {
    fn present(&self, key: &str) -> Option<&'a Value> {
        self.object.get(key).filter(|value| !value.is_null())
    }

    fn string(&self, key: &str) -> Result<Option<&'a str>, String> {
        match self.present(key) {
            None => Ok(None),
            Some(value) => {
                value.as_str().map(Some).ok_or_else(|| format!("`{key}` must be a string"))
            }
        }
    }

    fn expand(&self, key: &str, value: &str) -> Result<String, String> {
        expand_env(value, self.env).map_err(|error| format!("`{key}`: {error}"))
    }

    fn expanded(&self, key: &str) -> Result<Option<String>, String> {
        self.string(key)?.map(|value| self.expand(key, value)).transpose()
    }

    fn boolean(&self, key: &str) -> Result<Option<bool>, String> {
        match self.present(key) {
            None => Ok(None),
            Some(value) => {
                value.as_bool().map(Some).ok_or_else(|| format!("`{key}` must be true or false"))
            }
        }
    }

    fn millis(&self, key: &str) -> Result<Option<Duration>, String> {
        match self.present(key) {
            None => Ok(None),
            Some(value) => match value.as_u64() {
                Some(millis) if (1..=MAX_TIMEOUT_MS).contains(&millis) => {
                    Ok(Some(Duration::from_millis(millis)))
                }
                _ => Err(format!(
                    "`{key}` must be a whole number of milliseconds between 1 and {MAX_TIMEOUT_MS}"
                )),
            },
        }
    }

    fn string_list(&self, key: &str) -> Result<Vec<String>, String> {
        let Some(value) = self.present(key) else { return Ok(Vec::new()) };
        let invalid = || format!("`{key}` must be an array of strings");
        value
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(|item| self.expand(key, item.as_str().ok_or_else(invalid)?))
            .collect()
    }

    fn string_map(&self, key: &str) -> Result<BTreeMap<String, String>, String> {
        let Some(value) = self.present(key) else { return Ok(BTreeMap::new()) };
        let invalid = || format!("`{key}` must be an object with string values");
        value
            .as_object()
            .ok_or_else(invalid)?
            .iter()
            .map(|(name, item)| {
                let field = format!("{key}.{name}");
                Ok((name.clone(), self.expand(&field, item.as_str().ok_or_else(invalid)?)?))
            })
            .collect()
    }
}

fn fingerprint(name: &str, definition: &Value) -> String {
    let mut canonical = String::new();
    write_canonical(definition, &mut canonical);
    let mut hasher = Sha256::new();
    hasher.update(b"harness-mcp-server-v1\0");
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical.as_bytes());
    format!("sha256:{}", hex(&hasher.finalize()))
}

/// Serialize with sorted keys and no insignificant whitespace, independent of how the file was
/// formatted or how `serde_json` orders maps.
fn write_canonical(value: &Value, output: &mut String) {
    match value {
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical(item, output);
            }
            output.push(']');
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            output.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&Value::String(key.clone()).to_string());
                output.push(':');
                write_canonical(&object[key], output);
            }
            output.push('}');
        }
        scalar => output.push_str(&scalar.to_string()),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn env() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("HOME".to_owned(), "/home/dev".to_owned()),
            ("API_KEY".to_owned(), ["key", "from", "env"].join("-")),
        ])
    }

    fn user_source() -> ConfigSource {
        ConfigSource {
            path: PathBuf::from("/home/dev/.harness/mcp.json"),
            scope: ConfigScope::User,
            base_dir: None,
        }
    }

    fn project_source() -> ConfigSource {
        ConfigSource {
            path: PathBuf::from("/work/repo/.mcp.json"),
            scope: ConfigScope::Project,
            base_dir: Some(PathBuf::from("/work/repo")),
        }
    }

    fn parse(document: Value, source: &ConfigSource) -> McpServers {
        parse_mcp_config(&document.to_string(), source, &env()).unwrap()
    }

    fn only_issue(definition: Value) -> String {
        let parsed = parse(json!({ "mcpServers": { "srv": definition } }), &user_source());
        assert!(parsed.servers.is_empty(), "expected the definition to be rejected");
        assert_eq!(parsed.issues.len(), 1);
        assert_eq!(parsed.issues[0].server.as_deref(), Some("srv"));
        parsed.issues[0].message.clone()
    }

    #[test]
    fn parses_stdio_servers_with_expansion_and_defaults() {
        let parsed = parse(
            json!({ "mcpServers": { "files": {
                "command": "${HOME}/bin/server",
                "args": ["--root", "${ROOT:-/srv}"],
                "env": { "KEY": "${API_KEY}" },
                "cwd": "${HOME}/work"
            } } }),
            &user_source(),
        );
        assert!(parsed.issues.is_empty());
        let server = parsed.get("files").unwrap();
        assert!(server.enabled);
        assert!(!server.requires_trust());
        assert_eq!(server.startup_timeout, DEFAULT_STARTUP_TIMEOUT);
        assert_eq!(server.request_timeout, DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(server.tools, ToolFilter::default());
        assert_eq!(
            server.transport,
            McpTransportConfig::Stdio {
                command: "/home/dev/bin/server".into(),
                args: vec!["--root".into(), "/srv".into()],
                env: BTreeMap::from([("KEY".to_owned(), "key-from-env".to_owned())]),
                cwd: Some(PathBuf::from("/home/dev/work")),
            }
        );
        assert_eq!(server.summary(), "stdio: /home/dev/bin/server --root /srv");
    }

    #[test]
    fn parses_http_and_sse_servers_with_static_auth() {
        let parsed = parse(
            json!({ "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": "https://mcp.example.test/mcp",
                    "headers": { "X-Api-Key": "${API_KEY}" },
                    "timeout_ms": 5000,
                    "startup_timeout_ms": 1500
                },
                "inferred": { "url": "http://localhost:9000/mcp", "bearer_token": "${API_KEY}" },
                "legacy": { "type": "sse", "url": "http://localhost:9001/sse" }
            } }),
            &user_source(),
        );
        assert!(parsed.issues.is_empty(), "{:?}", parsed.issues);
        let remote = parsed.get("remote").unwrap();
        assert_eq!(remote.request_timeout, Duration::from_millis(5000));
        assert_eq!(remote.startup_timeout, Duration::from_millis(1500));
        assert_eq!(
            remote.transport,
            McpTransportConfig::Http {
                url: "https://mcp.example.test/mcp".into(),
                headers: BTreeMap::from([("X-Api-Key".to_owned(), "key-from-env".to_owned())]),
            }
        );
        let McpTransportConfig::Http { headers, .. } = &parsed.get("inferred").unwrap().transport
        else {
            panic!("a bare url must select streamable HTTP");
        };
        assert_eq!(headers["Authorization"], "Bearer key-from-env");
        assert_eq!(parsed.get("legacy").unwrap().transport.kind(), "sse");
    }

    #[test]
    fn project_servers_default_to_the_workspace_and_require_trust() {
        let parsed = parse(
            json!({ "mcpServers": {
                "plain": { "command": "server" },
                "nested": { "command": "server", "cwd": "tools/mcp" }
            } }),
            &project_source(),
        );
        let plain = parsed.get("plain").unwrap();
        assert!(plain.requires_trust());
        let cwd = |server: &McpServerConfig| match &server.transport {
            McpTransportConfig::Stdio { cwd, .. } => cwd.clone(),
            _ => None,
        };
        assert_eq!(cwd(plain), Some(PathBuf::from("/work/repo")));
        assert_eq!(cwd(parsed.get("nested").unwrap()), Some(PathBuf::from("/work/repo/tools/mcp")));
    }

    #[test]
    fn enabled_and_disabled_flags_are_honoured() {
        let parsed = parse(
            json!({ "mcpServers": {
                "off": { "command": "server", "enabled": false },
                "legacy-off": { "command": "server", "disabled": true },
                "on": { "command": "server", "disabled": false }
            } }),
            &user_source(),
        );
        assert!(!parsed.get("off").unwrap().enabled);
        assert!(!parsed.get("legacy-off").unwrap().enabled);
        assert!(parsed.get("on").unwrap().enabled);
        assert!(
            only_issue(json!({ "command": "x", "enabled": true, "disabled": true }))
                .contains("contradict")
        );
    }

    #[test]
    fn tool_filters_support_allow_deny_and_globs() {
        let parsed = parse(
            json!({ "mcpServers": { "srv": {
                "command": "server",
                "tools": { "allow": ["read_*", "search"], "deny": ["read_secret*"] }
            } } }),
            &user_source(),
        );
        let filter = &parsed.get("srv").unwrap().tools;
        assert!(filter.permits("read_file"));
        assert!(filter.permits("search"));
        assert!(!filter.permits("read_secrets"));
        assert!(!filter.permits("write_file"));
        assert!(!filter.permits("searching"));

        let deny_only = ToolFilter { allow: None, deny: vec!["*delete*".into()] };
        assert!(deny_only.permits("read"));
        assert!(!deny_only.permits("bulk_delete_rows"));
        assert!(glob_matches("*", ""));
        assert!(glob_matches("a*b*c", "aXXbYYc"));
        assert!(!glob_matches("a*b*c", "aXXbYY"));
        assert!(!glob_matches("", "a"));
    }

    #[test]
    fn invalid_definitions_are_reported_with_actionable_messages() {
        assert!(only_issue(json!("npx server")).contains("must be a JSON object"));
        assert!(only_issue(json!({})).contains("either `command`"));
        assert!(only_issue(json!({ "command": "x", "url": "http://h/" })).contains("both"));
        assert!(only_issue(json!({ "type": "websocket", "url": "ws://h/" })).contains("\"sse\""));
        assert!(only_issue(json!({ "command": "  " })).contains("must not be empty"));
        assert!(only_issue(json!({ "command": 7 })).contains("`command` must be a string"));
        assert!(only_issue(json!({ "command": "x", "args": "--flag" })).contains("`args`"));
        assert!(only_issue(json!({ "command": "x", "args": [1] })).contains("array of strings"));
        assert!(only_issue(json!({ "command": "x", "env": { "A": 1 } })).contains("`env`"));
        assert!(only_issue(json!({ "command": "x", "env": { "A=B": "1" } })).contains("A=B"));
        assert!(only_issue(json!({ "command": "x", "headers": {} })).contains("stdio"));
        assert!(only_issue(json!({ "url": "ftp://host/x" })).contains("http://"));
        assert!(only_issue(json!({ "url": "not a url" })).contains("not a valid URL"));
        assert!(only_issue(json!({ "url": "http://h/", "args": [] })).contains("HTTP server"));
        assert!(
            only_issue(json!({ "url": "http://h/", "headers": { "bad name": "v" } }))
                .contains("invalid header name")
        );
        assert!(
            only_issue(json!({ "url": "http://h/", "headers": { "X": "a\nb" } }))
                .contains("not valid in HTTP")
        );
        assert!(
            only_issue(json!({
                "url": "http://h/", "bearer_token": "t", "headers": { "authorization": "x" }
            }))
            .contains("keep only one")
        );
        assert!(only_issue(json!({ "command": "x", "timeout_ms": 0 })).contains("`timeout_ms`"));
        assert!(only_issue(json!({ "command": "x", "timeout_ms": "5s" })).contains("millisecond"));
        assert!(
            only_issue(json!({ "command": "x", "startup_timeout_ms": -1 }))
                .contains("`startup_timeout_ms`")
        );
        assert!(only_issue(json!({ "command": "x", "enabled": "yes" })).contains("true or false"));
        assert!(only_issue(json!({ "command": "x", "tools": ["a"] })).contains("`tools`"));
        assert!(only_issue(json!({ "command": "x", "tools": { "only": [] } })).contains("only"));
        assert!(
            only_issue(json!({ "command": "x", "tools": { "allow": [""] } }))
                .contains("`tools.allow`")
        );
    }

    #[test]
    fn missing_environment_variables_name_the_field_and_variable() {
        let message = only_issue(json!({ "command": "x", "env": { "TOKEN": "${NOT_SET}" } }));
        assert!(message.contains("`env.TOKEN`"), "{message}");
        assert!(message.contains("NOT_SET"), "{message}");
        assert!(message.contains("${NOT_SET:-value}"), "{message}");
        assert!(only_issue(json!({ "url": "${NOPE}" })).contains("`url`"));
    }

    #[test]
    fn server_names_are_restricted() {
        for name in ["a", "my-server", "Server_2", &"n".repeat(MAX_SERVER_NAME_BYTES)] {
            validate_server_name(name).unwrap();
        }
        let too_long = "n".repeat(MAX_SERVER_NAME_BYTES + 1);
        for name in ["", "has space", "dots.bad", "uni✓", "a__b", "_lead", "trail_", &too_long] {
            let error = validate_server_name(name).unwrap_err();
            assert!(
                matches!(&error, McpError::Configuration(message) if message.contains("rename"))
            );
        }
        let parsed = parse(
            json!({ "mcpServers": { "bad name": { "command": "x" }, "good": { "command": "x" } } }),
            &user_source(),
        );
        assert_eq!(parsed.servers.len(), 1);
        assert_eq!(parsed.issues[0].server.as_deref(), Some("bad name"));
        assert!(parsed.issues[0].to_string().contains("mcp.json: server \"bad name\""));
    }

    #[test]
    fn unusable_documents_are_errors() {
        let source = user_source();
        let parse = |text: &str| parse_mcp_config(text, &source, &env());
        assert!(matches!(parse("{ nope"), Err(McpError::Configuration(m)) if m.contains("JSON")));
        assert!(matches!(parse("[]"), Err(McpError::Configuration(m)) if m.contains("mcpServers")));
        assert!(matches!(
            parse(r#"{"mcpServers": []}"#),
            Err(McpError::Configuration(m)) if m.contains("must be an object")
        ));
        assert_eq!(parse("{}").unwrap(), McpServers::default());
        assert_eq!(parse(r#"{"mcpServers": null}"#).unwrap(), McpServers::default());
        let many: Map<String, Value> = (0..=MAX_SERVERS_PER_FILE)
            .map(|index| (format!("s{index}"), json!({ "command": "x" })))
            .collect();
        assert!(matches!(
            parse(&json!({ "mcpServers": many }).to_string()),
            Err(McpError::Configuration(m)) if m.contains("at most")
        ));
    }

    #[test]
    fn fingerprints_are_stable_and_sensitive_to_the_definition() {
        let source = project_source();
        let fingerprint_of = |text: &str| {
            parse_mcp_config(text, &source, &env()).unwrap().get("srv").unwrap().fingerprint.clone()
        };
        let base = fingerprint_of(
            r#"{"mcpServers":{"srv":{"command":"run","args":["a","b"],"env":{"K":"${API_KEY}"}}}}"#,
        );
        assert!(base.starts_with("sha256:"));
        assert_eq!(base.len(), "sha256:".len() + 64);
        // Key order and whitespace do not matter.
        assert_eq!(
            base,
            fingerprint_of(
                r#"{ "mcpServers": { "srv": { "env": { "K": "${API_KEY}" },
                    "args": ["a", "b"], "command": "run" } } }"#
            )
        );
        // The fingerprint covers the definition as written, not the expanded secret.
        let other_env = BTreeMap::from([("API_KEY".to_owned(), "different".to_owned())]);
        let rotated = parse_mcp_config(
            r#"{"mcpServers":{"srv":{"command":"run","args":["a","b"],"env":{"K":"${API_KEY}"}}}}"#,
            &source,
            &other_env,
        )
        .unwrap();
        assert_eq!(rotated.get("srv").unwrap().fingerprint(), base);
        // Any change to the definition, including argument order, changes it.
        for changed in [
            r#"{"mcpServers":{"srv":{"command":"run","args":["b","a"],"env":{"K":"${API_KEY}"}}}}"#,
            r#"{"mcpServers":{"srv":{"command":"run2","args":["a","b"],"env":{"K":"${API_KEY}"}}}}"#,
            r#"{"mcpServers":{"srv":{"command":"run","args":["a","b"],"env":{"K":"x"}}}}"#,
            r#"{"mcpServers":{"srv":{"command":"run","args":["a","b"],"env":{"K":"${API_KEY}"},"tools":{"deny":[]}}}}"#,
        ] {
            assert_ne!(base, fingerprint_of(changed), "{changed}");
        }
        // The same definition under another name is a different server.
        let renamed = parse_mcp_config(
            r#"{"mcpServers":{"other":{"command":"run","args":["a","b"],"env":{"K":"${API_KEY}"}}}}"#,
            &source,
            &env(),
        )
        .unwrap();
        assert_ne!(renamed.get("other").unwrap().fingerprint(), base);
    }

    #[test]
    fn debug_output_never_contains_credentials() {
        let secret = ["very", "secret", "value"].join("-");
        let document = json!({ "mcpServers": {
            "http": {
                "url": format!("https://user:{secret}@host.test/mcp?key={secret}"),
                "headers": { "X-Key": secret }
            },
            "stdio": { "command": "run", "env": { "TOKEN": secret } }
        } });
        let parsed = parse(document, &user_source());
        assert_eq!(parsed.servers.len(), 2);
        let rendered = format!("{parsed:?} {}", parsed.get("http").unwrap().summary());
        assert!(!rendered.contains(&secret), "{rendered}");
        assert!(rendered.contains("X-Key"));
        assert!(rendered.contains("TOKEN"));
        assert!(rendered.contains("host.test/mcp"));
    }

    #[test]
    fn loads_and_merges_files_by_precedence() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".harness")).unwrap();
        fs::create_dir_all(workspace.path().join(".harness")).unwrap();
        fs::write(
            home.path().join(".harness/mcp.json"),
            json!({ "mcpServers": {
                "user-only": { "command": "user" },
                "shared": { "command": "from-user" },
                "shadowed": { "command": "from-user" }
            } })
            .to_string(),
        )
        .unwrap();
        fs::write(
            workspace.path().join(".mcp.json"),
            json!({ "mcpServers": {
                "shared": { "command": "from-dot-mcp" },
                "dot-only": { "url": "http://localhost:1/mcp" },
                "shadowed": { "command": 5 }
            } })
            .to_string(),
        )
        .unwrap();
        fs::write(
            workspace.path().join(".harness/mcp.json"),
            json!({ "mcpServers": { "shared": { "command": "from-harness" } } }).to_string(),
        )
        .unwrap();

        let locations = McpConfigLocations::new(
            Some(home.path().to_path_buf()),
            Some(workspace.path().to_path_buf()),
        );
        let loaded = load_mcp_config(&locations, &env());
        let names: Vec<&str> = loaded.servers.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(names, ["dot-only", "shared", "user-only"]);
        let shared = loaded.get("shared").unwrap();
        assert_eq!(shared.summary(), "stdio: from-harness");
        assert_eq!(shared.scope, ConfigScope::Project);
        assert_eq!(shared.source, workspace.path().join(".harness/mcp.json"));
        assert_eq!(loaded.get("user-only").unwrap().scope, ConfigScope::User);
        // An invalid higher-precedence definition replaces the valid lower one.
        assert_eq!(loaded.issues.len(), 1);
        assert_eq!(loaded.issues[0].server.as_deref(), Some("shadowed"));
        assert_eq!(loaded.issues[0].scope, ConfigScope::Project);
    }

    #[test]
    fn missing_files_are_skipped_and_broken_files_do_not_block_others() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let locations = McpConfigLocations::new(
            Some(home.path().to_path_buf()),
            Some(workspace.path().to_path_buf()),
        );
        assert_eq!(load_mcp_config(&locations, &env()), McpServers::default());

        fs::create_dir_all(home.path().join(".harness")).unwrap();
        fs::write(
            home.path().join(".harness/mcp.json"),
            r#"{"mcpServers":{"ok":{"command":"x"}}}"#,
        )
        .unwrap();
        fs::write(workspace.path().join(".mcp.json"), "{ not json").unwrap();
        let oversized = " ".repeat(usize::try_from(MAX_CONFIG_FILE_BYTES).unwrap() + 1);
        fs::create_dir_all(workspace.path().join(".harness")).unwrap();
        fs::write(workspace.path().join(".harness/mcp.json"), oversized).unwrap();

        let loaded = load_mcp_config(&locations, &env());
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.issues.len(), 2);
        assert!(loaded.issues[0].message.contains("not valid JSON"));
        assert!(loaded.issues[0].server.is_none());
        assert!(loaded.issues[1].message.contains("larger than"));
    }

    #[test]
    fn locations_come_from_the_injected_environment() {
        let locations = McpConfigLocations::from_env(Some(PathBuf::from("/work/repo")), &env());
        let sources = locations.sources();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].path, PathBuf::from("/home/dev/.harness/mcp.json"));
        assert_eq!(sources[0].scope, ConfigScope::User);
        assert_eq!(sources[1].path, PathBuf::from("/work/repo/.mcp.json"));
        assert_eq!(sources[2].path, PathBuf::from("/work/repo/.harness/mcp.json"));
        assert_eq!(sources[2].base_dir, Some(PathBuf::from("/work/repo")));
        assert_eq!(
            locations.trust_store_path(),
            Some(PathBuf::from("/home/dev/.harness/mcp-trust.json"))
        );
        let windows = BTreeMap::from([("USERPROFILE".to_owned(), "C:\\Users\\dev".to_owned())]);
        assert!(McpConfigLocations::from_env(None, &windows).user_home.is_some());
        let none = McpConfigLocations::from_env(None, &BTreeMap::<String, String>::new());
        assert!(none.sources().is_empty());
        assert!(none.trust_store_path().is_none());
    }

    #[test]
    fn a_relocated_user_directory_holds_the_config_and_the_trust_store() {
        let locations =
            McpConfigLocations::in_user_dir("/data/harness", Some(PathBuf::from("/work")));
        let sources = locations.sources();
        assert_eq!(sources[0].path, Path::new("/data/harness/mcp.json"));
        assert_eq!(sources[0].scope, ConfigScope::User);
        assert_eq!(sources.len(), 3);
        assert_eq!(
            locations.trust_store_path().as_deref(),
            Some(Path::new("/data/harness/mcp-trust.json"))
        );

        let home = McpConfigLocations::new(Some(PathBuf::from("/home/me")), None);
        assert_eq!(home.sources()[0].path, Path::new("/home/me/.harness/mcp.json"));
        assert_eq!(McpConfigLocations::new(None, None).trust_store_path(), None);
    }
}
