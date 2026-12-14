//! The command to confine and the wrapped command line that confines it.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::error::SandboxError;
use crate::policy::{SandboxPolicy, check_path};

/// A command the agent wants to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxCommand {
    /// Program name (looked up on the sandboxed `PATH`) or path.
    pub program: OsString,
    /// Arguments, not including the program.
    pub args: Vec<OsString>,
    /// Working directory. Must be absolute and exist.
    pub cwd: PathBuf,
    /// Variables set on top of the environment produced by the policy's
    /// [`EnvPolicy`](crate::EnvPolicy).
    pub env: BTreeMap<String, String>,
}

impl SandboxCommand {
    /// A command running `program` in `cwd`.
    pub fn new(program: impl Into<OsString>, cwd: impl Into<PathBuf>) -> Self {
        Self { program: program.into(), args: Vec::new(), cwd: cwd.into(), env: BTreeMap::new() }
    }

    /// `/bin/sh -c <script>` in `cwd`.
    pub fn shell(script: impl Into<OsString>, cwd: impl Into<PathBuf>) -> Self {
        Self::new("/bin/sh", cwd).arg("-c").arg(script)
    }

    /// Append one argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Append several arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set an environment variable for this command.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Check the command is well formed, without touching the filesystem.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if self.program.is_empty() {
            return Err(SandboxError::InvalidCommand("program is empty".into()));
        }
        let has_nul = |text: &OsStr| text.as_encoded_bytes().contains(&0);
        if has_nul(&self.program) || self.args.iter().any(|arg| has_nul(arg)) {
            return Err(SandboxError::InvalidCommand(
                "program or argument contains a NUL byte".into(),
            ));
        }
        for (name, value) in &self.env {
            if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                return Err(SandboxError::InvalidCommand(format!(
                    "environment variable `{name}` has a malformed name or value"
                )));
            }
        }
        check_path("working directory", &self.cwd)
            .map_err(|error| SandboxError::InvalidCommand(error.to_string()))
    }

    /// Validate the command and return its working directory with symlinks resolved.
    pub fn resolved_cwd(&self) -> Result<PathBuf, SandboxError> {
        self.validate()?;
        let cwd = dunce::canonicalize(&self.cwd).map_err(|error| {
            SandboxError::InvalidCommand(format!(
                "working directory `{}` cannot be resolved: {error}",
                self.cwd.display()
            ))
        })?;
        if !cwd.is_dir() {
            return Err(SandboxError::InvalidCommand(format!(
                "working directory `{}` is not a directory",
                cwd.display()
            )));
        }
        Ok(cwd)
    }

    /// The environment the command receives: the policy's passthrough rules applied to `parent`,
    /// then this command's own variables.
    #[must_use]
    pub fn environment<I>(&self, policy: &SandboxPolicy, parent: I) -> BTreeMap<String, String>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut env = policy.env.resolve(parent);
        env.extend(self.env.iter().map(|(name, value)| (name.clone(), value.clone())));
        env
    }

    pub(crate) fn process_environment(&self, policy: &SandboxPolicy) -> BTreeMap<String, String> {
        let mut env = policy.env.resolve_from_process();
        env.extend(self.env.iter().map(|(name, value)| (name.clone(), value.clone())));
        env
    }
}

/// A command line that runs a [`SandboxCommand`] under a sandbox launcher.
///
/// Keep the value (or at least its [`cleanup`](Self::cleanup)) alive until the child has exited:
/// dropping it removes the temporary files the sandbox relies on.
#[derive(Debug)]
pub struct WrappedCommand {
    /// Launcher (or, without a sandbox, the original program).
    pub program: OsString,
    /// Launcher arguments followed by the original command line.
    pub args: Vec<OsString>,
    /// The complete environment. Nothing is inherited from the parent beyond this map.
    pub env: BTreeMap<String, String>,
    /// Working directory, with symlinks resolved.
    pub cwd: PathBuf,
    /// Temporary files to remove once the child has exited.
    pub cleanup: Cleanup,
    /// Name of the backend that produced this command.
    pub backend: &'static str,
}

impl WrappedCommand {
    /// Build a [`tokio::process::Command`] with the program, arguments, working directory and an
    /// exact (cleared, then populated) environment. Standard streams are left for the caller.
    #[must_use]
    pub fn to_command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
        command.args(&self.args).env_clear().envs(&self.env).current_dir(&self.cwd);
        command
    }

    /// The full argument vector, program first.
    #[must_use]
    pub fn argv(&self) -> Vec<&OsStr> {
        std::iter::once(self.program.as_os_str())
            .chain(self.args.iter().map(OsString::as_os_str))
            .collect()
    }
}

/// Temporary files and directories owned by a wrapped command, removed on drop.
#[derive(Debug, Default)]
pub struct Cleanup {
    paths: Vec<PathBuf>,
}

