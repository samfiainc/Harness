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

    /// Converts this configuration into an incremental redactor.
    pub fn streaming(self) -> StreamingSecretRedactor {
        StreamingSecretRedactor { redactor: self, pending: String::new() }
    }

    fn stable_prefix_len(&self, text: &str) -> usize {
        let mut retain_from = text.len();
        let patterns = patterns();
        for pattern in
            [&patterns.partial_api_key, &patterns.partial_bearer, &patterns.partial_assignment]
        {
            if let Some(found) = pattern.find(text) {
                retain_from = retain_from.min(found.start());
            }
        }
        if let Some(start) = partial_cookie_line_start(text) {
            retain_from = retain_from.min(start);
        }
        if let Some(start) = literal_prefix_start(text, CASE_SENSITIVE_MARKERS, false) {
            retain_from = retain_from.min(start);
        }
        if let Some(start) = literal_prefix_start(text, CASE_INSENSITIVE_MARKERS, true) {
            retain_from = retain_from.min(start);
        }
        if let Some(start) = literal_prefix_start(text, &self.exact_secrets, false) {
            retain_from = retain_from.min(start);
        }
        retain_from
    }
}

/// Incrementally redacts text without leaking credentials split between chunks.
///
/// Concatenating the return values from [`push`](Self::push) and [`finish`](Self::finish)
/// produces the same output as [`SecretRedactor::redact`]. An incomplete token or cookie
/// header is buffered until enough input arrives to classify it.
#[derive(Default)]
pub struct StreamingSecretRedactor {
    redactor: SecretRedactor,
    pending: String,
}

impl StreamingSecretRedactor {
    /// Creates an incremental redactor with additional literal secrets.
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        SecretRedactor::new(secrets).streaming()
    }

    /// Redacts and returns the stable portion of the stream after adding `chunk`.
    pub fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        let stable = self.redactor.stable_prefix_len(&self.pending);
        if stable == 0 {
            return String::new();
        }
        let pending = self.pending.split_off(stable);
        let output = self.redactor.redact(&self.pending);
        self.pending = pending;
        output
    }

    /// Redacts and returns all remaining buffered input.
    pub fn finish(self) -> String {
        self.redactor.redact(&self.pending)
    }
}

impl fmt::Debug for StreamingSecretRedactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamingSecretRedactor")
            .field("redactor", &self.redactor)
            .field("buffered_bytes", &self.pending.len())
            .finish_non_exhaustive()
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

const CASE_SENSITIVE_MARKERS: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxa-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "AIza",
    "AKIA",
    "ASIA",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "npm_",
    "hf_",
    "eyJ",
];
const CASE_INSENSITIVE_MARKERS: &[&str] = &[
    "bearer",
    "api_key",
    "apikey",
    "api-key",
    "access_token",
    "accesstoken",
    "access-token",
    "auth_token",
    "authtoken",
    "auth-token",
    "client_secret",
    "clientsecret",
    "client-secret",
    "secret_key",
    "secretkey",
    "secret-key",
];

struct Patterns {
    api_key: Regex,
    bearer: Regex,
    assignment: Regex,
    cookie_line: Regex,
    partial_api_key: Regex,
    partial_bearer: Regex,
    partial_assignment: Regex,
    cookie_start: Regex,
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
        partial_api_key: Regex::new(
            r#"(?x)\b(?:
                sk-(?:proj-|svcacct-|ant-)?[A-Za-z0-9_-]*
                |gh[pousr]_[A-Za-z0-9_]*
                |github_pat_[A-Za-z0-9_]*
                |xox[baprs]-[A-Za-z0-9-]*
                |AIza[A-Za-z0-9_-]*
                |(?:AKIA|ASIA)[A-Z0-9]*
                |(?:sk|rk)_(?:live|test)_[A-Za-z0-9]*
                |npm_[A-Za-z0-9]*
                |hf_[A-Za-z0-9]*
                |eyJ[A-Za-z0-9_-]*(?:\.[A-Za-z0-9_-]*){0,2}
            )$"#,
        )
        .expect("valid partial API key pattern"),
        partial_bearer: Regex::new(
            r"(?i)\bBearer(?:[\t ]+(?:[A-Za-z0-9][A-Za-z0-9._~+/=-]*)?)?$",
        )
        .expect("valid partial bearer pattern"),
        partial_assignment: Regex::new(
            r#"(?i)\b(?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|secret[_-]?key)["']?[\t ]*(?:(?::|=)[\t ]*["']?[A-Za-z0-9._~+/=-]*)?$"#,
        )
        .expect("valid partial assignment pattern"),
        cookie_start: Regex::new(r"(?i)^[\t ]*(?:set-)?cookie[\t ]*:")
            .expect("valid cookie start pattern"),
    })
}

