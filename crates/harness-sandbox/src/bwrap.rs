//! Linux backend: run commands under bubblewrap (`bwrap`).
//!
//! Argument generation is a pure function of the policy and a [`PathProbe`], so it is tested on
//! every platform; only [`Bubblewrap::available`] and the integration tests need Linux.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::backend::{Availability, NoSandbox, SandboxBackend};
use crate::command::{Cleanup, SandboxCommand, WrappedCommand};
use crate::error::SandboxError;
use crate::network::NetworkPolicy;
use crate::policy::{SandboxPolicy, TmpDirPolicy};

/// Backend name.
pub(crate) const BUBBLEWRAP: &str = "bubblewrap";

/// Locations checked for the `bwrap` binary, before falling back to `PATH`.
pub const BWRAP_LOCATIONS: &[&str] = &["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"];

/// System locations bound read-only when a policy restricts reads; without them no program can
/// be started. Missing ones are skipped (`--ro-bind-try`).
pub const LINUX_SYSTEM_READ_ROOTS: &[&str] =
    &["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/opt", "/nix/store"];

/// What exists at a path. Mount arguments depend on it: bubblewrap refuses to bind a missing
/// source, and hides a directory differently from a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    /// Nothing exists there.
    Missing,
    /// A directory.
    Directory,
    /// Anything else (regular file, socket, device).
    File,
}

/// Answers "what is at this path?" so that argument generation stays free of I/O.
pub trait PathProbe {
    /// Classify `path`, following symlinks.
    fn kind(&self, path: &Path) -> PathKind;
}

/// A [`PathProbe`] backed by the real filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsProbe;

impl PathProbe for FsProbe {
    fn kind(&self, path: &Path) -> PathKind {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => PathKind::Directory,
            Ok(_) => PathKind::File,
            Err(_) => PathKind::Missing,
        }
    }
}

