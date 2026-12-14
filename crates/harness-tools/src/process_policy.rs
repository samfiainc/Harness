//! Side-effect-free policy checks for direct process execution.
//!
//! These helpers do not provide an operating-system sandbox. In particular, an allow-listed
//! executable retains the user's permissions and may itself interpret code or spawn children.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{ToolError, Workspace};

/// An executable or argument policy violation.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ProcessPolicyError {
    #[error("executable must not be empty")]
    EmptyExecutable,
    #[error("executable is not on the allow list: {0}")]
    ExecutableNotAllowed(String),
    #[error("executable is explicitly denied: {0}")]
    ExecutableDenied(String),
    #[error("dangerous option for {executable} at argument {index}: {option} ({reason})")]
    DangerousOption { executable: String, index: usize, option: String, reason: &'static str },
}

/// A recognized option that can execute another command or bypass command configuration policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DangerousOption {
    /// Zero-based argument index, excluding the executable itself.
    pub index: usize,
    /// The complete argument containing the option.
    pub option: OsString,
    /// Why the option is rejected.
    pub reason: &'static str,
}

/// Allow-list policy for executables and inherited environment variables.
///
/// Both lists start empty, so the default policy denies every executable and removes every
/// inherited variable. Explicit executable denials take precedence over allowances. Bare
/// executable names match the final path component; entries containing path components match the
/// complete executable string exactly. Matching is case-insensitive on Windows.
#[derive(Clone, Debug, Default)]
pub struct ProcessPolicy {
    allowed_executables: BTreeSet<OsString>,
    denied_executables: BTreeSet<OsString>,
    allowed_environment: BTreeSet<OsString>,
}

impl ProcessPolicy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow an executable name or exact executable path.
    pub fn allow_executable(&mut self, executable: impl Into<OsString>) -> &mut Self {
        self.allowed_executables.insert(executable.into());
        self
    }

    /// Deny an executable name or exact executable path, even if it is also allowed.
    pub fn deny_executable(&mut self, executable: impl Into<OsString>) -> &mut Self {
        self.denied_executables.insert(executable.into());
        self
    }

    /// Permit one variable to be copied from the inherited environment.
    pub fn allow_environment_variable(&mut self, name: impl Into<OsString>) -> &mut Self {
        self.allowed_environment.insert(normalize_environment_key(name.into()));
        self
    }

    /// Authorize an executable without starting it or resolving it through `PATH`.
    pub fn authorize_executable(
        &self,
        executable: impl AsRef<OsStr>,
    ) -> Result<(), ProcessPolicyError> {
        let executable = executable.as_ref();
        if executable.is_empty() {
            return Err(ProcessPolicyError::EmptyExecutable);
        }
        let display = executable.to_string_lossy().into_owned();
        if self.denied_executables.iter().any(|entry| executable_matches(entry, executable)) {
            return Err(ProcessPolicyError::ExecutableDenied(display));
        }
        if self.allowed_executables.iter().any(|entry| executable_matches(entry, executable)) {
            Ok(())
        } else {
            Err(ProcessPolicyError::ExecutableNotAllowed(display))
        }
    }

    /// Authorize an executable and reject recognized dangerous options in its arguments.
    pub fn authorize_command<S: AsRef<OsStr>>(
        &self,
        executable: impl AsRef<OsStr>,
        arguments: &[S],
    ) -> Result<(), ProcessPolicyError> {
        let executable = executable.as_ref();
        self.authorize_executable(executable)?;
        if let Some(dangerous) = find_dangerous_option(executable, arguments) {
            return Err(ProcessPolicyError::DangerousOption {
                executable: executable.to_string_lossy().into_owned(),
                index: dangerous.index,
                option: dangerous.option.to_string_lossy().into_owned(),
                reason: dangerous.reason,
            });
        }
        Ok(())
    }

    /// Copy only explicitly allowed variables from an inherited environment.
    ///
    /// Apply the returned map with `Command::env_clear` followed by `Command::envs`; merely
    /// passing it to `envs` would retain variables that this function removed.
    #[must_use]
    pub fn sanitize_environment<I, K, V>(&self, inherited: I) -> BTreeMap<OsString, OsString>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        inherited
            .into_iter()
            .filter(|(name, _)| {
                self.allowed_environment
                    .contains(&normalize_environment_key(name.as_ref().to_os_string()))
            })
            .map(|(name, value)| {
                (
                    normalize_environment_key(name.as_ref().to_os_string()),
                    value.as_ref().to_os_string(),
                )
            })
            .collect()
    }
}