fn partial_cookie_line_start(text: &str) -> Option<usize> {
    let line_start = text.rfind('\n').map_or(0, |newline| newline + 1);
    let line = &text[line_start..];
    if patterns().cookie_start.is_match(line) {
        return Some(line_start);
    }

    let trimmed = line.trim_start_matches(['\t', ' ']);
    if trimmed.is_empty() {
        return None;
    }
    let lowercase = trimmed.to_ascii_lowercase();
    for name in ["cookie", "set-cookie"] {
        if name.starts_with(&lowercase) {
            return Some(line_start);
        }
        if lowercase.strip_prefix(name).is_some_and(|remainder| {
            remainder.chars().all(|character| matches!(character, '\t' | ' '))
        }) {
            return Some(line_start);
        }
    }
    None
}

fn literal_prefix_start<S>(text: &str, literals: &[S], ignore_ascii_case: bool) -> Option<usize>
where
    S: AsRef<str>,
{
    let max_length = literals.iter().map(|literal| literal.as_ref().len()).max()?;
    let mut earliest = None;
    for (start, _) in text.char_indices().rev() {
        if text.len() - start > max_length {
            break;
        }
        let suffix = &text[start..];
        for literal in literals {
            let literal = literal.as_ref();
            if suffix.len() > literal.len() {
                continue;
            }
            let Some(prefix) = literal.get(..suffix.len()) else {
                continue;
            };
            if if ignore_ascii_case {
                prefix.eq_ignore_ascii_case(suffix)
            } else {
                prefix == suffix
            } {
                earliest = Some(start);
            }
        }
    }
    earliest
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

    #[test]
    fn streaming_matches_one_shot_at_every_two_chunk_boundary() {
        let input = concat!(
            "ordinary text\n",
            "api_key = \"abcdefghijklmnopqrstuvwxyz123456\"\n",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456\r\n",
            "Cookie: session=abc; theme=light\n",
            "Set-Cookie: session=abc; Path=/; HttpOnly\n",
            "OpenAI: sk-proj-abcdefghijklmnopqrstuvwxyz123456\n",
            "exact=literal-雪; again literal-雪\n",
        );
        let expected = SecretRedactor::new(["literal-雪"]).redact(input);
        for split in
            input.char_indices().map(|(index, _)| index).chain(std::iter::once(input.len()))
        {
            let mut stream = StreamingSecretRedactor::new(["literal-雪"]);
            let mut actual = stream.push(&input[..split]);
            actual.push_str(&stream.push(&input[split..]));
            actual.push_str(&stream.finish());
            assert_eq!(actual, expected, "split at byte {split}");
        }
    }

    #[test]
    fn streaming_matches_one_shot_with_single_character_chunks() {
        let input = concat!(
            "Bearer abcdefghijklmnopqrstuvwxyz123456\n",
            "Cookie: session=abc; theme=light\n",
            "github_pat_abcdefghijklmnopqrstuvwxyz1234567890\n",
            "literal-雪 and api_key=abcdefghijklmnopqrstuvwxyz123456",
        );
        let expected = SecretRedactor::new(["literal-雪"]).redact(input);
        let mut stream = StreamingSecretRedactor::new(["literal-雪"]);
        let mut actual = String::new();
        for character in input.chars() {
            let mut encoded = [0; 4];
            actual.push_str(&stream.push(character.encode_utf8(&mut encoded)));
        }
        actual.push_str(&stream.finish());
        assert_eq!(actual, expected);
    }

    #[test]
    fn streaming_holds_unfinished_cookie_headers_until_newline() {
        let mut stream = StreamingSecretRedactor::default();
        assert_eq!(stream.push("Cookie: session=abc"), "");
        assert_eq!(
            stream.push("; theme=light\nnext "),
            format!("Cookie: session={REDACTED}; theme={REDACTED}\nnext ")
        );
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn finish_redacts_a_token_at_end_of_input() {
        let mut stream = StreamingSecretRedactor::default();
        assert_eq!(stream.push("Bearer abcdefghijklmnopqrstuvwxyz123456"), "");
        assert_eq!(stream.finish(), format!("Bearer {REDACTED}"));
    }

    #[test]
    fn stable_plain_text_is_not_buffered() {
        let mut stream = StreamingSecretRedactor::default();
        assert_eq!(
            stream.push("ordinary text with no credentials "),
            "ordinary text with no credentials "
        );
        assert_eq!(stream.push(""), "");
        let debug = format!("{stream:?}");
        assert!(debug.contains("buffered_bytes: 0"));
        assert_eq!(stream.finish(), "");
    }
}
