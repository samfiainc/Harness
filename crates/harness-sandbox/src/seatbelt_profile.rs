//! Pure generation of Seatbelt (SBPL) profiles from a [`SandboxPolicy`].

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::error::SandboxError;
use crate::network::{HostRule, NetworkPolicy};
use crate::policy::{SandboxPolicy, TmpDirPolicy};

/// Backend name used in errors.
pub(crate) const SEATBELT: &str = "seatbelt";

/// System locations that stay readable when a policy restricts reads; without them no program can
/// be started (dyld, shared caches, `/bin/sh` selection, time zones, toolchains).
pub const MACOS_SYSTEM_READ_ROOTS: &[&str] = &[
    "/Applications",
    "/Library",
    "/System",
    "/bin",
    "/dev",
    "/opt",
    "/private/etc",
    "/private/var/db",
    "/private/var/select",
    "/sbin",
    "/usr",
];

/// Rules every profile starts with: deny everything, then allow what any ordinary program needs
/// to start and talk to its own children.
const BASE_RULES: &str = r#"(version 1)
(deny default)
(allow process-exec)
(allow process-fork)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow sysctl-read)
(allow user-preference-read)
(allow ipc-posix-sem)
(allow pseudo-tty)
(allow mach-lookup
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.system.logger")
  (global-name "com.apple.system.notification_center")
  (global-name "com.apple.PowerManagement.control")
  (global-name "com.apple.trustd.agent")
  (global-name "com.apple.SecurityServer"))