/// Resolve and validate an existing working directory inside the workspace.
///
/// Absolute paths, traversal outside the root, symlink escapes, missing paths, and regular files
/// are rejected. The returned path is canonical. As with other path-based checks, this does not
/// pin the directory against concurrent filesystem changes.
pub fn validate_working_directory(
    workspace: &Workspace,
    cwd: impl AsRef<Path>,
) -> Result<PathBuf, ToolError> {
    let cwd = cwd.as_ref();
    let candidate = workspace.resolve(cwd)?;
    let canonical =
        fs::canonicalize(&candidate).map_err(|error| ToolError::io(&candidate, error))?;
    if !canonical.starts_with(workspace.root()) {
        return Err(ToolError::OutsideWorkspace(cwd.to_path_buf()));
    }
    if !canonical.is_dir() {
        return Err(ToolError::Denied(format!(
            "working directory is not a directory: {}",
            cwd.display()
        )));
    }
    Ok(canonical)
}

/// Find a known option that directly requests command execution or bypasses command policy.
///
/// Detection covers Git global configuration/path overrides, shell command flags, `find -exec`
/// variants, and command-execution options for `tar` and `make`. It deliberately stops at option
/// terminators and command operands where those programs do. This is a conservative safeguard,
/// not a complete interpreter or argument grammar; executable allow-listing remains necessary.
#[must_use]
pub fn find_dangerous_option<S: AsRef<OsStr>>(
    executable: impl AsRef<OsStr>,
    arguments: &[S],
) -> Option<DangerousOption> {
    let arguments = arguments.iter().map(AsRef::as_ref).collect::<Vec<_>>();
    let name = executable_name(executable.as_ref());
    let detected = match name.as_str() {
        "git" => find_git_option(&arguments),
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "mksh" => find_shell_option(&arguments),
        "cmd" => find_windows_shell_option(&arguments, true),
        "powershell" | "pwsh" => find_windows_shell_option(&arguments, false),
        "find" => find_exact_option(
            &arguments,
            &["-exec", "-execdir", "-ok", "-okdir"],
            "find expression executes another program",
        ),
        "tar" => find_tar_option(&arguments),
        "make" | "gmake" => {
            find_long_option(&arguments, &["--eval"], "make option can evaluate shell functions")
        }
        _ => None,
    };
    detected.map(|(index, reason)| DangerousOption {
        index,
        option: arguments[index].to_os_string(),
        reason,
    })
}

fn executable_name(executable: &OsStr) -> String {
    let name = Path::new(executable).file_name().unwrap_or(executable);
    let name = name.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        let mut name = name;
        name.make_ascii_lowercase();
        for extension in [".exe", ".com", ".cmd", ".bat"] {
            if let Some(stem) = name.strip_suffix(extension) {
                name = stem.to_owned();
                break;
            }
        }
        name
    }
    #[cfg(not(windows))]
    {
        name
    }
}

fn find_git_option(arguments: &[&OsStr]) -> Option<(usize, &'static str)> {
    let mut index = 0;
    while index < arguments.len() {
        let bytes = arguments[index].as_encoded_bytes();
        if bytes == b"--" || bytes == b"-" || !bytes.starts_with(b"-") {
            break;
        }
        let reason = if bytes == b"-c"
            || bytes.starts_with(b"-c")
            || bytes == b"--config-env"
            || bytes.starts_with(b"--config-env=")
        {
            Some("Git configuration can define aliases or external commands")
        } else if bytes == b"--exec-path" || bytes.starts_with(b"--exec-path=") {
            Some("Git executable path override can select another program")
        } else if bytes == b"-C"
            || bytes.starts_with(b"-C")
            || bytes == b"--git-dir"
            || bytes.starts_with(b"--git-dir=")
            || bytes == b"--work-tree"
            || bytes.starts_with(b"--work-tree=")
        {
            Some("Git path override can bypass the validated working directory")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Some((index, reason));
        }
        if bytes == b"--namespace" || bytes == b"--super-prefix" || bytes == b"--attr-source" {
            index += 1;
        }
        index += 1;
    }
    None
}

