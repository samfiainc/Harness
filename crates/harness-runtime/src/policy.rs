//! Deterministic authorization for prepared tool effects.
//!
//! Policy evaluation is side-effect free: it does not access the filesystem,
//! resolve DNS names, or inspect the process environment. Preparation must
//! therefore resolve paths and destinations before constructing an
//! [`EffectRequest`]. Malformed policies and requests are rejected instead of
//! being treated as allowed.

use std::{
    ffi::OsString,
    net::IpAddr,
    path::{Component, Path, PathBuf},
};

use thiserror::Error;

/// A side-effect descriptor authorized as a single unit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EffectRequest {
    /// Filesystem accesses, using canonical absolute paths.
    pub paths: Vec<PathEffect>,
    /// A directly invoked command, without shell interpretation.
    pub command: Option<CommandEffect>,
    /// Network destinations with resolved numeric ports.
    pub network: Vec<NetworkEffect>,
}

/// A filesystem access requested by a prepared effect.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathEffect {
    pub path: PathBuf,
    pub access: PathAccess,
}

/// The kind of filesystem access requested or authorized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathAccess {
    Read,
    Write,
}

/// A prepared direct process invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandEffect {
    /// The executable followed by its arguments. No shell parsing is applied.
    pub argv: Vec<OsString>,
}

/// A prepared network destination.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkEffect {
    /// An IP address or ASCII DNS name. IPv6 addresses are not bracketed.
    pub host: String,
    pub port: u16,
}

/// A rule's resource matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffectMatcher {
    Path(PathMatcher),
    Argv(ArgvMatcher),
    Network(NetworkMatcher),
}

/// Matches a path itself or one of its descendants for one access kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathMatcher {
    /// A canonical absolute file or directory path.
    pub path: PathBuf,
    pub access: PathAccess,
}

/// Matches an argv vector by whole-element prefix.
///
/// For example, `["git", "status"]` matches `["git", "status", "--short"]`,
/// but does not match `["git", "status-full"]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArgvMatcher {
    pub argv: Vec<OsString>,
}

/// Matches an exact host and, when specified, an exact port.
///
/// DNS names are matched case-insensitively and a single trailing root dot is
/// ignored. IP addresses are compared in their canonical representation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkMatcher {
    pub host: String,
    /// `None` matches any validated request port.
    pub port: Option<u16>,
}

/// An authorization result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    Allow,
    Ask,
    Deny,
}

/// A single decision attached to a resource matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyRule {
    pub decision: PolicyDecision,
    pub matcher: EffectMatcher,
}

/// A validated, deterministic permission policy.
///
/// Every matching rule participates in the result. `Deny` takes precedence
/// over `Ask`, which takes precedence over `Allow`, regardless of rule order.
/// The default applies only when no rule matches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Policy {
    default: PolicyDecision,
    rules: Vec<PolicyRule>,
}

impl Policy {
    /// Construct a policy which asks when no rule matches.
    pub fn new(rules: Vec<PolicyRule>) -> Result<Self, PolicyError> {
        Self::with_default(PolicyDecision::Ask, rules)
    }

    /// Construct a policy with an explicit decision for unmatched requests.
    pub fn with_default(
        default: PolicyDecision,
        rules: Vec<PolicyRule>,
    ) -> Result<Self, PolicyError> {
        for (index, rule) in rules.iter().enumerate() {
            rule.matcher
                .validate()
                .map_err(|message| PolicyError::InvalidRule { index, message })?;
        }
        Ok(Self { default, rules })
    }

    #[must_use]
    pub fn default_decision(&self) -> PolicyDecision {
        self.default
    }

    #[must_use]
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }

    /// Evaluate an exact prepared-effect descriptor.
    ///
    /// The complete request is validated before matching so a malformed,
    /// unrelated effect cannot be hidden by an allowing or denying rule.
    /// Callers must not convert an error into `Allow`.
    pub fn evaluate(&self, request: &EffectRequest) -> Result<PolicyDecision, PolicyError> {
        request.validate()?;

        let mut matched = None;
        for (index, rule) in self.rules.iter().enumerate() {
            if rule_matches(index, rule, request)? {
                matched = Some(match matched {
                    Some(previous) => strongest(previous, rule.decision),
                    None => rule.decision,
                });
            }
        }
        Ok(matched.unwrap_or(self.default))
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self { default: PolicyDecision::Ask, rules: Vec::new() }
    }
}