(allow file-ioctl
  (literal "/dev/null")
  (literal "/dev/tty")
  (literal "/dev/ptmx")
  (regex #"^/dev/ttys[0-9]+$"))
(allow file-write-data
  (literal "/dev/null")
  (literal "/dev/zero")
  (literal "/dev/tty")
  (literal "/dev/ptmx")
  (literal "/dev/dtracehelper")
  (regex #"^/dev/ttys[0-9]+$")
  (regex #"^/dev/fd/[0-9]+$"))
"#;

/// Services needed for name resolution and TLS trust evaluation once the network is open.
const NETWORK_SERVICES: &str = r#"(allow system-socket)
(allow mach-lookup
  (global-name "com.apple.SystemConfiguration.configd")
  (global-name "com.apple.SystemConfiguration.DNSConfiguration")
  (global-name "com.apple.dnssd.service")
  (global-name "com.apple.networkd")
  (global-name "com.apple.trustd")
  (global-name "com.apple.ocspd"))
"#;

/// Quote `text` as an SBPL string literal.
///
/// SBPL strings are Scheme strings: only `\` and `"` need escaping, and UTF-8 passes through
/// unchanged. Control characters are refused rather than escaped, because a profile is a program
/// and a newline smuggled into a path must never be able to end a rule early.
pub fn sbpl_string(text: &str) -> Result<String, SandboxError> {
    if text.chars().any(char::is_control) {
        return Err(SandboxError::Unsupported {
            backend: SEATBELT,
            reason: format!("`{}` contains a control character", text.escape_debug()),
            remedy: "Rename the path so that it has no control characters".into(),
        });
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        if matches!(character, '\\' | '"') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    Ok(quoted)
}

fn sbpl_path(path: &Path) -> Result<String, SandboxError> {
    let text = path.to_str().ok_or_else(|| SandboxError::Unsupported {
        backend: SEATBELT,
        reason: format!("`{}` is not valid UTF-8", path.display()),
        remedy: "Use UTF-8 paths in the sandbox policy".into(),
    })?;
    sbpl_string(text)
}

/// Generate the Seatbelt profile enforcing `policy`.
///
/// `policy` must already be [canonicalized](SandboxPolicy::canonicalize): Seatbelt matches on
/// resolved paths, so `/tmp/x` in a rule never matches the real `/private/tmp/x`. `tmp_dirs` are
/// the (canonical) temporary directories to make writable, as chosen by the caller from the
/// policy's [`TmpDirPolicy`](crate::TmpDirPolicy).
///
/// Later rules override earlier ones, so the profile is ordered: base rules, reads, writes,
/// network, and finally the unconditional denials.
pub fn build_profile(policy: &SandboxPolicy, tmp_dirs: &[PathBuf]) -> Result<String, SandboxError> {
    policy.validate()?;
    let mut profile = String::from(BASE_RULES);
    let writable: Vec<&Path> =
        policy.effective_writable_roots().iter().chain(tmp_dirs).map(PathBuf::as_path).collect();

    match &policy.readable_roots {
        None => profile.push_str("(allow file-read*)\n"),
        Some(roots) => {
            // Metadata stays visible everywhere: resolving any path stats each ancestor.
            profile.push_str("(allow file-read-metadata)\n(allow file-read*\n  (literal \"/\")");
            for root in MACOS_SYSTEM_READ_ROOTS {
                write_filter(&mut profile, "subpath", Path::new(root))?;
            }
            for root in roots.iter().map(PathBuf::as_path).chain(writable.iter().copied()) {
                write_filter(&mut profile, "subpath", root)?;
            }
            profile.push_str(")\n");
        }
    }

    if policy.tmp == TmpDirPolicy::Shared {
        // Lets libSystem locate the per-user temporary directory (`confstr`), which Apple's
        // toolchain shims use for their caches. It is deliberately absent otherwise: once the
        // helper is reachable, sandboxed processes have `TMPDIR` rewritten to that shared
        // directory, which would defeat a private one.
        profile.push_str("(allow mach-lookup (global-name \"com.apple.bsd.dirhelper\"))\n");
    }

    let protected = policy.protected_paths();
    for root in &writable {
        if protected.iter().any(|path| root.starts_with(path)) {
            // The whole root is read-only; emit no allowance at all.
            continue;
        }
        let carved: Vec<&PathBuf> =
            protected.iter().filter(|path| path.starts_with(root)).collect();
        if carved.is_empty() {
            let _ = writeln!(profile, "(allow file-write* (subpath {}))", sbpl_path(root)?);
            continue;
        }
        let _ = write!(
            profile,
            "(allow file-write*\n  (require-all\n    (subpath {})",
            sbpl_path(root)?
        );
        for path in carved {
            let _ = write!(profile, "\n    (require-not (subpath {}))", sbpl_path(path)?);
        }
        profile.push_str("))\n");
    }

    match &policy.network {
        NetworkPolicy::Denied => {}
        NetworkPolicy::Allowed => {
            profile.push_str("(allow network*)\n");
            profile.push_str(NETWORK_SERVICES);
        }
        NetworkPolicy::AllowHosts(_) => {
            let remotes = policy
                .network
                .host_rules()?
                .iter()
                .map(remote)
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
            for remote in remotes {
                let _ = writeln!(profile, "(allow network-outbound (remote ip {remote}))");
            }
        }
    }

    for path in &policy.denied_paths {
        let quoted = sbpl_path(path)?;
        let _ = writeln!(profile, "(deny file-read* (subpath {quoted}))");
        let _ = writeln!(profile, "(deny file-write* (subpath {quoted}))");
    }
    Ok(profile)
}

fn write_filter(profile: &mut String, kind: &str, path: &Path) -> Result<(), SandboxError> {
    let _ = write!(profile, "\n  ({kind} {})", sbpl_path(path)?);
    Ok(())
}

/// Seatbelt's `remote ip` filter accepts only `*` or `localhost` as the host, so loopback is the
/// only destination that can be singled out.
fn remote(rule: &HostRule) -> Result<String, SandboxError> {
    if !rule.is_loopback() {
        return Err(SandboxError::Unsupported {
            backend: SEATBELT,
            reason: format!(
                "Seatbelt filters connections by address, not host name, and can only single out \
                 loopback; `{}` is not loopback",
                rule.host
            ),
            remedy: "Run a filtering proxy on loopback and allow only its port \
                     (`SandboxPolicyBuilder::loopback_proxy`), or use `NetworkPolicy::Allowed`"
                .into(),
        });
    }
    let port = rule.port.map_or_else(|| "*".to_owned(), |port| port.to_string());
    sbpl_string(&format!("localhost:{port}"))
}

// These cases spell paths the POSIX way (`/w`, `/tmp`), which Windows does not consider
// absolute. No backend confines anything there, so the module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::policy::SandboxMode;

    fn rules(profile: &str) -> &str {
        profile.strip_prefix(BASE_RULES).expect("profile starts with the base rules")
    }

    fn workspace(root: &str) -> SandboxPolicy {
        SandboxPolicy::workspace_write(root)
    }

    #[test]
    fn strings_escape_quotes_and_backslashes_only() {
        assert_eq!(sbpl_string("/plain").unwrap(), r#""/plain""#);
        assert_eq!(sbpl_string(r#"/a "b"\c"#).unwrap(), r#""/a \"b\"\\c""#);
        assert_eq!(sbpl_string("/ünï/日本 語/🙂").unwrap(), "\"/ünï/日本 語/🙂\"");
        assert_eq!(sbpl_string("/a)(allow default)").unwrap(), "\"/a)(allow default)\"");
        assert_eq!(sbpl_string("").unwrap(), "\"\"");
    }

    #[test]
    fn strings_refuse_control_characters() {
        for bad in ["/a\nb", "/a\tb", "/a\0b", "/a\u{7f}"] {
            assert!(matches!(sbpl_string(bad), Err(SandboxError::Unsupported { .. })), "{bad:?}");
        }
    }

    #[test]
    fn an_escaped_path_cannot_close_its_string() {
        // Every `"` inside the literal is preceded by an odd number of backslashes.
        let quoted = sbpl_string(r#"/x\" (allow default) "\\"#).unwrap();
        let inner = &quoted[1..quoted.len() - 1];
        let mut backslashes = 0;
        for character in inner.chars() {
            match character {
                '\\' => backslashes += 1,
                '"' => {
                    assert_eq!(backslashes % 2, 1, "unescaped quote in {quoted}");
                    backslashes = 0;
                }
                _ => {
                    assert_eq!(backslashes % 2, 0, "dangling escape in {quoted}");
                    backslashes = 0;
                }
            }
        }
        assert_eq!(backslashes % 2, 0);
    }

    #[test]
    fn base_rules_deny_by_default() {
        let profile = build_profile(&SandboxPolicy::read_only(), &[]).unwrap();
        assert!(profile.starts_with("(version 1)\n(deny default)\n"));
        assert_eq!(rules(&profile), "(allow file-read*)\n");
        assert!(!profile.contains("network"));
        assert!(!profile.contains("file-write* "));
    }

    #[test]
    fn workspace_write_carves_out_the_git_directory() {
        let profile = build_profile(&workspace("/work"), &[]).unwrap();
        assert_eq!(
            rules(&profile),
            "(allow file-read*)\n\
             (allow file-write*\n  (require-all\n    (subpath \"/work\")\n    \
             (require-not (subpath \"/work/.git\"))))\n"
        );
    }

    #[test]
    fn git_writes_can_be_allowed() {
        let policy = SandboxPolicy { allow_git_dir_write: true, ..workspace("/work") };
        let profile = build_profile(&policy, &[]).unwrap();
        assert_eq!(
            rules(&profile),
            "(allow file-read*)\n(allow file-write* (subpath \"/work\"))\n"
        );
    }

    #[test]
    fn carve_outs_apply_only_to_the_root_that_contains_them() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/a", "/b"])
            .read_only_path("/a/vendor")
            .read_only_path("/elsewhere")
            .allow_git_dir_write(true)
            .build_unchecked();
        let profile = build_profile(&policy, &[PathBuf::from("/private/tmp/t")]).unwrap();
        assert_eq!(
            rules(&profile),
            "(allow file-read*)\n\
             (allow file-write*\n  (require-all\n    (subpath \"/a\")\n    \
             (require-not (subpath \"/a/vendor\"))))\n\
             (allow file-write* (subpath \"/b\"))\n\
             (allow file-write* (subpath \"/private/tmp/t\"))\n"
        );
    }

    #[test]
    fn a_read_only_ancestor_removes_the_write_allowance() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/a/b", "/c"])
            .read_only_path("/a")
            .allow_git_dir_write(true)
            .build_unchecked();
        let profile = build_profile(&policy, &[]).unwrap();
        assert!(!profile.contains("(subpath \"/a/b\")"));
        assert!(profile.contains("(allow file-write* (subpath \"/c\"))"));
    }

    #[test]
    fn read_only_mode_ignores_writable_roots_but_keeps_the_tmp_dir() {
        let mut policy = workspace("/work");
        policy.mode = SandboxMode::ReadOnly;
        policy.writable_roots.clear();
        let profile = build_profile(&policy, &[PathBuf::from("/private/tmp/t")]).unwrap();
        assert_eq!(
            rules(&profile),
            "(allow file-read*)\n(allow file-write* (subpath \"/private/tmp/t\"))\n"
        );
    }

    #[test]
    fn the_directory_helper_is_reachable_only_with_a_shared_tmp() {
        let private = build_profile(&SandboxPolicy::read_only(), &[]).unwrap();
        assert!(!private.contains("com.apple.bsd.dirhelper"));
        let policy = SandboxPolicy { tmp: TmpDirPolicy::Shared, ..SandboxPolicy::read_only() };
        let shared = build_profile(&policy, &[PathBuf::from("/private/tmp")]).unwrap();
        assert!(shared.contains("(allow mach-lookup (global-name \"com.apple.bsd.dirhelper\"))\n"));
    }

    #[test]
    fn restricted_reads_list_system_roots_then_policy_roots() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/work")
            .readable_root("/data")
            .build_unchecked();
        let profile = build_profile(&policy, &[PathBuf::from("/private/tmp/t")]).unwrap();
        let body = rules(&profile);
        assert!(!body.contains("(allow file-read*)\n"));
        assert!(
            body.starts_with("(allow file-read-metadata)\n(allow file-read*\n  (literal \"/\")")
        );
        for root in MACOS_SYSTEM_READ_ROOTS {
            assert!(body.contains(&format!("\n  (subpath \"{root}\")")), "{root}");
        }
        assert!(body.contains(
            "\n  (subpath \"/data\")\n  (subpath \"/work\")\n  (subpath \"/private/tmp/t\"))\n"
        ));
    }

    #[test]
    fn network_allowed_opens_sockets_and_resolver_services() {
        let policy =
            SandboxPolicy { network: NetworkPolicy::Allowed, ..SandboxPolicy::read_only() };
        let profile = build_profile(&policy, &[]).unwrap();
        assert!(profile.contains("(allow network*)\n(allow system-socket)\n"));
        assert!(profile.contains("com.apple.SystemConfiguration.DNSConfiguration"));
    }

    #[test]
    fn loopback_hosts_become_remote_ip_rules() {
        let policy = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec![
                "127.0.0.1:8080".into(),
                "localhost:8080".into(),
                "[::1]:9".into(),
                "localhost".into(),
            ]),
            ..SandboxPolicy::read_only()
        };
        let profile = build_profile(&policy, &[]).unwrap();
        let network: Vec<&str> = profile.lines().filter(|line| line.contains("network")).collect();
        assert_eq!(
            network,
            [
                "(allow network-outbound (remote ip \"localhost:*\"))",
                "(allow network-outbound (remote ip \"localhost:8080\"))",
                "(allow network-outbound (remote ip \"localhost:9\"))",
            ]
        );
        assert!(!profile.contains("network-inbound"));
        assert!(!profile.contains("(allow network*)"));
    }

    #[test]
    fn an_empty_host_list_denies_all_network() {
        let policy = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec![]),
            ..SandboxPolicy::read_only()
        };
        assert!(!build_profile(&policy, &[]).unwrap().contains("network"));
    }

    #[test]
    fn non_loopback_hosts_fail_closed() {
        let policy = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec!["localhost:1".into(), "example.com".into()]),
            ..SandboxPolicy::read_only()
        };
        let error = build_profile(&policy, &[]).unwrap_err();
        assert!(
            matches!(&error, SandboxError::Unsupported { backend: "seatbelt", reason, .. } if reason.contains("example.com")),
            "{error}"
        );
        assert!(error.to_string().contains("loopback_proxy"));
    }

    #[test]
    fn denied_paths_come_last_so_they_override_every_allowance() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/work")
            .deny_path("/work/secrets")
            .network(NetworkPolicy::Allowed)
            .build_unchecked();
        let profile = build_profile(&policy, &[]).unwrap();
        assert!(profile.ends_with(
            "(deny file-read* (subpath \"/work/secrets\"))\n\
             (deny file-write* (subpath \"/work/secrets\"))\n"
        ));
    }

    #[test]
    fn hostile_paths_are_escaped_everywhere_they_appear() {
        let evil = "/w/a\" (allow default) (subpath \"\\";
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root(evil)
            .readable_root(evil)
            .read_only_path(format!("{evil}/ro"))
            .deny_path(evil)
            .build_unchecked();
        let profile = build_profile(&policy, &[PathBuf::from(evil)]).unwrap();
        let escaped = "/w/a\\\" (allow default) (subpath \\\"\\\\";
        assert!(profile.matches(escaped).count() >= 6, "{profile}");
        // The raw, unescaped spelling never appears.
        assert_eq!(profile.matches(evil).count(), 0);
    }

    #[test]
    fn invalid_policies_are_rejected_before_generation() {
        assert!(matches!(
            build_profile(&workspace("relative"), &[]),
            Err(SandboxError::InvalidPolicy(_))
        ));
        assert!(matches!(build_profile(&workspace("/"), &[]), Err(SandboxError::InvalidPolicy(_))));
    }

    #[test]
    fn profiles_are_balanced_s_expressions() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/a", "/b (x"])
            .readable_root("/r")
            .read_only_path("/a/ro")
            .deny_path("/a/deny")
            .network(NetworkPolicy::AllowHosts(vec!["localhost:1".into()]))
            .build_unchecked();
        let profile = build_profile(&policy, &[PathBuf::from("/t")]).unwrap();
        let (mut depth, mut in_string, mut escaped) = (0_i32, false, false);
        for character in profile.chars() {
            match (in_string, escaped, character) {
                (true, true, _) => escaped = false,
                (true, false, '\\') => escaped = true,
                (true, false, '"') => in_string = false,
                (true, false, _) => {}
                (false, _, '"') => in_string = true,
                (false, _, '(') => depth += 1,
                (false, _, ')') => {
                    depth -= 1;
                    assert!(depth >= 0);
                }
                (false, _, _) => {}
            }
        }
        assert_eq!((depth, in_string), (0, false));
    }
}
