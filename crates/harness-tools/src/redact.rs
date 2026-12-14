use std::{fmt, ops::Range, sync::OnceLock};

use regex::Regex;

/// Replacement text used for every redacted value.
pub const REDACTED: &str = "[REDACTED]";

/// Redacts common credentials and configured literal secrets from text.
///
/// Built-in matching is deliberately restricted to distinctive credential formats and
/// explicit contexts such as `Authorization: Bearer`, API-key assignments, and cookie
/// headers. Configured secrets are matched literally, including across repeated uses.
#[derive(Default)]
pub struct SecretRedactor {
    exact_secrets: Vec<String>,
}

impl SecretRedactor {
    /// Creates a redactor with additional literal secrets. Empty secrets are ignored.
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut exact_secrets = secrets
            .into_iter()
            .map(Into::into)
            .filter(|secret| !secret.is_empty())
            .collect::<Vec<_>>();
        exact_secrets.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });
        exact_secrets.dedup();
        Self { exact_secrets }
    }

    /// Redacts all recognized secrets in `text`.
    pub fn redact(&self, text: &str) -> String {
        let mut spans = Vec::new();
        for secret in &self.exact_secrets {
            spans.extend(
                text.match_indices(secret).map(|(start, matched)| start..start + matched.len()),
            );
        }
        for found in patterns().api_key.find_iter(text) {
            spans.push(found.range());
        }
        for captures in patterns().bearer.captures_iter(text) {
            spans.push(captures.get(1).expect("bearer token capture").range());
        }
        for captures in patterns().assignment.captures_iter(text) {
            spans.push(captures.get(1).expect("assigned secret capture").range());
        }
        for captures in patterns().cookie_line.captures_iter(text) {
            let values = captures.get(4).expect("cookie values capture");
            let is_set_cookie = captures.get(2).is_some();
            spans.extend(
                cookie_value_spans(values.as_str(), is_set_cookie)
                    .into_iter()
                    .map(|span| values.start() + span.start..values.start() + span.end),
            );
        }
        replace_spans(text, spans)
    }
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretRedactor")
            .field("exact_secret_count", &self.exact_secrets.len())
            .finish_non_exhaustive()
    }
}

struct Patterns {
    api_key: Regex,
    bearer: Regex,
    assignment: Regex,
    cookie_line: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| Patterns {
        api_key: Regex::new(
            r#"(?x)\b(?:
                sk-(?:proj-|svcacct-|ant-)?[A-Za-z0-9_-]{16,}
                |gh[pousr]_[A-Za-z0-9]{20,}
                |github_pat_[A-Za-z0-9_]{20,}
                |xox[baprs]-[A-Za-z0-9-]{10,}
                |AIza[A-Za-z0-9_-]{20,}
                |(?:AKIA|ASIA)[A-Z0-9]{16}\b
                |(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}
                |npm_[A-Za-z0-9]{20,}
                |hf_[A-Za-z0-9]{20,}
                |eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}
            )"#,
        )
        .expect("valid API key redaction pattern"),
        bearer: Regex::new(
            r"(?i)\bBearer[\t ]+([A-Za-z0-9][A-Za-z0-9._~+/=-]{15,})",
        )
        .expect("valid bearer redaction pattern"),
        assignment: Regex::new(
            r#"(?i)\b(?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|secret[_-]?key)["']?[\t ]*[:=][\t ]*["']?([A-Za-z0-9][A-Za-z0-9._~+/=-]{15,})"#,
        )
        .expect("valid assignment redaction pattern"),
        cookie_line: Regex::new(
            r"(?im)^([\t ]*)(set-)?cookie([\t ]*:[\t ]*)([^\r\n]*)",
        )
        .expect("valid cookie redaction pattern"),
    })
}

fn cookie_value_spans(values: &str, is_set_cookie: bool) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut segment_start = 0;
    for segment in values.split(';').take(if is_set_cookie { 1 } else { usize::MAX }) {
        if let Some(equals) = segment.find('=') {
            let value = &segment[equals + 1..];
            let leading = value.len() - value.trim_start_matches(['\t', ' ']).len();
            let value = value.trim_matches(['\t', ' ']);
            if !value.is_empty() {
                let start = segment_start + equals + 1 + leading;
                spans.push(start..start + value.len());
            }
        }
        segment_start += segment.len() + 1;
    }
    spans
}

