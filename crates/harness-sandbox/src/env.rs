//! Environment passthrough rules for sandboxed commands.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::PolicyError;

/// Variables inherited under [`EnvInherit::Core`].
///
/// Patterns use the same syntax as [`EnvPolicy::include`].
pub const CORE_ENV_VARS: &[&str] =
    &["HOME", "LANG", "LC_*", "LOGNAME", "PATH", "SHELL", "TERM", "TMPDIR", "TZ", "USER"];

/// Patterns removed from the inherited environment when [`EnvPolicy::scrub_secrets`] is set.
pub const SECRET_ENV_PATTERNS: &[&str] =
    &["*KEY*", "*SECRET*", "*TOKEN*", "*PASSWORD*", "*PASSWD*", "*CREDENTIAL*"];

/// Which part of the parent environment a sandboxed command starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvInherit {
    /// Every parent variable.
    All,
    /// Only [`CORE_ENV_VARS`].
    #[default]
    Core,
    /// Nothing.
    None,
}

/// Rules deciding which environment variables reach a sandboxed command.
///
/// Resolution order, later steps winning:
///
/// 1. start from the parent environment filtered by [`inherit`](Self::inherit);
/// 2. drop variables matching [`SECRET_ENV_PATTERNS`] when
///    [`scrub_secrets`](Self::scrub_secrets) is set;
/// 3. add parent variables matching [`include`](Self::include) (an explicit opt-in, so it
///    overrides secret scrubbing);
/// 4. drop variables matching [`exclude`](Self::exclude);
/// 5. apply [`set`](Self::set).
///
/// Patterns are case-insensitive and support `*` as a wildcard for any run of characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvPolicy {
    /// Baseline inherited from the parent process.
    pub inherit: EnvInherit,
    /// Parent variables passed through in addition to the baseline.
    pub include: Vec<String>,
    /// Variables always removed.
    pub exclude: Vec<String>,
    /// Variables set to fixed values.
    pub set: BTreeMap<String, String>,
    /// Remove inherited variables whose names look like credentials.
    pub scrub_secrets: bool,
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            inherit: EnvInherit::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            set: BTreeMap::new(),
            scrub_secrets: true,
        }
    }
}

impl EnvPolicy {
    /// Inherit the whole parent environment, still scrubbing secret-looking names.
    #[must_use]
    pub fn inherit_all() -> Self {
        Self { inherit: EnvInherit::All, ..Self::default() }
    }

    /// Start from an empty environment.
    #[must_use]
    pub fn empty() -> Self {
        Self { inherit: EnvInherit::None, ..Self::default() }
    }

    /// Check names and patterns for characters that cannot appear in an environment.
    pub fn validate(&self) -> Result<(), PolicyError> {
        for pattern in self.include.iter().chain(&self.exclude) {
            if !valid_name(pattern) {
                return Err(PolicyError::InvalidEnvName(pattern.clone()));
            }
        }
        for (name, value) in &self.set {
            if !valid_name(name) || name.contains('*') {
                return Err(PolicyError::InvalidEnvName(name.clone()));
            }
            if value.contains('\0') {
                return Err(PolicyError::InvalidEnvValue(name.clone()));
            }
        }
        Ok(())
    }

    /// Compute the environment for a sandboxed command from `parent`.
    #[must_use]
    pub fn resolve<I>(&self, parent: I) -> BTreeMap<String, String>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut resolved = BTreeMap::new();
        for (name, value) in parent {
            let baseline = match self.inherit {
                EnvInherit::All => true,
                EnvInherit::Core => matches_any(CORE_ENV_VARS, &name),
                EnvInherit::None => false,
            };
            let scrubbed = self.scrub_secrets && matches_any(SECRET_ENV_PATTERNS, &name);
            let included = matches_any(&self.include, &name);
            let excluded = matches_any(&self.exclude, &name);
            if ((baseline && !scrubbed) || included) && !excluded {
                resolved.insert(name, value);
            }
        }
        resolved.extend(self.set.iter().map(|(name, value)| (name.clone(), value.clone())));
        resolved
    }

    /// Resolve against the current process environment, skipping non-UTF-8 entries.
    #[must_use]
    pub fn resolve_from_process(&self) -> BTreeMap<String, String> {
        self.resolve(std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }))
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

