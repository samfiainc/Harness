//! macOS backend: run commands under `/usr/bin/sandbox-exec` with a generated profile.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::{Availability, NoSandbox, SandboxBackend};
use crate::command::{Cleanup, SandboxCommand, WrappedCommand};
use crate::error::SandboxError;
use crate::policy::{SandboxPolicy, TmpDirPolicy};
use crate::seatbelt_profile::{SEATBELT, build_profile};

/// The only launcher path that is trusted. It is never looked up on `PATH`, so a planted
/// `sandbox-exec` earlier on `PATH` cannot stand in for the real one.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Confines commands with the macOS Seatbelt sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seatbelt {
    launcher: PathBuf,
}

impl Default for Seatbelt {
    fn default() -> Self {
        Self { launcher: PathBuf::from(SANDBOX_EXEC) }
    }
}

impl Seatbelt {
    /// Use the system launcher at [`SANDBOX_EXEC`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a launcher at a non-standard location (for tests).
    #[must_use]
    pub fn with_launcher(launcher: impl Into<PathBuf>) -> Self {
        Self { launcher: launcher.into() }
    }
}

impl SandboxBackend for Seatbelt {
    fn name(&self) -> &'static str {
        SEATBELT
    }

    fn available(&self) -> Availability {
        if !self.launcher.is_file() {
            return Availability::unavailable(
                format!("`{}` does not exist", self.launcher.display()),
                "Seatbelt is part of macOS; on other systems use the platform's own backend",
            );
        }
        // The launcher exists on every Mac, but applying a profile fails when this process is
        // itself already inside a sandbox, so prove it works end to end.
        let probe = Command::new(&self.launcher)
            .args(["-p", "(version 1)(allow default)", "--", "/usr/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        match probe {
            Ok(output) if output.status.success() => Availability::Available,
            Ok(output) => Availability::unavailable(
                format!(
                    "`{}` could not apply a profile ({}): {}",
                    self.launcher.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                "This usually means the process is already sandboxed; run Harness outside the \
                 enclosing sandbox",
            ),
            Err(error) => Availability::unavailable(
                format!("`{}` could not be started: {error}", self.launcher.display()),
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
        let policy = policy.canonicalize()?;
        let cwd = command.resolved_cwd()?;
        let mut env = command.process_environment(&policy);
        let mut cleanup = Cleanup::none();
        let tmp_dirs = match policy.tmp {
            TmpDirPolicy::Private => {
                let dir = create_private_tmp_dir()?;
                cleanup = Cleanup::of(vec![dir.clone()]);
                env.insert("TMPDIR".to_owned(), path_text(&dir)?);
                vec![dir]
            }
            TmpDirPolicy::Shared => {
                let configured = env.get("TMPDIR").map(PathBuf::from);
                shared_tmp_dirs(configured.as_deref())
            }
            TmpDirPolicy::None => Vec::new(),
        };
        let profile = build_profile(&policy, &tmp_dirs)?;
        let mut args: Vec<OsString> = vec!["-p".into(), profile.into(), "--".into()];
        args.push(command.program.clone());
        args.extend(command.args.iter().cloned());
        Ok(WrappedCommand {
            program: self.launcher.clone().into_os_string(),
            args,
            env,
            cwd,
            cleanup,
            backend: SEATBELT,
        })
    }
}

fn path_text(path: &Path) -> Result<String, SandboxError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        SandboxError::InvalidCommand(format!("`{}` is not valid UTF-8", path.display()))
    })
}

/// The host's shared temporary directories, resolved, for [`TmpDirPolicy::Shared`].
///
/// Anything that fails to resolve, or resolves to `/`, is left out: it is never worth widening
/// write access to the whole filesystem because `TMPDIR` is set to something odd.
pub(crate) fn shared_tmp_dirs(configured: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [Some(Path::new("/tmp")), Some(Path::new("/var/tmp")), configured]
        .into_iter()
        .flatten()
        .filter(|path| path.is_absolute())
        .filter_map(|path| dunce::canonicalize(path).ok())
        .filter(|path| path.is_dir() && path.parent().is_some())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create a fresh directory, private to this user, below the system temporary directory.
///
/// `create_dir` fails if the name already exists, so a pre-planted directory or symlink is never
/// adopted; the name only needs to be unlikely to collide, not unguessable.
pub(crate) fn create_private_tmp_dir() -> Result<PathBuf, SandboxError> {
    let base = std::env::temp_dir();
    let base = dunce::canonicalize(&base).map_err(|error| {
        SandboxError::io(format!("resolve temporary directory `{}`", base.display()), error)
    })?;
    let nanos =
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
    let mut last_error = None;
    for _ in 0..16 {
        let unique = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("harness-sandbox-{}-{nanos:x}-{unique}", std::process::id()));
        #[cfg_attr(not(unix), expect(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => {
                seed_toolchain_cache(&base, &dir);
                return Ok(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(SandboxError::io(
                    format!("create private temporary directory `{}`", dir.display()),
                    error,
                ));
            }
        }
    }
    Err(SandboxError::io(
        format!("create a private temporary directory in `{}`", base.display()),
        last_error.unwrap_or_else(|| std::io::ErrorKind::AlreadyExists.into()),
    ))
}

/// Apple's toolchain shims (`/usr/bin/git`, `cc`, `python3`, ...) resolve the real tool through
/// `xcrun`, which caches its answers in `$TMPDIR/xcrun_db`. In a fresh private directory every
/// sandboxed command would pay a second-long `xcodebuild` lookup and print its diagnostics, so
/// start from the host's cache. The file only maps tool names to paths; failure is harmless.
fn seed_toolchain_cache(host_tmp: &Path, private_tmp: &Path) {
    const CACHE: &str = "xcrun_db";
    if cfg!(target_os = "macos") {
        let source = host_tmp.join(CACHE);
        let is_regular_file =
            std::fs::symlink_metadata(&source).is_ok_and(|metadata| metadata.is_file());
        if is_regular_file && let Err(error) = std::fs::copy(&source, private_tmp.join(CACHE)) {
            tracing::debug!(%error, "could not seed the xcrun cache");
        }
    }
}

