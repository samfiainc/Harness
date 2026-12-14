use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Environment variable holding the bearer token required from clients.
pub const ENV_TOKEN: &str = "HARNESS_SERVER_TOKEN";
/// Environment variable holding the socket address to bind, e.g. `127.0.0.1:4096`.
pub const ENV_BIND: &str = "HARNESS_SERVER_BIND";
/// Environment variable holding a comma-separated list of extra allowed `Host` names.
pub const ENV_ALLOWED_HOSTS: &str = "HARNESS_SERVER_ALLOWED_HOSTS";
/// Environment variable holding a comma-separated CORS origin allow-list.
pub const ENV_ALLOWED_ORIGINS: &str = "HARNESS_SERVER_ALLOWED_ORIGINS";

/// The default port; the default address is always loopback.
pub const DEFAULT_PORT: u16 = 4096;

const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ADMISSION_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;
const DEFAULT_MAX_RETAINED_RUNS: usize = 1024;
const DEFAULT_RUN_RETRY_AFTER: Duration = Duration::from_secs(1);
const DEFAULT_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const MIN_TOKEN_BYTES: usize = 16;
const MAX_TOKEN_BYTES: usize = 4096;

/// Limits and security policy applied at the HTTP boundary.
///
/// The defaults are safe for a local developer machine: loopback bind, only
/// loopback `Host` names accepted, every browser `Origin` rejected, and no
/// authentication. Binding a non-loopback address requires [`auth_token`].
///
/// [`auth_token`]: ServerConfig::auth_token
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Address used by [`Server::bind`](crate::Server::bind). Loopback by default.
    pub bind_addr: SocketAddr,
    /// Maximum accepted request body and WebSocket message size.
    pub max_body_bytes: usize,
    /// Time limit for ordinary request/response routes.
    pub request_timeout: Duration,
    /// Time limit for the synchronous `POST .../admissions` route, which waits for
    /// a whole run. Exceeding it cancels the run.
    pub admission_timeout: Duration,
    /// Maximum number of runs executing at once across all sessions.
    pub max_concurrent_runs: usize,
    /// `Retry-After` advertised when the run concurrency limit is reached.
    pub run_retry_after: Duration,
    /// Number of finished run reports kept in memory. Older runs are still
    /// answered from the durable event log, without the final response text.
    pub max_retained_runs: usize,
    /// When set, every route except `GET /v1/health` requires
    /// `Authorization: Bearer <token>`.
    pub auth_token: Option<AuthToken>,
    /// Extra `Host` names accepted besides `localhost`, `127.0.0.1` and `[::1]`
    /// (ports are ignored). Needed when clients reach the server by another name.
    pub allowed_hosts: Vec<String>,
    /// Browser origins (`scheme://host[:port]`) allowed to call the API with
    /// CORS. Requests carrying any other `Origin` are rejected. Empty by default.
    pub allowed_origins: Vec<String>,
    /// Interval between SSE keep-alive comments and WebSocket pings.
    pub keep_alive_interval: Duration,
    /// How long graceful shutdown waits for cancelled runs to reach a durable
    /// terminal state, and then for open connections to close.
    pub shutdown_grace: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_PORT),
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            admission_timeout: DEFAULT_ADMISSION_TIMEOUT,
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            run_retry_after: DEFAULT_RUN_RETRY_AFTER,
            max_retained_runs: DEFAULT_MAX_RETAINED_RUNS,
            auth_token: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            keep_alive_interval: DEFAULT_KEEP_ALIVE_INTERVAL,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }
}

impl ServerConfig {
    /// Defaults overlaid with `HARNESS_SERVER_*` environment variables.
    pub fn from_env() -> Result<Self, ServerConfigError> {
        Self::default().with_overrides(|name| std::env::var(name).ok())
    }