fn replace_spans(text: &str, mut spans: Vec<Range<usize>>) -> String {
    if spans.is_empty() {
        return text.to_owned();
    }
    spans.sort_unstable_by(|left, right| {
        left.start.cmp(&right.start).then_with(|| right.end.cmp(&left.end))
    });
    let mut merged = Vec::<Range<usize>>::with_capacity(spans.len());
    for span in spans {
        if let Some(previous) = merged.last_mut()
            && span.start <= previous.end
        {
            previous.end = previous.end.max(span.end);
            continue;
        }
        merged.push(span);
    }

    let mut output = String::with_capacity(text.len());
    let mut copied_until = 0;
    for span in merged {
        output.push_str(&text[copied_until..span.start]);
        output.push_str(REDACTED);
        copied_until = span.end;
    }
    output.push_str(&text[copied_until..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_distinctive_api_key_formats() {
        let secrets = [
            "sk-proj-abcdefghijklmnopqrstuvwxyz123456",
            "sk-ant-abcdefghijklmnopqrstuvwxyz123456",
            "ghp_abcdefghijklmnopqrstuvwxyz1234567890",
            "github_pat_abcdefghijklmnopqrstuvwxyz1234567890",
            concat!("xoxb-", "123456789012-abcdefghijklmnopqrstuvwx"),
            "AIzaabcdefghijklmnopqrstuvwxyz123456789",
            "AKIAABCDEFGHIJKLMNOP",
            concat!("rk_test_", "abcdefghijklmnopqrstuvwx"),
            "npm_abcdefghijklmnopqrstuvwxyz1234567890",
            "hf_abcdefghijklmnopqrstuvwxyz1234567890",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c",
        ];
        for secret in secrets {
            let input = format!("before {secret} after");
            let output = SecretRedactor::default().redact(&input);
            assert_eq!(output, format!("before {REDACTED} after"), "input: {input}");
        }
    }

    #[test]
    fn redacts_bearer_tokens_and_credential_assignments() {
        let redactor = SecretRedactor::default();
        assert_eq!(
            redactor.redact("Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456"),
            format!("Authorization: Bearer {REDACTED}")
        );
        assert_eq!(
            redactor.redact(r#"{"api_key":"abcdefghijklmnopqrstuvwxyz123456"}"#),
            format!(r#"{{"api_key":"{REDACTED}"}}"#)
        );
        assert_eq!(
            redactor.redact("client-secret = 'abcdefghijklmnopqrstuvwxyz123456'"),
            format!("client-secret = '{REDACTED}'")
        );
    }

    #[test]
    fn redacts_cookie_values_but_preserves_names_and_attributes() {
        let redactor = SecretRedactor::default();
        assert_eq!(
            redactor.redact("Cookie: session=abc; theme=light; empty="),
            format!("Cookie: session={REDACTED}; theme={REDACTED}; empty=")
        );
        assert_eq!(
            redactor.redact(
                "Set-Cookie: session=abc; Path=/; Expires=Wed, 21 Oct 2036 07:28:00 GMT; HttpOnly"
            ),
            format!(
                "Set-Cookie: session={REDACTED}; Path=/; Expires=Wed, 21 Oct 2036 07:28:00 GMT; HttpOnly"
            )
        );
    }

    #[test]
    fn configured_secrets_are_literal_and_longest_match_wins() {
        let redactor = SecretRedactor::new(["", "a.b", "a.bc", "雪だるま"]);
        assert_eq!(
            redactor.redact("a.bc a.b a+b 雪だるま"),
            format!("{REDACTED} {REDACTED} a+b {REDACTED}")
        );
    }

    #[test]
    fn leaves_short_values_and_ordinary_prose_alone() {
        let input = "api_key=short; Bearer too-short; ask-sk-not-a-key; AKIA123; cookie recipes";
        assert_eq!(SecretRedactor::default().redact(input), input);
    }

    #[test]
    fn overlapping_matches_do_not_leak_secret_fragments() {
        let redactor = SecretRedactor::new(["abcdefghijklmnopqrstuvwxyz"]);
        let output = redactor.redact("api_key=abcdefghijklmnopqrstuvwxyz123456");
        assert_eq!(output, format!("api_key={REDACTED}"));
        assert!(!output.contains("abcdefghijklmnopqrstuvwxyz"));
    }

    #[test]
    fn debug_output_does_not_expose_configured_secrets() {
        let redactor = SecretRedactor::new(["very-private-value"]);
        let debug = format!("{redactor:?}");
        assert!(!debug.contains("very-private-value"));
        assert!(debug.contains("exact_secret_count: 1"));
    }
}