impl Cleanup {
    /// Nothing to clean up.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Take ownership of `paths`; they are deleted when the value is dropped.
    #[must_use]
    pub fn of(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }

    /// Paths that will be removed.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Remove everything now. Called automatically on drop; safe to call more than once.
    pub fn run(&mut self) {
        for path in self.paths.drain(..) {
            remove(&path);
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.run();
    }
}

fn remove(path: &Path) {
    // `symlink_metadata` so that a symlink planted in place of our directory is unlinked rather
    // than followed.
    let result = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    if let Err(error) = result
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "failed to remove sandbox temporary path");
    }
}

// These cases spell paths the POSIX way (`/w`, `/tmp`), which Windows does not consider
// absolute. No backend confines anything there, so the module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::env::EnvPolicy;

    #[test]
    fn builder_collects_arguments_and_environment() {
        let command =
            SandboxCommand::new("cargo", "/w").arg("test").args(["-p", "x"]).env("A", "1");
        assert_eq!(command.program, "cargo");
        assert_eq!(command.args, ["test", "-p", "x"]);
        assert_eq!(command.env["A"], "1");
        let shell = SandboxCommand::shell("echo hi", "/w");
        assert_eq!(shell.program, "/bin/sh");
        assert_eq!(shell.args, ["-c", "echo hi"]);
    }

    #[test]
    fn validation_rejects_malformed_commands() {
        let invalid = |command: SandboxCommand| {
            matches!(command.validate(), Err(SandboxError::InvalidCommand(_)))
        };
        assert!(invalid(SandboxCommand::new("", "/w")));
        assert!(invalid(SandboxCommand::new("a\0b", "/w")));
        assert!(invalid(SandboxCommand::new("a", "/w").arg("x\0")));
        assert!(invalid(SandboxCommand::new("a", "relative")));
        assert!(invalid(SandboxCommand::new("a", "/w/../x")));
        assert!(invalid(SandboxCommand::new("a", "/w").env("A=B", "1")));
        assert!(invalid(SandboxCommand::new("a", "/w").env("", "1")));
        assert!(invalid(SandboxCommand::new("a", "/w").env("A", "x\0")));
        assert!(SandboxCommand::new("a", "/w").arg("").validate().is_ok());
    }

    #[test]
    fn resolved_cwd_requires_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(dir.path()).unwrap();
        assert_eq!(SandboxCommand::new("a", dir.path()).resolved_cwd().unwrap(), real);
        let missing = SandboxCommand::new("a", real.join("missing")).resolved_cwd();
        assert!(
            matches!(missing, Err(SandboxError::InvalidCommand(message)) if message.contains("cannot be resolved"))
        );
        std::fs::write(real.join("file"), "").unwrap();
        let file = SandboxCommand::new("a", real.join("file")).resolved_cwd();
        assert!(
            matches!(file, Err(SandboxError::InvalidCommand(message)) if message.contains("not a directory"))
        );
    }

    #[test]
    fn command_environment_overrides_the_policy_environment() {
        let mut policy = SandboxPolicy::read_only();
        policy.env = EnvPolicy::default();
        policy.env.set.insert("A".into(), "policy".into());
        let parent = [("PATH", "/bin"), ("SECRET_TOKEN", "x")].map(|(k, v)| (k.into(), v.into()));
        let env = SandboxCommand::new("a", "/w").env("A", "command").environment(&policy, parent);
        assert_eq!(
            env,
            BTreeMap::from([("A".into(), "command".into()), ("PATH".into(), "/bin".into())])
        );
    }

    #[test]
    fn cleanup_removes_files_and_directories_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("d");
        std::fs::create_dir_all(nested.join("inner")).unwrap();
        std::fs::write(nested.join("inner/f"), "x").unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let cleanup = Cleanup::of(vec![nested.clone(), file.clone(), dir.path().join("missing")]);
        assert_eq!(cleanup.paths().len(), 3);
        drop(cleanup);
        assert!(!nested.exists());
        assert!(!file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut cleanup = Cleanup::of(vec![link.clone()]);
        cleanup.run();
        cleanup.run();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target.join("keep").exists());
    }

    #[tokio::test]
    async fn wrapped_command_runs_with_an_exact_environment() {
        let dir = tempfile::tempdir().unwrap();
        let wrapped = WrappedCommand {
            program: "/usr/bin/env".into(),
            args: vec![],
            env: BTreeMap::from([("ONLY".to_owned(), "this".to_owned())]),
            cwd: dir.path().to_path_buf(),
            cleanup: Cleanup::none(),
            backend: "test",
        };
        assert_eq!(wrapped.argv(), ["/usr/bin/env"]);
        let output = wrapped.to_command().output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ONLY=this");
    }
}