    /// Overlay settings from a variable lookup. Unset and blank variables are
    /// ignored; malformed values are errors rather than silently dropped.
    pub fn with_overrides(
        mut self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ServerConfigError> {
        let get = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        if let Some(token) = get(ENV_TOKEN) {
            self.auth_token = Some(AuthToken::new(token.trim())?);
        }
        if let Some(bind) = get(ENV_BIND) {
            self.bind_addr = bind
                .trim()
                .parse()
                .map_err(|_| ServerConfigError::InvalidBindAddress(bind.trim().to_owned()))?;
        }
        if let Some(hosts) = get(ENV_ALLOWED_HOSTS) {
            self.allowed_hosts = split_list(&hosts);
        }
        if let Some(origins) = get(ENV_ALLOWED_ORIGINS) {
            self.allowed_origins = split_list(&origins);
        }
        self.validated()
    }

    /// Check limits and normalise the host and origin allow-lists.
    pub fn validated(mut self) -> Result<Self, ServerConfigError> {
        for (field, zero) in [
            ("max_body_bytes", self.max_body_bytes == 0),
            ("request_timeout", self.request_timeout.is_zero()),
            ("admission_timeout", self.admission_timeout.is_zero()),
            ("max_concurrent_runs", self.max_concurrent_runs == 0),
            ("keep_alive_interval", self.keep_alive_interval.is_zero()),
        ] {
            if zero {
                return Err(ServerConfigError::Zero { field });
            }
        }
        self.allowed_hosts = self
            .allowed_hosts
            .iter()
            .map(|host| {
                normalize_host(host).ok_or_else(|| ServerConfigError::InvalidHost(host.clone()))
            })
            .collect::<Result<_, _>>()?;
        self.allowed_origins = self
            .allowed_origins
            .iter()
            .map(|origin| {
                normalize_origin(origin)
                    .ok_or_else(|| ServerConfigError::InvalidOrigin(origin.clone()))
            })
            .collect::<Result<_, _>>()?;
        Ok(self)
    }
}

fn split_list(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|item| !item.is_empty()).map(str::to_owned).collect()
}

/// Lower-case a `Host` header value and strip its port. Returns `None` for
/// values that are not a plain host name, IPv4 address or bracketed IPv6 address.
pub(crate) fn normalize_host(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let host = if let Some(rest) = value.strip_prefix('[') {
        let (address, port) = rest.split_once(']')?;
        address.parse::<std::net::Ipv6Addr>().ok()?;
        valid_port_suffix(port)?;
        format!("[{address}]")
    } else {
        let (host, port) = match value.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (value.as_str(), None),
        };
        if let Some(port) = port {
            port.parse::<u16>().ok()?;
        }
        host.to_owned()
    };
    let valid = !host.is_empty()
        && host.len() <= 255
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'[' | b']' | b':')
        });
    valid.then_some(host)
}

fn valid_port_suffix(suffix: &str) -> Option<()> {
    match suffix.strip_prefix(':') {
        Some(port) => port.parse::<u16>().ok().map(|_| ()),
        None => suffix.is_empty().then_some(()),
    }
}

/// Canonical `scheme://host[:port]` form of a web origin, or `None` when the
/// value has a path, credentials, an unsupported scheme, or is otherwise not
/// an origin (including the opaque origin `null`).
pub(crate) fn normalize_origin(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let (scheme, authority) = value.split_once("://")?;
    if !matches!(scheme, "http" | "https" | "vscode-webview" | "tauri") {
        return None;
    }
    if authority.contains(['/', '?', '#', '@', ' ']) {
        return None;
    }
    let host = normalize_host(authority)?;
    let port = authority.strip_prefix(host.as_str())?;
    Some(format!("{scheme}://{host}{port}"))
}

/// A bearer token clients must present.
///
/// Only a SHA-256 digest is retained, so the token cannot leak through
/// `Debug` output, error messages or a memory dump of this structure, and
/// verification compares fixed-length digests in constant time.
#[derive(Clone, Eq, PartialEq)]
pub struct AuthToken {
    digest: [u8; 32],
}

impl AuthToken {
    /// Accept a token of 16 to 4096 visible ASCII characters.
    pub fn new(token: impl AsRef<str>) -> Result<Self, ServerConfigError> {
        let token = token.as_ref();
        if token.len() < MIN_TOKEN_BYTES || token.len() > MAX_TOKEN_BYTES {
            return Err(ServerConfigError::InvalidToken(
                "must be between 16 and 4096 characters long",
            ));
        }
        if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(ServerConfigError::InvalidToken(
                "must contain only visible ASCII characters",
            ));
        }
        Ok(Self { digest: Sha256::digest(token.as_bytes()).into() })
    }

    /// Constant-time check of a presented credential.
    #[must_use]
    pub fn verify(&self, candidate: &[u8]) -> bool {
        let candidate: [u8; 32] = Sha256::digest(candidate).into();
        let difference =
            self.digest.iter().zip(candidate).fold(0_u8, |acc, (left, right)| acc | (left ^ right));
        std::hint::black_box(difference) == 0
    }
}

impl fmt::Debug for AuthToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AuthToken(<redacted>)")
    }
}

