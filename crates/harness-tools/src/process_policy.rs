//! Side-effect-free policy checks for direct process execution.
//!
//! These helpers do not provide an operating-system sandbox. In particular, an allow-listed
//! executable retains the user's permissions and may itself interpret code or spawn children.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    path::Path,
};

use thiserror::Error;

/// An executable or environment policy violation.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ProcessPolicyError {
    #[error("executable must not be empty")]
    EmptyExecutable,
    #[error("executable is not on the allow list: {0}")]
    ExecutableNotAllowed(String),
    #[error("executable is explicitly denied: {0}")]
    ExecutableDenied(String),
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
}