/// Generate the bubblewrap arguments (everything before the `--` separator) enforcing `policy`
/// for a command started in `cwd`.
///
/// `policy` and `cwd` must already be canonical. `host_tmpdir` is the host's `TMPDIR`, used only
/// by [`TmpDirPolicy::Shared`].
///
/// Later mounts shadow earlier ones, so the order is: base filesystem, `/dev` and `/proc`,
/// temporary directories, readable roots, writable roots, read-only carve-outs, denied paths.
pub fn build_args(
    policy: &SandboxPolicy,
    cwd: &Path,
    host_tmpdir: Option<&Path>,
    probe: &dyn PathProbe,
) -> Result<Vec<OsString>, SandboxError> {
    policy.validate()?;
    let mut args = Args::default();
    // Die with the harness, detach from the controlling terminal (blocks TIOCSTI keystroke
    // injection), and give the command its own PID and IPC namespaces so that it can neither
    // see nor signal host processes and every descendant dies with it.
    args.flags(&["--die-with-parent", "--new-session", "--unshare-pid", "--unshare-ipc"]);

    let writable = policy.effective_writable_roots();
    match &policy.readable_roots {
        None => args.mount("--ro-bind", Path::new("/")),
        Some(roots) => {
            for root in LINUX_SYSTEM_READ_ROOTS {
                args.mount("--ro-bind-try", Path::new(root));
            }
            for root in roots {
                args.mount("--ro-bind", root);
            }
        }
    }
    args.flags(&["--dev", "/dev", "--proc", "/proc"]);

    let mut writable_locations: Vec<PathBuf> = writable.to_vec();
    match policy.tmp {
        TmpDirPolicy::Private => {
            args.flags(&["--tmpfs", "/tmp", "--setenv", "TMPDIR", "/tmp"]);
            writable_locations.push(PathBuf::from("/tmp"));
        }
        TmpDirPolicy::Shared => {
            let candidates = [Some(Path::new("/tmp")), Some(Path::new("/var/tmp")), host_tmpdir];
            let mut shared: Vec<&Path> = candidates
                .into_iter()
                .flatten()
                .filter(|path| path.is_absolute() && path.parent().is_some())
                .filter(|path| probe.kind(path) == PathKind::Directory)
                .collect();
            shared.sort();
            shared.dedup();
            for path in shared {
                args.mount("--bind", path);
                writable_locations.push(path.to_path_buf());
            }
        }
        TmpDirPolicy::None => {}
    }
    for root in writable {
        args.mount("--bind", root);
    }

    // Carve-outs only matter (and are only safe to mount) inside something writable: binding a
    // protected path that lies outside every visible root would expose it under restricted reads.
    for path in policy.protected_paths() {
        let inside_writable = writable_locations.iter().any(|root| path.starts_with(root));
        let covers_writable = writable_locations.iter().any(|root| root.starts_with(&path));
        if (inside_writable || covers_writable) && probe.kind(&path) != PathKind::Missing {
            args.mount("--ro-bind", &path);
        }
    }
    for path in &policy.denied_paths {
        match probe.kind(path) {
            PathKind::Directory => {
                // An empty, read-only tmpfs hides the directory's contents.
                args.flag("--tmpfs");
                args.path(path);
                args.flag("--remount-ro");
                args.path(path);
            }
            PathKind::File => {
                args.flags(&["--ro-bind", "/dev/null"]);
                args.path(path);
            }
            PathKind::Missing => {}
        }
    }

    match &policy.network {
        NetworkPolicy::Allowed => {}
        NetworkPolicy::Denied => args.flag("--unshare-net"),
        NetworkPolicy::AllowHosts(hosts) if hosts.is_empty() => args.flag("--unshare-net"),
        NetworkPolicy::AllowHosts(_) => {
            policy.network.host_rules()?;
            return Err(SandboxError::Unsupported {
                backend: BUBBLEWRAP,
                reason: "bubblewrap can only share or unshare the whole network namespace; an \
                         unshared namespace has no route to the host's loopback either, so no \
                         host list can be enforced"
                    .into(),
                remedy: "Use `NetworkPolicy::Denied`, or `NetworkPolicy::Allowed` together with \
                         a filtering proxy the command is configured to use"
                    .into(),
            });
        }
    }

    if policy.readable_roots.is_some() {
        let visible = policy
            .readable_roots
            .iter()
            .flatten()
            .chain(&writable_locations)
            .any(|root| cwd.starts_with(root))
            || LINUX_SYSTEM_READ_ROOTS.iter().any(|root| cwd.starts_with(root));
        if !visible {
            return Err(SandboxError::InvalidCommand(format!(
                "working directory `{}` is not inside any readable or writable root of the policy",
                cwd.display()
            )));
        }
    }
    args.flag("--chdir");
    args.path(cwd);
    Ok(args.0)
}

#[derive(Default)]
struct Args(Vec<OsString>);

impl Args {
    fn flag(&mut self, flag: &str) {
        self.0.push(flag.into());
    }

    fn flags(&mut self, flags: &[&str]) {
        self.0.extend(flags.iter().map(OsString::from));
    }

    fn path(&mut self, path: &Path) {
        self.0.push(path.as_os_str().to_owned());
    }

    /// `<kind> <path> <path>`: mount a host path at the same location inside the sandbox.
    fn mount(&mut self, kind: &str, path: &Path) {
        self.flag(kind);
        self.path(path);
        self.path(path);
    }
}

/// Confines commands with bubblewrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bubblewrap {
    launcher: Option<PathBuf>,
}

impl Default for Bubblewrap {
    fn default() -> Self {
        Self { launcher: find_bwrap(std::env::var_os("PATH").as_deref()) }
    }
}

impl Bubblewrap {
    /// Locate `bwrap` in [`BWRAP_LOCATIONS`], then on `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a specific `bwrap` binary.
    #[must_use]
    pub fn with_launcher(launcher: impl Into<PathBuf>) -> Self {
        Self { launcher: Some(launcher.into()) }
    }

    /// The binary that will be used, if one was found.
    #[must_use]
    pub fn launcher(&self) -> Option<&Path> {
        self.launcher.as_deref()
    }

    fn require_launcher(&self) -> Result<&Path, SandboxError> {
        self.launcher.as_deref().ok_or_else(|| SandboxError::Unavailable {
            reason: "the `bwrap` binary was not found".into(),
            remedy: INSTALL_REMEDY.into(),
        })
    }
}

