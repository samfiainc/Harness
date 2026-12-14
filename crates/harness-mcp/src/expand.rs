//! `${VAR}` and `${VAR:-default}` expansion for configuration values.

use std::collections::BTreeMap;

use thiserror::Error;

/// A source of environment variables, injectable so configuration loading is deterministic.
pub trait EnvLookup {
    fn var(&self, name: &str) -> Option<String>;
}

impl<F> EnvLookup for F
where
    F: Fn(&str) -> Option<String>,
{
    fn var(&self, name: &str) -> Option<String> {
        self(name)
    }
}

impl EnvLookup for BTreeMap<String, String> {
    fn var(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}

/// Reads variables from the current process environment. Non-UTF-8 values are treated as unset.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// Why a configuration value could not be expanded.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ExpandError {
    #[error(
        "environment variable {0} is not set; export it or provide a default with ${{{0}:-value}}"
    )]
    Missing(String),
    #[error("unterminated `${{` reference; add the closing `}}` or write `$${{` for a literal")]
    Unterminated,
    #[error(
        "{0:?} is not a valid environment variable name (use letters, digits and `_`, not starting with a digit)"
    )]
    InvalidName(String),
}

/// Expand `${VAR}` and `${VAR:-default}` references in `input`.
///
/// * `${VAR}` fails when the variable is unset.
/// * `${VAR:-default}` uses `default` when the variable is unset or empty. The default is literal
///   text and may not contain `}`.
/// * `$${` produces a literal `${`. Any other `$` is copied unchanged.
pub fn expand_env(input: &str, env: &dyn EnvLookup) -> Result<String, ExpandError> {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(position) = rest.find('$') {
        output.push_str(&rest[..position]);
        let tail = &rest[position..];
        if let Some(after) = tail.strip_prefix("$${") {
            output.push_str("${");
            rest = after;
        } else if let Some(after) = tail.strip_prefix("${") {
            let end = after.find('}').ok_or(ExpandError::Unterminated)?;
            output.push_str(&resolve(&after[..end], env)?);
            rest = &after[end + 1..];
        } else {
            output.push('$');
            rest = &tail[1..];
        }
    }
    output.push_str(rest);
    Ok(output)
}

fn resolve(reference: &str, env: &dyn EnvLookup) -> Result<String, ExpandError> {
    let (name, default) = match reference.split_once(":-") {
        Some((name, default)) => (name, Some(default)),
        None => (reference, None),
    };
    if !valid_name(name) {
        return Err(ExpandError::InvalidName(name.to_owned()));
    }
    match (env.var(name), default) {
        (Some(value), Some(default)) if value.is_empty() => Ok(default.to_owned()),
        (Some(value), _) => Ok(value),
        (None, Some(default)) => Ok(default.to_owned()),
        (None, None) => Err(ExpandError::Missing(name.to_owned())),
    }
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(first) if first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("HOME".to_owned(), "/home/dev".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ])
    }

    #[test]
    fn expands_plain_and_defaulted_references() {
        let env = env();
        assert_eq!(expand_env("${HOME}/bin:${HOME}", &env).unwrap(), "/home/dev/bin:/home/dev");
        assert_eq!(expand_env("${PORT:-8080}", &env).unwrap(), "8080");
        assert_eq!(expand_env("${HOME:-/root}", &env).unwrap(), "/home/dev");
        assert_eq!(expand_env("[${EMPTY}]", &env).unwrap(), "[]");
        assert_eq!(expand_env("[${EMPTY:-fallback}]", &env).unwrap(), "[fallback]");
        assert_eq!(expand_env("${MISSING:-}", &env).unwrap(), "");
        assert_eq!(expand_env("${URL:-http://host:1/a-b}", &env).unwrap(), "http://host:1/a-b");
    }

    #[test]
    fn leaves_other_dollar_signs_alone_and_supports_escapes() {
        let env = env();
        assert_eq!(expand_env("cost: $5 $HOME $", &env).unwrap(), "cost: $5 $HOME $");
        assert_eq!(expand_env("$${HOME} and ${HOME}", &env).unwrap(), "${HOME} and /home/dev");
        assert_eq!(expand_env("héllo ${HOME} ✓", &env).unwrap(), "héllo /home/dev ✓");
    }

    #[test]
    fn reports_actionable_errors() {
        let env = env();
        assert_eq!(expand_env("${TOKEN}", &env), Err(ExpandError::Missing("TOKEN".into())));
        assert!(ExpandError::Missing("TOKEN".into()).to_string().contains("${TOKEN:-value}"));
        assert_eq!(expand_env("${HOME", &env), Err(ExpandError::Unterminated));
        assert_eq!(expand_env("${1BAD}", &env), Err(ExpandError::InvalidName("1BAD".into())));
        assert_eq!(expand_env("${}", &env), Err(ExpandError::InvalidName(String::new())));
        assert_eq!(expand_env("${A B}", &env), Err(ExpandError::InvalidName("A B".into())));
    }

    #[test]
    fn closures_can_supply_variables() {
        let lookup = |name: &str| (name == "X").then(|| "1".to_owned());
        assert_eq!(expand_env("${X}${Y:-2}", &lookup).unwrap(), "12");
    }
}