impl EffectRequest {
    /// Validate all paths, argv, and network destinations without evaluating
    /// them against a policy.
    pub fn validate(&self) -> Result<(), PolicyError> {
        for (index, effect) in self.paths.iter().enumerate() {
            validate_path(&effect.path).map_err(|message| {
                PolicyError::InvalidRequest(format!("path effect {index}: {message}"))
            })?;
        }
        if let Some(command) = &self.command {
            validate_argv(&command.argv).map_err(|message| {
                PolicyError::InvalidRequest(format!("command effect: {message}"))
            })?;
        }
        for (index, effect) in self.network.iter().enumerate() {
            validate_network(&effect.host, effect.port).map_err(|message| {
                PolicyError::InvalidRequest(format!("network effect {index}: {message}"))
            })?;
        }
        Ok(())
    }
}

impl EffectMatcher {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Path(matcher) => validate_path(&matcher.path),
            Self::Argv(matcher) => validate_argv(&matcher.argv),
            Self::Network(matcher) => match matcher.port {
                Some(port) => validate_network(&matcher.host, port),
                None => normalize_host(&matcher.host).map(|_| ()),
            },
        }
    }
}

/// Policy construction or evaluation failed closed.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum PolicyError {
    #[error("invalid policy rule {index}: {message}")]
    InvalidRule { index: usize, message: String },
    #[error("invalid effect request: {0}")]
    InvalidRequest(String),
}

fn rule_matches(
    index: usize,
    rule: &PolicyRule,
    request: &EffectRequest,
) -> Result<bool, PolicyError> {
    match &rule.matcher {
        EffectMatcher::Path(matcher) => Ok(request.paths.iter().any(|effect| {
            effect.access == matcher.access && effect.path.starts_with(&matcher.path)
        })),
        EffectMatcher::Argv(matcher) => Ok(request
            .command
            .as_ref()
            .is_some_and(|command| command.argv.starts_with(&matcher.argv))),
        EffectMatcher::Network(matcher) => {
            let expected = normalize_host(&matcher.host)
                .map_err(|message| PolicyError::InvalidRule { index, message })?;
            for (effect_index, effect) in request.network.iter().enumerate() {
                let actual = normalize_host(&effect.host).map_err(|message| {
                    PolicyError::InvalidRequest(format!("network effect {effect_index}: {message}"))
                })?;
                if actual == expected && matcher.port.is_none_or(|port| port == effect.port) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

fn strongest(left: PolicyDecision, right: PolicyDecision) -> PolicyDecision {
    use PolicyDecision::{Allow, Ask, Deny};

    match (left, right) {
        (Deny, _) | (_, Deny) => Deny,
        (Ask, _) | (_, Ask) => Ask,
        (Allow, Allow) => Allow,
    }
}

fn validate_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("path is empty".into());
    }
    if !path.is_absolute() {
        return Err(format!("path is not absolute: {}", path.display()));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(format!("path is not normalized: {}", path.display()));
    }
    Ok(())
}

fn validate_argv(argv: &[OsString]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("argv is empty".into());
    }
    if argv[0].is_empty() {
        return Err("argv executable is empty".into());
    }
    Ok(())
}

fn validate_network(host: &str, port: u16) -> Result<(), String> {
    normalize_host(host)?;
    if port == 0 {
        return Err("port must be greater than zero".into());
    }
    Ok(())
}

fn normalize_host(host: &str) -> Result<String, String> {
    if host.is_empty() {
        return Err("host is empty".into());
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(address.to_string());
    }
    if !host.is_ascii() {
        return Err("DNS names must use ASCII (for example, punycode)".into());
    }
    if host.len() > 253 {
        return Err("DNS name exceeds 253 bytes".into());
    }
    if host.split('.').all(is_legacy_ipv4_label) {
        return Err("ambiguous numeric host; use a canonical IP address".into());
    }
    for label in host.split('.') {
        if label.is_empty() {
            return Err("DNS name contains an empty label".into());
        }
        if label.len() > 63 {
            return Err("DNS label exceeds 63 bytes".into());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!("DNS label has an edge hyphen: {label}"));
        }
        if !label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            return Err(format!("DNS label contains an invalid character: {label}"));
        }
    }
    Ok(host.to_ascii_lowercase())
}