// These cases spell paths the POSIX way (`/w`, `/tmp`), which Windows does not consider
// absolute. No backend confines anything there, so the module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::network::NetworkPolicy;

    fn profile(wrapped: &WrappedCommand) -> String {
        wrapped.args[1].to_str().unwrap().to_owned()
    }

    #[test]
    fn wraps_the_command_after_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let command = SandboxCommand::new("cargo", dir.path()).args(["test", "--", "-p"]);
        let wrapped =
            Seatbelt::new().wrap(&command, &SandboxPolicy::workspace_write(&root)).unwrap();
        assert_eq!(wrapped.program, SANDBOX_EXEC);
        assert_eq!(wrapped.args[0], "-p");
        assert_eq!(&wrapped.args[2..], ["--", "cargo", "test", "--", "-p"]);
        assert_eq!(wrapped.cwd, root);
        assert_eq!(wrapped.backend, "seatbelt");
        let profile = profile(&wrapped);
        assert!(profile.contains(&format!("(subpath \"{}\")", root.display())));
        assert!(profile.contains(&format!("(require-not (subpath \"{}/.git\"))", root.display())));
    }

    #[test]
    fn private_tmp_is_created_exported_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let command = SandboxCommand::new("true", dir.path());
        let wrapped = Seatbelt::new().wrap(&command, &SandboxPolicy::read_only()).unwrap();
        let tmp = PathBuf::from(&wrapped.env["TMPDIR"]);
        assert!(tmp.is_dir());
        assert_eq!(wrapped.cleanup.paths(), std::slice::from_ref(&tmp));
        assert!(
            profile(&wrapped)
                .contains(&format!("(allow file-write* (subpath \"{}\"))", tmp.display()))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(wrapped);
        assert!(!tmp.exists());
    }

    #[test]
    fn the_toolchain_cache_is_seeded_only_from_a_regular_file() {
        let host = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        seed_toolchain_cache(host.path(), private.path());
        assert!(!private.path().join("xcrun_db").exists(), "nothing to seed from");
        std::fs::write(host.path().join("xcrun_db"), "cache").unwrap();
        seed_toolchain_cache(host.path(), private.path());
        let seeded = std::fs::read_to_string(private.path().join("xcrun_db")).ok();
        assert_eq!(seeded.as_deref(), cfg!(target_os = "macos").then_some("cache"));
    }

    #[test]
    fn private_tmp_dirs_are_unique() {
        let a = create_private_tmp_dir().unwrap();
        let b = create_private_tmp_dir().unwrap();
        assert_ne!(a, b);
        drop(Cleanup::of(vec![a, b]));
    }

    #[test]
    fn tmp_none_grants_no_writes_in_read_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy { tmp: TmpDirPolicy::None, ..SandboxPolicy::read_only() };
        let wrapped =
            Seatbelt::new().wrap(&SandboxCommand::new("true", dir.path()), &policy).unwrap();
        assert!(!profile(&wrapped).contains("(allow file-write* "));
        assert!(wrapped.cleanup.paths().is_empty());
    }

    #[test]
    fn shared_tmp_dirs_are_resolved_and_never_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(dir.path()).unwrap();
        let dirs = shared_tmp_dirs(Some(dir.path()));
        assert!(dirs.contains(&real));
        assert!(dirs.contains(&dunce::canonicalize("/tmp").unwrap()));
        assert!(dirs.iter().all(|path| path.is_absolute() && path.parent().is_some()));
        assert!(!shared_tmp_dirs(Some(Path::new("/"))).contains(&PathBuf::from("/")));
        assert!(
            !shared_tmp_dirs(Some(Path::new("relative"))).iter().any(|p| p.ends_with("relative"))
        );
        let missing = real.join("missing");
        assert!(!shared_tmp_dirs(Some(&missing)).contains(&missing));
    }

    #[test]
    fn full_access_bypasses_the_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let command = SandboxCommand::new("echo", dir.path());
        let wrapped = Seatbelt::new().wrap(&command, &SandboxPolicy::danger_full_access()).unwrap();
        assert_eq!(wrapped.argv(), ["echo"]);
        assert_eq!(wrapped.backend, "none");
    }

    #[test]
    fn errors_surface_before_any_temporary_directory_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let command = SandboxCommand::new("true", dir.path());
        let missing = SandboxPolicy::workspace_write(dir.path().join("missing"));
        assert!(matches!(
            Seatbelt::new().wrap(&command, &missing),
            Err(SandboxError::InvalidPolicy(_))
        ));
        let bad_cwd = SandboxCommand::new("true", dir.path().join("missing"));
        assert!(matches!(
            Seatbelt::new().wrap(&bad_cwd, &SandboxPolicy::read_only()),
            Err(SandboxError::InvalidCommand(_))
        ));
        let unsupported = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec!["example.com".into()]),
            ..SandboxPolicy::read_only()
        };
        assert!(matches!(
            Seatbelt::new().wrap(&command, &unsupported),
            Err(SandboxError::Unsupported { .. })
        ));
    }

    #[test]
    fn a_missing_launcher_is_reported_as_unavailable() {
        let backend = Seatbelt::with_launcher("/nonexistent/sandbox-exec");
        let Availability::Unavailable { reason, .. } = backend.available() else {
            panic!("expected unavailable");
        };
        assert!(reason.contains("/nonexistent/sandbox-exec"));
    }
}