fn matches_any<S: AsRef<str>>(patterns: &[S], name: &str) -> bool {
    patterns.iter().any(|pattern| glob_matches(pattern.as_ref(), name))
}

/// Case-insensitive match where `*` matches any (possibly empty) run of characters.
pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().flat_map(char::to_uppercase).collect();
    let text: Vec<char> = text.chars().flat_map(char::to_uppercase).collect();
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            backtrack = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star, matched)) = backtrack {
            backtrack = Some((star, matched + 1));
            p = star + 1;
            t = matched + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> Vec<(String, String)> {
        [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
            ("LC_ALL", "C"),
            ("EDITOR", "vi"),
            ("API_TOKEN", "t"),
            ("aws_secret_access_key", "s"),
            ("CARGO_HOME", "/c"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }

    fn names(env: &BTreeMap<String, String>) -> Vec<&str> {
        env.keys().map(String::as_str).collect()
    }

    #[test]
    fn glob_handles_wildcards_and_case() {
        assert!(glob_matches("*", ""));
        assert!(glob_matches("*KEY*", "my_key_1"));
        assert!(glob_matches("LC_*", "LC_ALL"));
        assert!(glob_matches("a*b*c", "aXXbYYc"));
        assert!(glob_matches("a*b*c", "abbc"));
        assert!(!glob_matches("a*b*c", "aXXbYY"));
        assert!(!glob_matches("PATH", "PATHS"));
        assert!(!glob_matches("", "x"));
        assert!(glob_matches("", ""));
        assert!(glob_matches("a**", "a"));
    }

    #[test]
    fn core_inherits_only_core_variables() {
        let env = EnvPolicy::default().resolve(parent());
        assert_eq!(names(&env), ["HOME", "LC_ALL", "PATH"]);
    }

    #[test]
    fn all_inherits_everything_except_secrets() {
        let env = EnvPolicy::inherit_all().resolve(parent());
        assert_eq!(names(&env), ["CARGO_HOME", "EDITOR", "HOME", "LC_ALL", "PATH"]);
    }

    #[test]
    fn scrubbing_can_be_disabled() {
        let policy = EnvPolicy { scrub_secrets: false, ..EnvPolicy::inherit_all() };
        let env = policy.resolve(parent());
        assert!(env.contains_key("API_TOKEN"));
        assert!(env.contains_key("aws_secret_access_key"));
    }

    #[test]
    fn include_overrides_scrubbing_and_baseline() {
        let policy =
            EnvPolicy { include: vec!["api_token".into(), "CARGO_*".into()], ..EnvPolicy::empty() };
        let env = policy.resolve(parent());
        assert_eq!(names(&env), ["API_TOKEN", "CARGO_HOME"]);
    }

    #[test]
    fn exclude_beats_include_and_set_beats_everything() {
        let policy = EnvPolicy {
            include: vec!["EDITOR".into()],
            exclude: vec!["EDITOR".into(), "HOME".into()],
            set: BTreeMap::from([("HOME".to_owned(), "/sandbox".to_owned())]),
            ..EnvPolicy::default()
        };
        let env = policy.resolve(parent());
        assert!(!env.contains_key("EDITOR"));
        assert_eq!(env["HOME"], "/sandbox");
    }

    #[test]
    fn validation_rejects_malformed_names() {
        let bad_pattern = EnvPolicy { include: vec!["A=B".into()], ..EnvPolicy::default() };
        assert_eq!(bad_pattern.validate(), Err(PolicyError::InvalidEnvName("A=B".into())));
        let empty = EnvPolicy { exclude: vec![String::new()], ..EnvPolicy::default() };
        assert!(empty.validate().is_err());
        let wildcard_set = EnvPolicy {
            set: BTreeMap::from([("A*".to_owned(), "1".to_owned())]),
            ..EnvPolicy::default()
        };
        assert!(wildcard_set.validate().is_err());
        let nul = EnvPolicy {
            set: BTreeMap::from([("A".to_owned(), "x\0y".to_owned())]),
            ..EnvPolicy::default()
        };
        assert_eq!(nul.validate(), Err(PolicyError::InvalidEnvValue("A".into())));
        assert_eq!(EnvPolicy::default().validate(), Ok(()));
    }
}
