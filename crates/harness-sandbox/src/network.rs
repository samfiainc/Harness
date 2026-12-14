//! Network access rules.

use serde::{Deserialize, Serialize};

use crate::error::PolicyError;

/// What network access a sandboxed command has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkPolicy {
    /// No network access at all, including loopback.
    #[default]
    Denied,
    /// Unrestricted network access.
    Allowed,
    /// Outbound access to the listed hosts only.
    ///
    /// Each entry is `host` or `host:port` (see [`HostRule`]). Enforcement is **best effort** and
    /// backend dependent: OS sandboxes filter on addresses, not names, so only loopback entries
    /// can be enforced by the kernel. Backends refuse (fail closed) entries they cannot enforce
    /// rather than silently widening or narrowing access. To filter by host name, run a filtering
    /// proxy on loopback and allow only the proxy's port.
    AllowHosts(Vec<String>),
}

impl NetworkPolicy {
    /// Parse and validate every host rule.
    pub fn host_rules(&self) -> Result<Vec<HostRule>, PolicyError> {
        match self {
            Self::Denied | Self::Allowed => Ok(Vec::new()),
            Self::AllowHosts(hosts) => hosts.iter().map(|host| HostRule::parse(host)).collect(),
        }
    }
}

/// One parsed entry of [`NetworkPolicy::AllowHosts`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostRule {
    /// Lower-cased host name or IP literal, without brackets.
    pub host: String,
    /// Port, or `None` for any port.
    pub port: Option<u16>,
}

impl HostRule {
    /// Parse `host`, `host:port`, `host:*`, `[v6]`, `[v6]:port` or a bare IPv6 literal.
    pub fn parse(rule: &str) -> Result<Self, PolicyError> {
        let invalid = |reason| PolicyError::InvalidHost { rule: rule.to_owned(), reason };
        let trimmed = rule.trim();
        let (host, port) = if let Some(rest) = trimmed.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or_else(|| invalid("missing `]`"))?;
            match after {
                "" => (host, None),
                _ => (
                    host,
                    Some(after.strip_prefix(':').ok_or_else(|| invalid("expected `:port`"))?),
                ),
            }
        } else if trimmed.matches(':').count() == 1 {
            let (host, port) = trimmed.split_once(':').unwrap_or((trimmed, ""));
            (host, Some(port))
        } else {
            // No colon, or several: a bare name or an unbracketed IPv6 literal.
            (trimmed, None)
        };
        if host.is_empty() {
            return Err(invalid("host is empty"));
        }
        if !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '*'))
        {
            return Err(invalid("host contains characters outside `A-Z a-z 0-9 . - _ : *`"));
        }
        let port = match port {
            None | Some("*") => None,
            Some(port) => match port.parse::<u16>() {
                Ok(port) if port != 0 => Some(port),
                _ => return Err(invalid("port must be `*` or a number from 1 to 65535")),
            },
        };
        Ok(Self { host: host.to_ascii_lowercase(), port })
    }

    /// Whether the rule names the local machine's loopback interface.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        if self.host == "localhost" {
            return true;
        }
        self.host.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(host: &str, port: Option<u16>) -> HostRule {
        HostRule { host: host.to_owned(), port }
    }

    #[test]
    fn parses_names_ports_and_ipv6() {
        assert_eq!(HostRule::parse("Example.COM"), Ok(rule("example.com", None)));
        assert_eq!(HostRule::parse(" localhost:8080 "), Ok(rule("localhost", Some(8080))));
        assert_eq!(HostRule::parse("localhost:*"), Ok(rule("localhost", None)));
        assert_eq!(HostRule::parse("*.example.com:443"), Ok(rule("*.example.com", Some(443))));
        assert_eq!(HostRule::parse("::1"), Ok(rule("::1", None)));
        assert_eq!(HostRule::parse("[::1]"), Ok(rule("::1", None)));
        assert_eq!(HostRule::parse("[::1]:53"), Ok(rule("::1", Some(53))));
    }

    #[test]
    fn rejects_malformed_rules() {
        for bad in [
            "",
            ":80",
            "host:0",
            "host:99999",
            "host:http",
            "[::1",
            "[::1]80",
            "ho st",
            "a/b",
            "evil\"))(allow default)",
        ] {
            assert!(
                matches!(HostRule::parse(bad), Err(PolicyError::InvalidHost { .. })),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn recognises_loopback() {
        for host in ["localhost", "LOCALHOST:1", "127.0.0.1", "127.9.9.9:80", "::1", "[::1]:1"] {
            assert!(HostRule::parse(host).unwrap().is_loopback(), "{host}");
        }
        for host in ["example.com", "10.0.0.1", "0.0.0.0", "localhost.example.com", "::2"] {
            assert!(!HostRule::parse(host).unwrap().is_loopback(), "{host}");
        }
    }

    #[test]
    fn host_rules_are_empty_unless_filtering() {
        assert_eq!(NetworkPolicy::Denied.host_rules(), Ok(vec![]));
        assert_eq!(NetworkPolicy::Allowed.host_rules(), Ok(vec![]));
        let filtered = NetworkPolicy::AllowHosts(vec!["a.test".into(), "b.test:1".into()]);
        assert_eq!(filtered.host_rules().unwrap().len(), 2);
        assert!(NetworkPolicy::AllowHosts(vec!["bad host".into()]).host_rules().is_err());
    }
}