fn find_shell_option(arguments: &[&OsStr]) -> Option<(usize, &'static str)> {
    let mut index = 0;
    while index < arguments.len() {
        let bytes = arguments[index].as_encoded_bytes();
        if bytes == b"--" || bytes == b"-" || !bytes.starts_with(b"-") {
            break;
        }
        if !bytes.starts_with(b"--") && bytes[1..].contains(&b'c') {
            return Some((index, "shell option requests command execution"));
        }
        if bytes == b"--init-file"
            || bytes.starts_with(b"--init-file=")
            || bytes == b"--rcfile"
            || bytes.starts_with(b"--rcfile=")
        {
            return Some((index, "shell option loads commands from a file"));
        }
        if !bytes.starts_with(b"--") && matches!(bytes.last(), Some(b'o' | b'O')) {
            index += 1;
        }
        index += 1;
    }
    None
}

fn find_windows_shell_option(arguments: &[&OsStr], cmd: bool) -> Option<(usize, &'static str)> {
    for (index, argument) in arguments.iter().enumerate() {
        let bytes = argument.as_encoded_bytes();
        if bytes == b"--" || (!bytes.starts_with(b"-") && !bytes.starts_with(b"/")) {
            break;
        }
        let dangerous = if cmd {
            bytes.eq_ignore_ascii_case(b"/c") || bytes.eq_ignore_ascii_case(b"/k")
        } else {
            [&b"-c"[..], &b"-command"[..], &b"-encodedcommand"[..]]
                .iter()
                .any(|option| bytes.eq_ignore_ascii_case(option))
        };
        if dangerous {
            return Some((index, "shell option requests command execution"));
        }
    }
    None
}

fn find_exact_option(
    arguments: &[&OsStr],
    options: &[&str],
    reason: &'static str,
) -> Option<(usize, &'static str)> {
    arguments
        .iter()
        .take_while(|argument| argument.as_encoded_bytes() != b"--")
        .position(|argument| options.iter().any(|option| argument == &OsStr::new(option)))
        .map(|index| (index, reason))
}

fn find_long_option(
    arguments: &[&OsStr],
    options: &[&str],
    reason: &'static str,
) -> Option<(usize, &'static str)> {
    arguments
        .iter()
        .take_while(|argument| argument.as_encoded_bytes() != b"--")
        .position(|argument| {
            let bytes = argument.as_encoded_bytes();
            options.iter().any(|option| {
                let option = option.as_bytes();
                bytes == option
                    || (bytes.starts_with(option) && bytes.get(option.len()) == Some(&b'='))
            })
        })
        .map(|index| (index, reason))
}

fn find_tar_option(arguments: &[&OsStr]) -> Option<(usize, &'static str)> {
    let reason = "tar option executes another program";
    arguments
        .iter()
        .take_while(|argument| argument.as_encoded_bytes() != b"--")
        .position(|argument| {
            let bytes = argument.as_encoded_bytes();
            (bytes.starts_with(b"-I") && !bytes.starts_with(b"--"))
                || [
                    &b"--checkpoint-action"[..],
                    &b"--info-script"[..],
                    &b"--rsh-command"[..],
                    &b"--to-command"[..],
                    &b"--use-compress-program"[..],
                ]
                .iter()
                .any(|option| {
                    bytes == *option
                        || (bytes.starts_with(option) && bytes.get(option.len()) == Some(&b'='))
                })
        })
        .map(|index| (index, reason))
}