/// Why a [`ServerConfig`] was rejected.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ServerConfigError {
    #[error("{field} must be greater than zero")]
    Zero { field: &'static str },
    /// The offending token is deliberately not included.
    #[error("auth token {0}")]
    InvalidToken(&'static str),
    #[error("invalid allowed host {0:?}: expected a host name or IP address")]
    InvalidHost(String),
    #[error("invalid allowed origin {0:?}: expected scheme://host[:port]")]
    InvalidOrigin(String),
    #[error("invalid bind address {0:?}: expected ip:port")]
    InvalidBindAddress(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> String {
        ["unit", "test", "token", "0123456789"].join("-")
    }

    #[test]
    fn defaults_bind_loopback_without_auth_or_cors() {
        let config = ServerConfig::default();
        assert!(config.bind_addr.ip().is_loopback());
        assert!(config.auth_token.is_none());
        assert!(config.allowed_origins.is_empty());
        assert!(config.allowed_hosts.is_empty());
    }

    #[test]
    fn tokens_verify_in_full_and_never_print() {
        let secret = token();
        let auth = AuthToken::new(&secret).unwrap();
        assert!(auth.verify(secret.as_bytes()));
        assert!(!auth.verify(&secret.as_bytes()[..secret.len() - 1]));
        assert!(!auth.verify(format!("{secret}x").as_bytes()));
        assert!(!auth.verify(b""));
        assert_eq!(format!("{auth:?}"), "AuthToken(<redacted>)");
    }

    #[test]
    fn weak_or_malformed_tokens_are_rejected_without_echoing_them() {
        for bad in ["short", "has a space in the token", "line\nbreak-in-the-token"] {
            let error = AuthToken::new(bad).unwrap_err();
            assert!(matches!(error, ServerConfigError::InvalidToken(_)));
            assert!(!error.to_string().contains(bad));
        }
        assert!(AuthToken::new("x".repeat(MAX_TOKEN_BYTES + 1)).is_err());
    }

    #[test]
    fn hosts_are_normalised_without_ports() {
        assert_eq!(normalize_host("LocalHost:8080").as_deref(), Some("localhost"));
        assert_eq!(normalize_host("127.0.0.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(normalize_host("[::1]:4096").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host("[::1]").as_deref(), Some("[::1]"));
        for bad in ["", "a b", "host:notaport", "[::1", "[zz]:1", "[::1]x", "a/b", "h:1:2"] {
            assert_eq!(normalize_host(bad), None, "{bad}");
        }
    }

    #[test]
    fn origins_are_normalised_and_paths_rejected() {
        assert_eq!(
            normalize_origin("HTTP://Localhost:5173").as_deref(),
            Some("http://localhost:5173")
        );
        assert_eq!(normalize_origin("https://app.example").as_deref(), Some("https://app.example"));
        assert_eq!(normalize_origin("http://[::1]:3000").as_deref(), Some("http://[::1]:3000"));
        for bad in ["null", "*", "localhost", "ftp://x", "http://a/b", "http://u@a", "http://"] {
            assert_eq!(normalize_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn overrides_come_from_the_lookup_and_are_validated() {
        let secret = token();
        let config = ServerConfig::default()
            .with_overrides(|name| match name {
                ENV_TOKEN => Some(format!(" {secret} ")),
                ENV_BIND => Some("127.0.0.1:9000".into()),
                ENV_ALLOWED_HOSTS => Some("Dev.Internal:443, other".into()),
                ENV_ALLOWED_ORIGINS => Some("http://localhost:5173,".into()),
                _ => None,
            })
            .unwrap();
        assert!(config.auth_token.unwrap().verify(secret.as_bytes()));
        assert_eq!(config.bind_addr.port(), 9000);
        assert_eq!(config.allowed_hosts, ["dev.internal", "other"]);
        assert_eq!(config.allowed_origins, ["http://localhost:5173"]);

        let blank = ServerConfig::default().with_overrides(|_| Some("  ".into())).unwrap();
        assert!(blank.auth_token.is_none());
    }

    #[test]
    fn malformed_overrides_are_errors() {
        let bind = ServerConfig::default()
            .with_overrides(|name| (name == ENV_BIND).then(|| "localhost".into()));
        assert_eq!(bind.unwrap_err(), ServerConfigError::InvalidBindAddress("localhost".into()));
        let origin = ServerConfig::default()
            .with_overrides(|name| (name == ENV_ALLOWED_ORIGINS).then(|| "*".into()));
        assert_eq!(origin.unwrap_err(), ServerConfigError::InvalidOrigin("*".into()));
        let token = ServerConfig::default()
            .with_overrides(|name| (name == ENV_TOKEN).then(|| "tiny".into()));
        assert!(matches!(token.unwrap_err(), ServerConfigError::InvalidToken(_)));
    }

    #[test]
    fn zero_limits_are_rejected() {
        let error = ServerConfig { request_timeout: Duration::ZERO, ..ServerConfig::default() }
            .validated()
            .unwrap_err();
        assert_eq!(error.to_string(), "request_timeout must be greater than zero");
    }
}