const INSTALL_REMEDY: &str = "Install bubblewrap (`apt install bubblewrap`, `dnf install \
                              bubblewrap`, `pacman -S bubblewrap`)";

fn find_bwrap(path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    BWRAP_LOCATIONS
        .iter()
        .map(PathBuf::from)
        .chain(path.into_iter().flat_map(std::env::split_paths).map(|dir| dir.join("bwrap")))
        .find(|candidate| candidate.is_absolute() && candidate.is_file())
}

impl SandboxBackend for Bubblewrap {
    fn name(&self) -> &'static str {
        BUBBLEWRAP
    }

    fn available(&self) -> Availability {
        let Some(launcher) = &self.launcher else {
            return Availability::unavailable("the `bwrap` binary was not found", INSTALL_REMEDY);
        };
        if !launcher.is_file() {
            return Availability::unavailable(
                format!("`{}` does not exist", launcher.display()),
                INSTALL_REMEDY,
            );
        }
        // Having the binary is not enough: unprivileged user namespaces are often disabled
        // (containers, hardened kernels, AppArmor restrictions), so create the namespaces a
        // real run would need.
        let probe = Command::new(launcher)
            .args(["--ro-bind", "/", "/", "--unshare-pid", "--unshare-ipc", "--unshare-net"])
            .args(["--dev", "/dev", "--proc", "/proc", "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        match probe {
            Ok(output) if output.status.success() => Availability::Available,
            Ok(output) => Availability::unavailable(
                format!(
                    "`{}` could not create a sandbox ({}): {}",
                    launcher.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                "Enable unprivileged user namespaces (`sysctl kernel.unprivileged_userns_clone=1`, \
                 and on Ubuntu 24.04+ `sysctl kernel.apparmor_restrict_unprivileged_userns=0` or \
                 an AppArmor profile for bwrap); inside a container, grant it permission to \
                 create user namespaces",
            ),
            Err(error) => Availability::unavailable(
                format!("`{}` could not be started: {error}", launcher.display()),
                "Check that the file is executable",
            ),
        }
    }

    fn wrap(
        &self,
        command: &SandboxCommand,
        policy: &SandboxPolicy,
    ) -> Result<WrappedCommand, SandboxError> {
        if !policy.is_sandboxed() {
            return NoSandbox.wrap(command, policy);
        }
        let launcher = self.require_launcher()?;
        let policy = policy.canonicalize()?;
        let cwd = command.resolved_cwd()?;
        let env = command.process_environment(&policy);
        let host_tmpdir = env.get("TMPDIR").map(PathBuf::from);
        let mut args = build_args(&policy, &cwd, host_tmpdir.as_deref(), &FsProbe)?;
        args.push("--".into());
        args.push(command.program.clone());
        args.extend(command.args.iter().cloned());
        Ok(WrappedCommand {
            program: launcher.as_os_str().to_owned(),
            args,
            env,
            // bwrap itself starts in the host's view of the directory, then `--chdir`s inside.
            cwd,
            cleanup: Cleanup::none(),
            backend: BUBBLEWRAP,
        })
    }
}

// These cases spell paths the POSIX way (`/w`, `/tmp`), which Windows does not consider
// absolute. No backend confines anything there, so the module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::policy::SandboxMode;

    /// Everything is a directory unless listed.
    #[derive(Default)]
    struct FakeFs(BTreeMap<PathBuf, PathKind>);

    impl FakeFs {
        fn with(mut self, path: &str, kind: PathKind) -> Self {
            self.0.insert(path.into(), kind);
            self
        }
    }

    impl PathProbe for FakeFs {
        fn kind(&self, path: &Path) -> PathKind {
            self.0.get(path).copied().unwrap_or(PathKind::Directory)
        }
    }

    const PREFIX: &str = "--die-with-parent --new-session --unshare-pid --unshare-ipc";
    const DEVICES: &str = "--dev /dev --proc /proc";
    const PRIVATE_TMP: &str = "--tmpfs /tmp --setenv TMPDIR /tmp";

    fn render(policy: &SandboxPolicy, cwd: &str, probe: &dyn PathProbe) -> String {
        let args = build_args(policy, Path::new(cwd), Some(Path::new("/run/user/1/tmp")), probe);
        args.unwrap().iter().map(|arg| arg.to_str().unwrap()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn read_only_policy_binds_everything_read_only_without_network() {
        assert_eq!(
            render(&SandboxPolicy::read_only(), "/work", &FakeFs::default()),
            format!("{PREFIX} --ro-bind / / {DEVICES} {PRIVATE_TMP} --unshare-net --chdir /work")
        );
    }

    #[test]
    fn workspace_write_binds_roots_and_protects_git() {
        assert_eq!(
            render(&SandboxPolicy::workspace_write("/work"), "/work/sub", &FakeFs::default()),
            format!(
                "{PREFIX} --ro-bind / / {DEVICES} {PRIVATE_TMP} --bind /work /work \
                 --ro-bind /work/.git /work/.git --unshare-net --chdir /work/sub"
            )
        );
    }

    #[test]
    fn a_missing_git_directory_is_not_bound() {
        let fs = FakeFs::default().with("/work/.git", PathKind::Missing);
        let rendered = render(&SandboxPolicy::workspace_write("/work"), "/work", &fs);
        assert!(!rendered.contains(".git"));
    }

    #[test]
    fn a_git_file_of_a_linked_worktree_is_bound_read_only() {
        let fs = FakeFs::default().with("/work/.git", PathKind::File);
        let rendered = render(&SandboxPolicy::workspace_write("/work"), "/work", &fs);
        assert!(rendered.contains("--ro-bind /work/.git /work/.git"));
    }

    #[test]
    fn git_writes_can_be_allowed() {
        let policy =
            SandboxPolicy { allow_git_dir_write: true, ..SandboxPolicy::workspace_write("/work") };
        assert!(!render(&policy, "/work", &FakeFs::default()).contains(".git"));
    }

    #[test]
    fn writable_roots_mount_after_tmp_so_roots_under_tmp_survive() {
        let rendered = render(
            &SandboxPolicy::workspace_write("/tmp/project"),
            "/tmp/project",
            &FakeFs::default(),
        );
        let tmpfs = rendered.find("--tmpfs /tmp").unwrap();
        let bind = rendered.find("--bind /tmp/project /tmp/project").unwrap();
        assert!(tmpfs < bind);
    }

    #[test]
    fn read_only_carve_outs_mount_after_writable_roots() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/a", "/b"])
            .read_only_path("/a/vendor")
            .read_only_path("/outside")
            .allow_git_dir_write(true)
            .build_unchecked();
        let rendered = render(&policy, "/a", &FakeFs::default());
        assert!(rendered.contains("--bind /a /a --bind /b /b --ro-bind /a/vendor /a/vendor"));
        assert!(
            !rendered.contains("/outside"),
            "paths outside writable roots are already read-only"
        );
    }

    #[test]
    fn a_read_only_ancestor_overrides_a_writable_root() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/a/b")
            .read_only_path("/a")
            .allow_git_dir_write(true)
            .build_unchecked();
        let rendered = render(&policy, "/a/b", &FakeFs::default());
        assert!(rendered.contains("--bind /a/b /a/b --ro-bind /a /a"));
    }

    #[test]
    fn carve_outs_apply_inside_the_private_tmp() {
        let policy = SandboxPolicy::builder(SandboxMode::ReadOnly)
            .read_only_path("/tmp/keep")
            .build_unchecked();
        assert!(render(&policy, "/", &FakeFs::default()).contains("--ro-bind /tmp/keep /tmp/keep"));
    }

    #[test]
    fn shared_tmp_binds_host_temporary_directories() {
        let policy = SandboxPolicy { tmp: TmpDirPolicy::Shared, ..SandboxPolicy::read_only() };
        let rendered = render(&policy, "/work", &FakeFs::default());
        assert!(rendered.contains(
            "--bind /run/user/1/tmp /run/user/1/tmp --bind /tmp /tmp --bind /var/tmp /var/tmp"
        ));
        assert!(!rendered.contains("--tmpfs"));
        assert!(!rendered.contains("--setenv"));
        let fs = FakeFs::default()
            .with("/var/tmp", PathKind::Missing)
            .with("/run/user/1/tmp", PathKind::File);
        let rendered = render(&policy, "/work", &fs);
        assert!(rendered.contains("--bind /tmp /tmp"));
        assert!(!rendered.contains("/var/tmp"));
        assert!(!rendered.contains("/run/user"));
    }

    #[test]
    fn shared_tmp_never_binds_the_filesystem_root_or_relative_paths() {
        let policy = SandboxPolicy { tmp: TmpDirPolicy::Shared, ..SandboxPolicy::read_only() };
        for odd in ["/", "relative/tmp"] {
            let args =
                build_args(&policy, Path::new("/"), Some(Path::new(odd)), &FakeFs::default())
                    .unwrap();
            let rendered: Vec<&str> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
            assert!(!rendered.windows(3).any(|w| w == ["--bind", "/", "/"]));
            assert!(!rendered.contains(&"relative/tmp"));
        }
    }

    #[test]
    fn tmp_none_leaves_tmp_read_only() {
        let policy = SandboxPolicy { tmp: TmpDirPolicy::None, ..SandboxPolicy::read_only() };
        assert_eq!(
            render(&policy, "/work", &FakeFs::default()),
            format!("{PREFIX} --ro-bind / / {DEVICES} --unshare-net --chdir /work")
        );
    }

    #[test]
    fn restricted_reads_bind_only_system_and_policy_roots() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/work")
            .readable_root("/data")
            .build_unchecked();
        let rendered = render(&policy, "/work", &FakeFs::default());
        assert!(!rendered.contains("--ro-bind / /"));
        for root in LINUX_SYSTEM_READ_ROOTS {
            assert!(rendered.contains(&format!("--ro-bind-try {root} {root}")), "{root}");
        }
        let data = rendered.find("--ro-bind /data /data").unwrap();
        let devices = rendered.find(DEVICES).unwrap();
        let work = rendered.find("--bind /work /work").unwrap();
        assert!(data < devices && devices < work);
    }

    #[test]
    fn restricted_reads_require_a_visible_working_directory() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/work")
            .readable_root("/data")
            .build_unchecked();
        for visible in ["/work/sub", "/data", "/usr/share", "/tmp"] {
            assert!(build_args(&policy, Path::new(visible), None, &FakeFs::default()).is_ok());
        }
        let error =
            build_args(&policy, Path::new("/home/u"), None, &FakeFs::default()).unwrap_err();
        assert!(
            matches!(error, SandboxError::InvalidCommand(message) if message.contains("/home/u"))
        );
    }

    #[test]
    fn denied_paths_are_hidden_according_to_their_kind() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/work")
            .deny_path("/home/u/.ssh")
            .deny_path("/work/.env")
            .deny_path("/gone")
            .build_unchecked();
        let fs =
            FakeFs::default().with("/work/.env", PathKind::File).with("/gone", PathKind::Missing);
        let rendered = render(&policy, "/work", &fs);
        assert!(rendered.contains("--tmpfs /home/u/.ssh --remount-ro /home/u/.ssh"));
        assert!(rendered.contains("--ro-bind /dev/null /work/.env"));
        assert!(!rendered.contains("/gone"));
        // Denials come after every bind so nothing re-exposes the path.
        assert!(
            rendered.find("--bind /work /work").unwrap() < rendered.find("/work/.env").unwrap()
        );
        assert!(
            rendered.rfind("--ro-bind /work/.git").unwrap()
                < rendered.find("--tmpfs /home").unwrap()
        );
    }

    #[test]
    fn network_allowed_shares_the_host_network() {
        let policy =
            SandboxPolicy { network: NetworkPolicy::Allowed, ..SandboxPolicy::read_only() };
        assert!(!render(&policy, "/", &FakeFs::default()).contains("--unshare-net"));
    }

    #[test]
    fn host_lists_fail_closed_but_an_empty_list_means_denied() {
        let empty = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec![]),
            ..SandboxPolicy::read_only()
        };
        assert!(render(&empty, "/", &FakeFs::default()).contains("--unshare-net"));
        for host in ["example.com", "localhost:8080"] {
            let policy = SandboxPolicy {
                network: NetworkPolicy::AllowHosts(vec![host.into()]),
                ..SandboxPolicy::read_only()
            };
            let error = build_args(&policy, Path::new("/"), None, &FakeFs::default()).unwrap_err();
            assert!(
                matches!(error, SandboxError::Unsupported { backend: "bubblewrap", .. }),
                "{host}"
            );
        }
    }

    #[test]
    fn paths_with_spaces_and_unicode_stay_single_arguments() {
        let root = "/work/my proj — ü/\"q\"";
        let args = build_args(
            &SandboxPolicy::workspace_write(root),
            Path::new(root),
            None,
            &FakeFs::default(),
        )
        .unwrap();
        let position = args.iter().position(|arg| arg == "--bind").unwrap();
        assert_eq!(args[position + 1], root);
        assert_eq!(args[position + 2], root);
        assert_eq!(args.last().unwrap(), root);
    }

    #[test]
    fn invalid_policies_are_rejected() {
        let relative = SandboxPolicy::workspace_write("relative");
        assert!(matches!(
            build_args(&relative, Path::new("/"), None, &FakeFs::default()),
            Err(SandboxError::InvalidPolicy(_))
        ));
    }

    #[test]
    fn launcher_lookup_prefers_fixed_locations_and_ignores_relative_path_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bwrap"), "").unwrap();
        let path = std::env::join_paths([Path::new("relative"), dir.path()]).unwrap();
        let found = find_bwrap(Some(&path)).unwrap();
        let fixed = BWRAP_LOCATIONS.iter().map(PathBuf::from).find(|p| p.is_file());
        assert_eq!(found, fixed.unwrap_or_else(|| dir.path().join("bwrap")));
        let empty = tempfile::tempdir().unwrap();
        if BWRAP_LOCATIONS.iter().all(|p| !Path::new(p).is_file()) {
            assert_eq!(find_bwrap(Some(empty.path().as_os_str())), None);
            assert_eq!(find_bwrap(None), None);
        }
    }

    #[test]
    fn wrap_appends_the_command_after_a_separator() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let backend = Bubblewrap::with_launcher("/opt/bwrap");
        let command = SandboxCommand::new("cargo", &root).args(["test", "--", "--nocapture"]);
        let wrapped = backend.wrap(&command, &SandboxPolicy::workspace_write(&root)).unwrap();
        assert_eq!(wrapped.program, "/opt/bwrap");
        assert_eq!(wrapped.backend, "bubblewrap");
        let separator = wrapped.args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(&wrapped.args[separator + 1..], ["cargo", "test", "--", "--nocapture"]);
        assert_eq!(wrapped.args[separator - 1], root.as_os_str());
        assert_eq!(wrapped.args[separator - 2], "--chdir");
        assert_eq!(backend.launcher(), Some(Path::new("/opt/bwrap")));
    }

    #[test]
    fn wrap_without_a_launcher_fails_closed_but_full_access_passes_through() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Bubblewrap { launcher: None };
        let command = SandboxCommand::new("true", dir.path());
        let error = backend.wrap(&command, &SandboxPolicy::read_only()).unwrap_err();
        assert!(
            matches!(&error, SandboxError::Unavailable { remedy, .. } if remedy.contains("bubblewrap"))
        );
        assert!(!backend.available().is_available());
        let wrapped = backend.wrap(&command, &SandboxPolicy::danger_full_access()).unwrap();
        assert_eq!(wrapped.backend, "none");
    }

    #[test]
    fn a_missing_launcher_is_reported_as_unavailable() {
        let backend = Bubblewrap::with_launcher("/nonexistent/bwrap");
        let Availability::Unavailable { reason, remedy } = backend.available() else {
            panic!("expected unavailable");
        };
        assert!(reason.contains("/nonexistent/bwrap"));
        assert!(remedy.contains("Install bubblewrap"));
    }
}
