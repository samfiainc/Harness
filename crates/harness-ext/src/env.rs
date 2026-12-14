use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Environment variable naming the user directory, overriding `~/.harness`.
pub const HARNESS_HOME_VAR: &str = "HARNESS_HOME";
/// Directory under the home directory used when [`HARNESS_HOME_VAR`] is unset.
pub const DEFAULT_USER_DIR_NAME: &str = ".harness";

/// An explicit snapshot of environment variables.
///
/// Nothing in this crate reads the process environment on its own. Callers
/// pass an `ExtEnv` — usually [`ExtEnv::from_process`] in production and a
/// hand-built one in tests — which makes behaviour reproducible and keeps
/// hook subprocesses from inheriting variables by accident.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtEnv {
    vars: BTreeMap<String, String>,
}

impl ExtEnv {
    /// An empty environment.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot the current process environment, skipping variables that are
    /// not valid Unicode.
    #[must_use]
    pub fn from_process() -> Self {
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect()
    }

    /// Add or replace one variable.
    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// Variables in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.iter().map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// The user directory this environment selects: `$HARNESS_HOME` when set
    /// and non-empty, otherwise `$HOME/.harness` (`%USERPROFILE%` on Windows).
    #[must_use]
    pub fn user_dir(&self) -> Option<PathBuf> {
        let non_empty = |key| self.get(key).filter(|value| !value.is_empty());
        if let Some(explicit) = non_empty(HARNESS_HOME_VAR) {
            return Some(PathBuf::from(explicit));
        }
        let home = non_empty("HOME").or_else(|| non_empty("USERPROFILE"))?;
        Some(Path::new(home).join(DEFAULT_USER_DIR_NAME))
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for ExtEnv {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self { vars: iter.into_iter().map(|(key, value)| (key.into(), value.into())).collect() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_dir_prefers_harness_home_then_home() {
        assert_eq!(ExtEnv::new().user_dir(), None);
        let home = ExtEnv::new().with("HOME", "/home/a");
        assert_eq!(home.user_dir(), Some(PathBuf::from("/home/a/.harness")));
        let explicit = home.clone().with(HARNESS_HOME_VAR, "/cfg");
        assert_eq!(explicit.user_dir(), Some(PathBuf::from("/cfg")));
        assert_eq!(
            home.with(HARNESS_HOME_VAR, "").user_dir(),
            Some(PathBuf::from("/home/a/.harness"))
        );
        let windows = ExtEnv::new().with("USERPROFILE", "C:/Users/a");
        assert_eq!(windows.user_dir(), Some(PathBuf::from("C:/Users/a/.harness")));
    }

    #[test]
    fn variables_are_ordered_and_replaceable() {
        let env: ExtEnv = [("B", "2"), ("A", "1")].into_iter().collect();
        let env = env.with("B", "3");
        assert_eq!(env.iter().collect::<Vec<_>>(), [("A", "1"), ("B", "3")]);
        assert_eq!(env.get("C"), None);
        assert!(ExtEnv::from_process().iter().count() > 0);
    }
}