fn executable_matches(pattern: &OsStr, executable: &OsStr) -> bool {
    let pattern_path = Path::new(pattern);
    let is_bare_name = pattern_path.file_name() == Some(pattern);
    let candidate = if is_bare_name { Path::new(executable).file_name() } else { Some(executable) };
    candidate.is_some_and(|candidate| os_str_eq(pattern, candidate))
}

#[cfg(not(windows))]
fn os_str_eq(left: &OsStr, right: &OsStr) -> bool {
    left == right
}

#[cfg(windows)]
fn os_str_eq(left: &OsStr, right: &OsStr) -> bool {
    left.as_encoded_bytes().eq_ignore_ascii_case(right.as_encoded_bytes())
}

#[cfg(not(windows))]
fn normalize_environment_key(name: OsString) -> OsString {
    name
}

#[cfg(windows)]
fn normalize_environment_key(name: OsString) -> OsString {
    name.to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_denies_executables_and_environment() {
        let policy = ProcessPolicy::new();
        assert_eq!(
            policy.authorize_executable("git"),
            Err(ProcessPolicyError::ExecutableNotAllowed("git".into()))
        );
        assert!(
            policy.sanitize_environment([("PATH", "/bin"), ("SECRET_TOKEN", "secret")]).is_empty()
        );
        assert_eq!(policy.authorize_executable(""), Err(ProcessPolicyError::EmptyExecutable));
    }

    #[test]
    fn executable_denials_take_precedence_and_match_path_basenames() {
        let mut policy = ProcessPolicy::new();
        policy.allow_executable("git").deny_executable("git");
        assert_eq!(
            policy.authorize_executable("/usr/bin/git"),
            Err(ProcessPolicyError::ExecutableDenied("/usr/bin/git".into()))
        );

        let mut policy = ProcessPolicy::new();
        policy.allow_executable("git");
        assert_eq!(policy.authorize_executable("git"), Ok(()));
        assert_eq!(policy.authorize_executable("/usr/bin/git"), Ok(()));
        assert!(policy.authorize_executable("git-lfs").is_err());
    }

    #[test]
    fn executable_path_entries_match_the_complete_path() {
        let mut policy = ProcessPolicy::new();
        policy.allow_executable("/usr/bin/git").deny_executable("/tmp/git");
        assert_eq!(policy.authorize_executable("/usr/bin/git"), Ok(()));
        assert!(policy.authorize_executable("git").is_err());
        assert!(policy.authorize_executable("/usr/local/bin/git").is_err());
        assert_eq!(
            policy.authorize_executable("/tmp/git"),
            Err(ProcessPolicyError::ExecutableDenied("/tmp/git".into()))
        );
    }

    #[test]
    fn sanitizes_environment_without_implicit_variables() {
        let mut policy = ProcessPolicy::new();
        policy.allow_environment_variable("PATH");
        let environment = policy.sanitize_environment([
            ("PATH", "/usr/bin"),
            ("HOME", "/home/user"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ]);
        assert_eq!(environment.len(), 1);
        assert_eq!(environment.get(OsStr::new("PATH")), Some(&OsString::from("/usr/bin")));
        assert!(!environment.contains_key(OsStr::new("HOME")));
        assert!(!environment.contains_key(OsStr::new("AWS_SECRET_ACCESS_KEY")));
    }

    #[cfg(not(windows))]
    #[test]
    fn environment_names_are_case_sensitive_on_unix() {
        let mut policy = ProcessPolicy::new();
        policy.allow_environment_variable("PATH");
        assert!(policy.sanitize_environment([("path", "/tmp")]).is_empty());
    }

    #[test]
    fn command_authorization_rejects_dangerous_arguments() {
        let mut policy = ProcessPolicy::new();
        policy.allow_executable("git");
        assert_eq!(
            policy.authorize_command("git", &["-c", "alias.status=!sh", "status"]),
            Err(ProcessPolicyError::DangerousOption {
                executable: "git".into(),
                index: 0,
                option: "-c".into(),
                reason: "Git configuration can define aliases or external commands",
            })
        );
        assert_eq!(policy.authorize_command("git", &["status", "--short"]), Ok(()));
        assert_eq!(policy.authorize_command("git", &["commit", "-m", "-c"]), Ok(()));
        assert!(policy.authorize_command("sh", &["-c", "true"]).is_err());
    }

    #[test]
    fn detects_git_global_overrides_before_the_subcommand() {
        for arguments in [
            &["-calias.s=!sh", "s"][..],
            &["--config-env=alias.s=ENV", "s"][..],
            &["--exec-path=/tmp", "status"][..],
            &["-C../outside", "status"][..],
            &["--git-dir", "../outside/.git", "status"][..],
            &["--work-tree=../outside", "checkout"][..],
            &["--namespace", "namespace", "-c", "alias.s=!sh", "s"][..],
        ] {
            assert!(
                find_dangerous_option("git", arguments).is_some(),
                "arguments should be rejected: {arguments:?}"
            );
        }
        assert_eq!(find_dangerous_option("/usr/bin/git", &["--", "-c"]), None);
        assert_eq!(find_dangerous_option("git", &["grep", "-c", "needle"]), None);
    }

    #[test]
    fn shell_detection_handles_clusters_values_and_operands() {
        let dangerous = find_dangerous_option("bash", &["-xco", "nounset", "printf unsafe"]);
        assert_eq!(dangerous.map(|option| option.index), Some(0));
        assert!(find_dangerous_option("sh", &["-o", "nounset", "-c", "true"]).is_some());
        assert!(find_dangerous_option("bash", &["--rcfile=/tmp/rc"]).is_some());
        assert_eq!(find_dangerous_option("sh", &["script.sh", "-c"]), None);
        assert_eq!(find_dangerous_option("sh", &["--", "-c"]), None);
        assert!(find_dangerous_option("cmd", &["/d", "/C", "dir"]).is_some());
        assert!(find_dangerous_option("pwsh", &["-NoProfile", "-Command", "Get-Date"]).is_some());
    }

    #[test]
    fn detects_program_execution_options_for_archive_and_search_tools() {
        for (executable, arguments) in [
            ("find", &[".", "-type", "f", "-exec", "sh", "-c", "true", ";"][..]),
            ("find", &[".", "-okdir", "rm", "{}", ";"][..]),
            ("tar", &["-xf", "archive.tar", "--checkpoint-action=exec=sh"][..]),
            ("tar", &["-xf", "archive.tar", "-I/tmp/program"][..]),
            ("make", &["--eval=$(shell id)", "all"][..]),
        ] {
            assert!(
                find_dangerous_option(executable, arguments).is_some(),
                "{executable} arguments should be rejected: {arguments:?}"
            );
        }
        assert_eq!(find_dangerous_option("find", &[".", "--", "-exec"]), None);
        assert_eq!(
            find_dangerous_option("tar", &["-xf", "archive.tar", "--", "--to-command=id"]),
            None
        );
        assert_eq!(find_dangerous_option("git", &["status", "--exec-path=/tmp"]), None);
    }

    #[test]
    fn validates_and_canonicalizes_working_directories() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::create_dir(workspace.root().join("src")).unwrap();
        assert_eq!(validate_working_directory(&workspace, "").unwrap(), workspace.root());
        assert_eq!(
            validate_working_directory(&workspace, "src/./nested/..").unwrap(),
            workspace.root().join("src")
        );
    }

    #[test]
    fn rejects_invalid_working_directories() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("file"), "contents").unwrap();
        assert!(validate_working_directory(&workspace, "missing").is_err());
        assert!(validate_working_directory(&workspace, "file").is_err());
        assert!(validate_working_directory(&workspace, "..").is_err());
        assert!(validate_working_directory(&workspace, temp.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validates_working_directory_symlink_targets() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::create_dir(workspace.root().join("real")).unwrap();
        symlink("real", workspace.root().join("inside")).unwrap();
        symlink(outside.path(), workspace.root().join("outside")).unwrap();
        assert_eq!(
            validate_working_directory(&workspace, "inside").unwrap(),
            workspace.root().join("real")
        );
        assert!(validate_working_directory(&workspace, "outside").is_err());
    }
}