fn is_legacy_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

// Path rules must be absolute, and these cases spell absolute paths the POSIX way.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn argv(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn path_rule(decision: PolicyDecision, path: &str, access: PathAccess) -> PolicyRule {
        PolicyRule {
            decision,
            matcher: EffectMatcher::Path(PathMatcher { path: path.into(), access }),
        }
    }

    fn path_request(path: &str, access: PathAccess) -> EffectRequest {
        EffectRequest {
            paths: vec![PathEffect { path: path.into(), access }],
            ..EffectRequest::default()
        }
    }

    fn command_request(values: &[&str]) -> EffectRequest {
        EffectRequest {
            command: Some(CommandEffect { argv: argv(values) }),
            ..EffectRequest::default()
        }
    }

    fn network_request(host: &str, port: u16) -> EffectRequest {
        EffectRequest {
            network: vec![NetworkEffect { host: host.into(), port }],
            ..EffectRequest::default()
        }
    }

    fn network_rule(decision: PolicyDecision, host: &str, port: Option<u16>) -> PolicyRule {
        PolicyRule {
            decision,
            matcher: EffectMatcher::Network(NetworkMatcher { host: host.into(), port }),
        }
    }

    #[test]
    fn empty_policy_asks_by_default() {
        let policy = Policy::default();
        assert_eq!(policy.evaluate(&EffectRequest::default()), Ok(PolicyDecision::Ask));
        assert_eq!(policy.default_decision(), PolicyDecision::Ask);
        assert!(policy.rules().is_empty());
    }

    #[test]
    fn default_applies_only_when_no_rule_matches() {
        let allow = path_rule(PolicyDecision::Allow, "/workspace/src", PathAccess::Read);
        let policy = Policy::with_default(PolicyDecision::Deny, vec![allow.clone()]).unwrap();
        assert_eq!(
            policy.evaluate(&path_request("/workspace/src/lib.rs", PathAccess::Read)),
            Ok(PolicyDecision::Allow)
        );
        assert_eq!(
            policy.evaluate(&path_request("/other/file", PathAccess::Read)),
            Ok(PolicyDecision::Deny)
        );

        let policy = Policy::with_default(PolicyDecision::Allow, vec![allow]).unwrap();
        assert_eq!(
            policy.evaluate(&path_request("/other/file", PathAccess::Read)),
            Ok(PolicyDecision::Allow)
        );
    }

    #[test]
    fn deny_precedence_is_independent_of_rule_order() {
        use PolicyDecision::{Allow, Ask, Deny};

        let orders = [
            [Allow, Ask, Deny],
            [Allow, Deny, Ask],
            [Ask, Allow, Deny],
            [Ask, Deny, Allow],
            [Deny, Allow, Ask],
            [Deny, Ask, Allow],
        ];
        for decisions in orders {
            let rules = decisions
                .into_iter()
                .map(|decision| path_rule(decision, "/workspace", PathAccess::Read))
                .collect();
            let policy = Policy::new(rules).unwrap();
            assert_eq!(
                policy.evaluate(&path_request("/workspace/file", PathAccess::Read)),
                Ok(Deny)
            );
        }
    }

    #[test]
    fn ask_outranks_allow() {
        let policy = Policy::new(vec![
            path_rule(PolicyDecision::Allow, "/workspace", PathAccess::Read),
            path_rule(PolicyDecision::Ask, "/workspace/src", PathAccess::Read),
        ])
        .unwrap();
        assert_eq!(
            policy.evaluate(&path_request("/workspace/src/lib.rs", PathAccess::Read)),
            Ok(PolicyDecision::Ask)
        );
    }

    #[test]
    fn evaluates_all_resources_in_a_request() {
        let policy = Policy::new(vec![
            path_rule(PolicyDecision::Allow, "/workspace", PathAccess::Read),
            network_rule(PolicyDecision::Deny, "example.com", Some(443)),
        ])
        .unwrap();
        let mut request = path_request("/workspace/file", PathAccess::Read);
        request.network.push(NetworkEffect { host: "EXAMPLE.COM.".into(), port: 443 });
        assert_eq!(policy.evaluate(&request), Ok(PolicyDecision::Deny));
    }

    #[test]
    fn path_matching_is_component_aware() {
        let policy =
            Policy::new(vec![path_rule(PolicyDecision::Allow, "/workspace/src", PathAccess::Read)])
                .unwrap();
        for path in ["/workspace/src", "/workspace/src/nested/lib.rs"] {
            assert_eq!(
                policy.evaluate(&path_request(path, PathAccess::Read)),
                Ok(PolicyDecision::Allow)
            );
        }
        for path in ["/workspace", "/workspace/src-other/file", "/workspace/srcs"] {
            assert_eq!(
                policy.evaluate(&path_request(path, PathAccess::Read)),
                Ok(PolicyDecision::Ask)
            );
        }
    }

    #[test]
    fn path_access_must_match_exactly() {
        let policy =
            Policy::new(vec![path_rule(PolicyDecision::Allow, "/workspace", PathAccess::Read)])
                .unwrap();
        assert_eq!(
            policy.evaluate(&path_request("/workspace/file", PathAccess::Write)),
            Ok(PolicyDecision::Ask)
        );
    }

    #[test]
    fn any_path_effect_can_match() {
        let policy = Policy::new(vec![path_rule(
            PolicyDecision::Deny,
            "/workspace/secrets",
            PathAccess::Write,
        )])
        .unwrap();
        let mut request = path_request("/workspace/src/lib.rs", PathAccess::Read);
        request
            .paths
            .push(PathEffect { path: "/workspace/secrets/key".into(), access: PathAccess::Write });
        assert_eq!(policy.evaluate(&request), Ok(PolicyDecision::Deny));
    }

    #[test]
    fn argv_matching_uses_whole_element_prefixes() {
        let policy = Policy::new(vec![PolicyRule {
            decision: PolicyDecision::Allow,
            matcher: EffectMatcher::Argv(ArgvMatcher { argv: argv(&["git", "status"]) }),
        }])
        .unwrap();
        for command in [
            &["git", "status"][..],
            &["git", "status", "--short"][..],
            &["git", "status", "--short", "extra"][..],
        ] {
            assert_eq!(policy.evaluate(&command_request(command)), Ok(PolicyDecision::Allow));
        }
        for command in [
            &["git"][..],
            &["git", "status-full"][..],
            &["git", "statuses"][..],
            &["git-status"][..],
        ] {
            assert_eq!(policy.evaluate(&command_request(command)), Ok(PolicyDecision::Ask));
        }
    }

    #[test]
    fn argv_does_not_match_when_request_has_no_command() {
        let policy = Policy::new(vec![PolicyRule {
            decision: PolicyDecision::Allow,
            matcher: EffectMatcher::Argv(ArgvMatcher { argv: argv(&["git"]) }),
        }])
        .unwrap();
        assert_eq!(policy.evaluate(&EffectRequest::default()), Ok(PolicyDecision::Ask));
    }

    #[test]
    fn network_matching_normalizes_dns_names_and_ip_addresses() {
        let dns = Policy::new(vec![network_rule(PolicyDecision::Allow, "Example.COM.", Some(443))])
            .unwrap();
        assert_eq!(dns.evaluate(&network_request("example.com", 443)), Ok(PolicyDecision::Allow));
        assert_eq!(dns.evaluate(&network_request("www.example.com", 443)), Ok(PolicyDecision::Ask));
        assert_eq!(dns.evaluate(&network_request("example.com", 80)), Ok(PolicyDecision::Ask));

        let ip =
            Policy::new(vec![network_rule(PolicyDecision::Allow, "2001:0db8:0:0:0:0:0:1", None)])
                .unwrap();
        assert_eq!(ip.evaluate(&network_request("2001:db8::1", 8443)), Ok(PolicyDecision::Allow));
    }

    #[test]
    fn network_rule_can_match_any_valid_port() {
        let policy =
            Policy::new(vec![network_rule(PolicyDecision::Deny, "127.0.0.1", None)]).unwrap();
        assert_eq!(policy.evaluate(&network_request("127.0.0.1", 1)), Ok(PolicyDecision::Deny));
        assert_eq!(policy.evaluate(&network_request("127.0.0.2", 1)), Ok(PolicyDecision::Ask));
    }

    #[test]
    fn rejects_noncanonical_paths_in_rules() {
        for path in ["relative/file", "/workspace/../secret", ""] {
            let error = Policy::new(vec![path_rule(PolicyDecision::Allow, path, PathAccess::Read)])
                .unwrap_err();
            assert!(matches!(error, PolicyError::InvalidRule { index: 0, .. }));
        }
    }

    #[test]
    fn rejects_noncanonical_paths_in_requests_even_with_default_allow() {
        let policy = Policy::with_default(PolicyDecision::Allow, Vec::new()).unwrap();
        for path in ["relative/file", "/workspace/../secret", ""] {
            assert!(matches!(
                policy.evaluate(&path_request(path, PathAccess::Read)),
                Err(PolicyError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn rejects_empty_argv_or_executable() {
        for values in [&[][..], &[""][..]] {
            let rule = PolicyRule {
                decision: PolicyDecision::Allow,
                matcher: EffectMatcher::Argv(ArgvMatcher { argv: argv(values) }),
            };
            assert!(matches!(
                Policy::new(vec![rule]),
                Err(PolicyError::InvalidRule { index: 0, .. })
            ));
            assert!(matches!(
                Policy::default().evaluate(&command_request(values)),
                Err(PolicyError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn rejects_invalid_network_rules() {
        let invalid_hosts = [
            "",
            ".",
            "example..com",
            "example.com..",
            "-example.com",
            "example-.com",
            "exa mple.com",
            "example.com:443",
            "example.com/path",
            "[::1]",
            "127.1",
            "2130706433",
            "0x7f000001",
            "127.0x1",
            "*.example.com",
            "éxample.com",
            &"a".repeat(64),
        ];
        for host in invalid_hosts {
            assert!(
                matches!(
                    Policy::new(vec![network_rule(PolicyDecision::Allow, host, None)]),
                    Err(PolicyError::InvalidRule { index: 0, .. })
                ),
                "host should be rejected: {host:?}"
            );
        }
        assert!(matches!(
            Policy::new(vec![network_rule(PolicyDecision::Allow, "example.com", Some(0))]),
            Err(PolicyError::InvalidRule { index: 0, .. })
        ));
    }

    #[test]
    fn rejects_invalid_network_requests_with_default_allow() {
        let policy = Policy::with_default(PolicyDecision::Allow, Vec::new()).unwrap();
        for host in ["", "example..com", "example.com:443", "[::1]", "127.1"] {
            assert!(matches!(
                policy.evaluate(&network_request(host, 443)),
                Err(PolicyError::InvalidRequest(_))
            ));
        }
        assert!(matches!(
            policy.evaluate(&network_request("example.com", 0)),
            Err(PolicyError::InvalidRequest(_))
        ));
    }

    #[test]
    fn invalid_rule_error_identifies_the_rule() {
        let error = Policy::new(vec![
            path_rule(PolicyDecision::Allow, "/workspace", PathAccess::Read),
            network_rule(PolicyDecision::Deny, "bad host", None),
        ])
        .unwrap_err();
        assert!(matches!(error, PolicyError::InvalidRule { index: 1, .. }));
    }

    #[test]
    fn validates_every_effect_before_returning_a_decision() {
        let policy =
            Policy::new(vec![path_rule(PolicyDecision::Deny, "/workspace", PathAccess::Read)])
                .unwrap();
        let mut request = path_request("/workspace/file", PathAccess::Read);
        request.network.push(NetworkEffect { host: "not a host".into(), port: 443 });
        assert!(matches!(policy.evaluate(&request), Err(PolicyError::InvalidRequest(_))));

        let mut request = path_request("/workspace/file", PathAccess::Read);
        request.command = Some(CommandEffect { argv: Vec::new() });
        assert!(matches!(policy.evaluate(&request), Err(PolicyError::InvalidRequest(_))));
    }

    #[test]
    fn validation_accepts_empty_arguments_and_normalized_paths() {
        let request = EffectRequest {
            paths: vec![PathEffect { path: "/".into(), access: PathAccess::Read }],
            command: Some(CommandEffect { argv: argv(&["tool", ""]) }),
            network: vec![NetworkEffect { host: "example.com".into(), port: 65535 }],
        };
        assert_eq!(request.validate(), Ok(()));
    }
}
