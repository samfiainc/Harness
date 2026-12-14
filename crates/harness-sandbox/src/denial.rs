//! Best-effort recognition of failures caused by the sandbox.

use crate::network::NetworkPolicy;
use crate::policy::SandboxPolicy;

/// What kind of access the sandbox most likely refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DenialKind {
    /// A file could not be read, written, created or removed.
    FileSystem,
    /// A connection or name lookup failed.
    Network,
}

/// Evidence that a command failed because of the sandbox rather than on its own account.
///
/// This is a heuristic over the command's error output. Use it to *offer* the user a retry with
/// wider permissions, never to widen permissions automatically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxDenial {
    /// The kind of access that was refused.
    pub kind: DenialKind,
    /// The line of output that gave it away, shortened to a displayable length.
    pub evidence: String,
}

/// Messages printed when a kernel sandbox refuses a filesystem operation: `EPERM` under
/// Seatbelt, `EROFS` or `EACCES` under bubblewrap's read-only binds.
const FILE_SYSTEM_MARKERS: &[&str] =
    &["operation not permitted", "read-only file system", "permission denied"];

/// Messages printed when the network is unreachable or names cannot be resolved.
const NETWORK_MARKERS: &[&str] = &[
    "network is unreachable",
    "could not resolve host",
    "couldn't resolve host",
    "temporary failure in name resolution",
    "name or service not known",
    "nodename nor servname provided",
    "failed to lookup address",
    "no address associated with hostname",
    "getaddrinfo",
    "no route to host",
    "failed to connect",
    "couldn't connect to server",
];

/// Words that mark an `EPERM`/`EACCES` line as being about a socket rather than a file.
const NETWORK_CONTEXT: &[&str] =
    &["connect", "socket", "network", "bind", "listen", "tcp", "udp", "http", "dns"];

const EVIDENCE_LIMIT: usize = 300;

/// Decide whether a failed run was probably blocked by the sandbox.
///
/// Returns `None` when the command succeeded, when the policy does not confine anything, or when
/// nothing in `stderr` looks like a refusal. Network markers are only considered when the policy
/// restricts the network, so an ordinary DNS failure with the network open is not blamed on the
/// sandbox.
#[must_use]
pub fn detect_denial(
    policy: &SandboxPolicy,
    succeeded: bool,
    stderr: &str,
) -> Option<SandboxDenial> {
    if succeeded || !policy.is_sandboxed() {
        return None;
    }
    let network_restricted = policy.network != NetworkPolicy::Allowed;
    let mut file_system = None;
    for line in stderr.lines() {
        let lowered = line.to_lowercase();
        let permission = FILE_SYSTEM_MARKERS.iter().any(|marker| lowered.contains(marker));
        if network_restricted {
            let unreachable = NETWORK_MARKERS.iter().any(|marker| lowered.contains(marker));
            let socket = permission && NETWORK_CONTEXT.iter().any(|word| lowered.contains(word));
            if unreachable || socket {
                return Some(SandboxDenial { kind: DenialKind::Network, evidence: evidence(line) });
            }
        }
        if permission && file_system.is_none() {
            file_system =
                Some(SandboxDenial { kind: DenialKind::FileSystem, evidence: evidence(line) });
        }
    }
    file_system
}

fn evidence(line: &str) -> String {
    let line = line.trim();
    if line.len() <= EVIDENCE_LIMIT {
        return line.to_owned();
    }
    let mut end = EVIDENCE_LIMIT;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(policy: &SandboxPolicy, stderr: &str) -> Option<DenialKind> {
        detect_denial(policy, false, stderr).map(|denial| denial.kind)
    }

    #[test]
    fn recognises_file_system_refusals() {
        let policy = SandboxPolicy::read_only();
        for stderr in [
            "/bin/sh: /etc/x: Operation not permitted",
            "touch: cannot touch '/usr/x': Read-only file system",
            "error: failed to write `/a/b`\n\nCaused by:\n  Permission denied (os error 13)",
        ] {
            assert_eq!(kind(&policy, stderr), Some(DenialKind::FileSystem), "{stderr}");
        }
    }

    #[test]
    fn recognises_network_refusals() {
        let policy = SandboxPolicy::read_only();
        for stderr in [
            "curl: (6) Could not resolve host: example.com",
            "ssh: connect to host example.com port 22: Operation not permitted",
            "fatal: unable to access 'https://x/': Couldn't resolve host 'x'",
            "ping: connect: Network is unreachable",
            "error: failed to lookup address information: Temporary failure in name resolution",
            "nc: connectx to 127.0.0.1 port 1 (tcp) failed: Operation not permitted",
            "curl: (7) Failed to connect to 127.0.0.1 port 9 after 0 ms: Couldn't connect to server",
        ] {
            assert_eq!(kind(&policy, stderr), Some(DenialKind::Network), "{stderr}");
        }
    }

    #[test]
    fn a_network_refusal_outranks_an_earlier_file_refusal() {
        let stderr = "mkdir: /x: Operation not permitted\ncurl: (6) Could not resolve host: a.test";
        let denial = detect_denial(&SandboxPolicy::read_only(), false, stderr).unwrap();
        assert_eq!(denial.kind, DenialKind::Network);
        assert_eq!(denial.evidence, "curl: (6) Could not resolve host: a.test");
    }

    #[test]
    fn network_failures_are_not_blamed_on_the_sandbox_when_the_network_is_open() {
        let policy =
            SandboxPolicy { network: NetworkPolicy::Allowed, ..SandboxPolicy::read_only() };
        assert_eq!(kind(&policy, "curl: (6) Could not resolve host: example.com"), None);
        assert_eq!(
            kind(&policy, "connect to port 22: Operation not permitted"),
            Some(DenialKind::FileSystem),
            "still a permission failure, just not classified as network"
        );
    }

    #[test]
    fn success_full_access_and_ordinary_failures_are_not_denials() {
        let stderr = "x: Operation not permitted";
        assert_eq!(detect_denial(&SandboxPolicy::read_only(), true, stderr), None);
        assert_eq!(detect_denial(&SandboxPolicy::danger_full_access(), false, stderr), None);
        for ordinary in [
            "",
            "error[E0308]: mismatched types",
            "No such file or directory",
            "Connection refused",
        ] {
            assert_eq!(kind(&SandboxPolicy::read_only(), ordinary), None, "{ordinary}");
        }
    }

    #[test]
    fn evidence_is_the_first_matching_line_trimmed_and_bounded() {
        let stderr = "noise\n   a: Operation not permitted  \nb: Permission denied";
        let denial = detect_denial(&SandboxPolicy::read_only(), false, stderr).unwrap();
        assert_eq!(denial.evidence, "a: Operation not permitted");
        let long = format!("{}é: Permission denied", "é".repeat(400));
        let denial = detect_denial(&SandboxPolicy::read_only(), false, &long).unwrap();
        assert!(denial.evidence.len() <= EVIDENCE_LIMIT + '…'.len_utf8());
        assert!(denial.evidence.ends_with('…'));
    }
}
