//! Fast, allocation-free token estimation and per-model calibration.
//!
//! Exact tokenisers are model specific, slow, and unavailable offline for most
//! providers. The estimator here makes one pass over the UTF-8 bytes of a
//! string, counts a handful of character-class features (word pieces, digit
//! groups, punctuation runs, indentation, CJK characters, …) and weighs them
//! with a table calibrated separately for prose, code, JSON and CJK text.
//!
//! The estimate is deliberately a little conservative (it over- rather than
//! under-counts on dense punctuation) because the cost of an over-estimate is
//! an early compaction while the cost of an under-estimate is a failed request.
//! [`TokenLedger`] then closes the remaining gap by learning the ratio between
//! what a provider actually billed and what was estimated.

use harness_core::{ContentPart, Message, ToolSpec, Usage};
use serde_json::Value;

/// Fixed cost charged for every image part, independent of its encoded size.
///
/// Providers bill images by pixel area rather than by payload bytes; this is
/// the upper end of what a full-resolution screenshot costs on current models.
pub const IMAGE_TOKENS: u64 = 1_600;

/// Framing overhead charged per message (role markers and separators).
pub const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// Framing overhead charged per tool call in an assistant message.
const TOOL_CALL_OVERHEAD_TOKENS: u64 = 8;

/// Cost of a tool-call correlation identifier.
const TOOL_CALL_ID_TOKENS: u64 = 6;

/// Framing overhead charged per tool definition.
const TOOL_SPEC_OVERHEAD_TOKENS: u64 = 12;

/// Estimates are accumulated in eighths of a token.
const UNIT: u64 = 8;

/// The broad category of a piece of text, used to select estimator weights.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ContentKind {
    /// Natural-language text in a space-delimited script.
    Prose,
    /// Source code, diffs, shell output and other punctuation-dense text.
    Code,
    /// A JSON document.
    Json,
    /// Text dominated by Chinese, Japanese or Korean characters.
    Cjk,
}

/// Per-feature costs, in eighths of a token.
struct Weights {
    word_piece: u64,
    digit_group: u64,
    punct_first: u64,
    punct_follow: u64,
    punct_repeat: u64,
    newline_run: u64,
    indent_run: u64,
    cjk: u64,
    symbol: u64,
    astral: u64,
}

impl ContentKind {
    const fn weights(self) -> Weights {
        match self {
            Self::Prose => Weights {
                word_piece: 8,
                digit_group: 8,
                punct_first: 8,
                punct_follow: 3,
                punct_repeat: 1,
                newline_run: 8,
                indent_run: 6,
                cjk: 12,
                symbol: 8,
                astral: 16,
            },
            // Identifiers are rarer than dictionary words and split into more
            // pieces; operators frequently merge (`->`, `::`, `);`).
            Self::Code => Weights {
                word_piece: 9,
                digit_group: 8,
                punct_first: 8,
                punct_follow: 3,
                punct_repeat: 1,
                newline_run: 8,
                indent_run: 6,
                cjk: 12,
                symbol: 8,
                astral: 16,
            },
            // JSON structure merges aggressively (`":"`, `"},{"`, `",`).
            Self::Json => Weights {
                word_piece: 9,
                digit_group: 8,
                punct_first: 7,
                punct_follow: 2,
                punct_repeat: 1,
                newline_run: 8,
                indent_run: 4,
                cjk: 12,
                symbol: 8,
                astral: 16,
            },
            // In CJK-dominant text most characters are common and cheaper.
            Self::Cjk => Weights {
                word_piece: 8,
                digit_group: 8,
                punct_first: 8,
                punct_follow: 3,
                punct_repeat: 1,
                newline_run: 8,
                indent_run: 6,
                cjk: 11,
                symbol: 8,
                astral: 16,
            },
        }
    }
}

/// Character-class features of a string, gathered in a single pass.
#[derive(Clone, Copy, Debug, Default)]
struct TextStats {
    word_pieces: u64,
    digit_groups: u64,
    punct_first: u64,
    punct_follow: u64,
    punct_repeat: u64,
    newline_runs: u64,
    indent_runs: u64,
    cjk: u64,
    symbols: u64,
    astral: u64,
    quotes: u64,
    first_significant: u8,
    last_significant: u8,
}

#[derive(Clone, Copy)]
enum Run {
    None,
    Word { len: u64, last_upper: bool },
    Digits(u64),
    Spaces(u64),
    Newlines(u64),
    Punct(u8),
}

impl TextStats {
    fn scan(text: &str) -> Self {
        let mut stats = Self::default();
        let mut run = Run::None;
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            index += 1;
            match byte {
                b'a'..=b'z' => {
                    run = match run {
                        Run::Word { len, .. } => Run::Word { len: len + 1, last_upper: false },
                        other => {
                            stats.flush(other);
                            Run::Word { len: 1, last_upper: false }
                        }
                    };
                    stats.mark(byte);
                }
                b'A'..=b'Z' => {
                    run = match run {
                        // `HTTPServer` stays together; `camelCase` splits.
                        Run::Word { len, last_upper: true } => {
                            Run::Word { len: len + 1, last_upper: true }
                        }
                        other => {
                            stats.flush(other);
                            Run::Word { len: 1, last_upper: true }
                        }
                    };
                    stats.mark(byte);
                }
                b'0'..=b'9' => {
                    run = match run {
                        Run::Digits(len) => Run::Digits(len + 1),
                        other => {
                            stats.flush(other);
                            Run::Digits(1)
                        }
                    };
                    stats.mark(byte);
                }
                b' ' | b'\t' => {
                    // A tab is its own token; model it as a short indent run.
                    let width = if byte == b'\t' { 2 } else { 1 };
                    run = match run {
                        Run::Spaces(len) => Run::Spaces(len + width),
                        other => {
                            stats.flush(other);
                            Run::Spaces(width)
                        }
                    };
                }
                b'\n' => {
                    run = match run {
                        Run::Newlines(len) => Run::Newlines(len + 1),
                        other => {
                            stats.flush(other);
                            Run::Newlines(1)
                        }
                    };
                }
                // Carriage returns and other control bytes merge with their
                // neighbours and cost nothing on their own.
                0x00..=0x1F | 0x7F => {}
                0x21..=0x7E => {
                    match run {
                        Run::Punct(previous) if previous == byte => stats.punct_repeat += 1,
                        Run::Punct(_) => stats.punct_follow += 1,
                        other => {
                            stats.flush(other);
                            stats.punct_first += 1;
                        }
                    }
                    if byte == b'"' {
                        stats.quotes += 1;
                    }
                    run = Run::Punct(byte);
                    stats.mark(byte);
                }
                // UTF-8 continuation bytes belong to a lead byte handled below.
                0x80..=0xBF => {}
                // Two-byte sequences: Latin supplements, Greek, Cyrillic, … —
                // letters that extend a word but cost about twice an ASCII one.
                0xC0..=0xDF => {
                    run = match run {
                        Run::Word { len, .. } => Run::Word { len: len + 2, last_upper: false },
                        other => {
                            stats.flush(other);
                            Run::Word { len: 2, last_upper: false }
                        }
                    };
                    stats.mark(byte);
                }
                0xE0..=0xEF => {
                    stats.flush(run);
                    run = Run::None;
                    let next = bytes.get(index).copied().unwrap_or(0);
                    let is_cjk = match byte {
                        // U+3000–U+9FFF: kana, CJK punctuation and ideographs.
                        // U+A000–U+D7FF: Yi and Hangul syllables.
                        0xE3..=0xED => true,
                        // U+F900–U+FAFF compatibility ideographs and
                        // U+FF00–U+FFEF full-width forms.
                        0xEF => matches!(next, 0xA4..=0xAB | 0xBC..=0xBF),
                        // U+2E80–U+2FFF: CJK radicals.
                        0xE2 => next >= 0xBA,
                        _ => false,
                    };
                    if is_cjk {
                        stats.cjk += 1;
                    } else {
                        stats.symbols += 1;
                    }
                    stats.mark(byte);
                }
                // Four-byte sequences: emoji and rare ideographs.
                0xF0..=0xFF => {
                    stats.flush(run);
                    run = Run::None;
                    stats.astral += 1;
                    stats.mark(byte);
                }
            }
        }
        stats.flush(run);
        stats
    }

    fn mark(&mut self, byte: u8) {
        if self.first_significant == 0 {
            self.first_significant = byte;
        }
        self.last_significant = byte;
    }

    fn flush(&mut self, run: Run) {
        match run {
            Run::None | Run::Punct(_) => {}
            // Common words are a single token; long ones split roughly every
            // seven letters.
            Run::Word { len, .. } => self.word_pieces += 1 + (len - 1) / 7,
            Run::Digits(len) => self.digit_groups += len.div_ceil(3),
            // A single space is absorbed into the following word piece.
            Run::Spaces(len) => {
                if len >= 2 {
                    self.indent_runs += 1 + (len - 1) / 16;
                }
            }
            Run::Newlines(len) => self.newline_runs += len.div_ceil(2),
        }
    }

    fn kind(&self) -> ContentKind {
        let lexical = self.word_pieces + self.digit_groups;
        if self.cjk > 0 && self.cjk * 2 >= lexical {
            return ContentKind::Cjk;
        }
        let bracketed =
            matches!((self.first_significant, self.last_significant), (b'{', b'}') | (b'[', b']'));
        if bracketed && (self.quotes >= 2 || self.word_pieces == 0) {
            return ContentKind::Json;
        }
        // Very short strings carry too little signal to call them code.
        let punctuation = self.punct_first + self.punct_follow;
        if punctuation >= 6 && punctuation * 3 >= self.word_pieces * 2 {
            return ContentKind::Code;
        }
        ContentKind::Prose
    }

    fn units(&self) -> u64 {
        let weights = self.kind().weights();
        self.word_pieces * weights.word_piece
            + self.digit_groups * weights.digit_group
            + self.punct_first * weights.punct_first
            + self.punct_follow * weights.punct_follow
            + self.punct_repeat * weights.punct_repeat
            + self.newline_runs * weights.newline_run
            + self.indent_runs * weights.indent_run
            + self.cjk * weights.cjk
            + self.symbols * weights.symbol
            + self.astral * weights.astral
    }
}

/// Classifies `text` into the [`ContentKind`] whose weights the estimator uses.
#[must_use]
pub fn classify_text(text: &str) -> ContentKind {
    TextStats::scan(text).kind()
}

/// Estimates the number of tokens in `text` without allocating.
#[must_use]
pub fn estimate_text(text: &str) -> u64 {
    TextStats::scan(text).units().div_ceil(UNIT)
}

/// Estimates the tokens of a JSON value as it would be serialised compactly,
/// without serialising it.
#[must_use]
pub fn estimate_value(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(_) => 1,
        Value::Number(number) => {
            match number.as_u64().or_else(|| number.as_i64().map(i64::unsigned_abs)) {
                Some(integer) => decimal_digits(integer).div_ceil(3),
                // Floats print as several digit groups around a separator.
                None => 4,
            }
        }
        Value::String(text) => 1 + estimate_text(text),
        Value::Array(items) => 2 + items.iter().map(|item| 1 + estimate_value(item)).sum::<u64>(),
        Value::Object(fields) => {
            2 + fields
                .iter()
                .map(|(key, item)| 2 + estimate_text(key) + estimate_value(item))
                .sum::<u64>()
        }
    }
}

fn decimal_digits(mut value: u64) -> u64 {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Estimates the tokens one message contributes to a request, including its
/// framing, tool calls and tool-result correlation.
#[must_use]
pub fn estimate_message(message: &Message) -> u64 {
    let content: u64 = message
        .content
        .iter()
        .map(|part| match part {
            ContentPart::Text { text } => estimate_text(text),
            ContentPart::Image { .. } => IMAGE_TOKENS,
        })
        .sum();
    let calls: u64 = message
        .tool_calls
        .iter()
        .map(|call| {
            TOOL_CALL_OVERHEAD_TOKENS
                + TOOL_CALL_ID_TOKENS
                + estimate_text(&call.name)
                + estimate_value(&call.arguments)
        })
        .sum();
    let correlation = if message.tool_call_id.is_some() { TOOL_CALL_ID_TOKENS } else { 0 };
    let name = message.name.as_deref().map_or(0, estimate_text);
    MESSAGE_OVERHEAD_TOKENS + content + calls + correlation + name
}

/// Estimates the tokens of a whole transcript.
#[must_use]
pub fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

/// Estimates the tokens the tool definitions add to every request.
#[must_use]
pub fn estimate_tools(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            TOOL_SPEC_OVERHEAD_TOKENS
                + estimate_text(&tool.name)
                + estimate_text(&tool.description)
                + estimate_value(&tool.input_schema)
        })
        .sum()
}

/// How a provider reports prompt-cache tokens relative to `input_tokens`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UsageAccounting {
    /// Decide per report: a cache write, or a cache read larger than the
    /// input count, can only occur when cached tokens are reported separately.
    #[default]
    Auto,
    /// `input_tokens` already includes cached tokens (OpenAI, Gemini).
    CacheInclusive,
    /// Cached tokens are reported in addition to `input_tokens` (Anthropic).
    CacheExclusive,
}

impl UsageAccounting {
    /// The total number of prompt tokens the provider processed for a request.
    #[must_use]
    pub fn prompt_tokens(self, usage: &Usage) -> u64 {
        let exclusive = usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens);
        match self {
            Self::CacheInclusive => usage.input_tokens,
            Self::CacheExclusive => exclusive,
            Self::Auto => {
                if usage.cache_write_tokens > 0 || usage.cache_read_tokens > usage.input_tokens {
                    exclusive
                } else {
                    usage.input_tokens
                }
            }
        }
    }
}

/// Learns how far the heuristic estimate is from what a provider reports.
///
/// Each observation is the ratio `reported / estimated` for one request. The
/// ratio is clamped (a single wild report cannot poison the ledger) and folded
/// into an exponential moving average, so [`TokenLedger::calibrate`] converges
/// on the real tokeniser of whichever model the session is talking to.
///
/// Keep one ledger per model: call [`TokenLedger::reset`] when a session
/// switches models.
#[derive(Clone, Debug, PartialEq)]
pub struct TokenLedger {
    ratio: f64,
    samples: u64,
    smoothing: f64,
}

impl Default for TokenLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenLedger {
    /// Lowest ratio the ledger will learn.
    pub const MIN_RATIO: f64 = 0.5;
    /// Highest ratio the ledger will learn.
    pub const MAX_RATIO: f64 = 2.5;
    /// Requests estimated below this size are too noisy to learn from: fixed
    /// provider-side overhead dominates them.
    pub const MIN_SAMPLE_TOKENS: u64 = 256;
    /// Default weight of a new observation in the moving average.
    pub const DEFAULT_SMOOTHING: f64 = 0.3;

    /// A ledger that trusts the raw estimate until it has observations.
    #[must_use]
    pub const fn new() -> Self {
        Self { ratio: 1.0, samples: 0, smoothing: Self::DEFAULT_SMOOTHING }
    }

    /// Sets the weight of each new observation; clamped to `0.01..=1.0`.
    #[must_use]
    pub fn with_smoothing(mut self, smoothing: f64) -> Self {
        self.smoothing = if smoothing.is_finite() { smoothing.clamp(0.01, 1.0) } else { 1.0 };
        self
    }

    /// Records one request. Returns `false` when the sample was ignored.
    pub fn observe(&mut self, estimated: u64, reported: u64) -> bool {
        if estimated < Self::MIN_SAMPLE_TOKENS || reported == 0 {
            return false;
        }
        let sample = (to_f64(reported) / to_f64(estimated)).clamp(Self::MIN_RATIO, Self::MAX_RATIO);
        if self.samples == 0 {
            self.ratio = sample;
        } else {
            self.ratio += self.smoothing * (sample - self.ratio);
        }
        self.samples = self.samples.saturating_add(1);
        true
    }

    /// The current `reported / estimated` ratio (1.0 before any observation).
    #[must_use]
    pub const fn ratio(&self) -> f64 {
        self.ratio
    }

    /// Number of accepted observations.
    #[must_use]
    pub const fn samples(&self) -> u64 {
        self.samples
    }

    /// Scales a raw estimate by the learned ratio, rounding up.
    #[must_use]
    pub fn calibrate(&self, estimated: u64) -> u64 {
        from_f64((to_f64(estimated) * self.ratio).ceil())
    }

    /// Converts a calibrated token count back into raw-estimate units,
    /// rounding down.
    #[must_use]
    pub fn uncalibrate(&self, calibrated: u64) -> u64 {
        from_f64((to_f64(calibrated) / self.ratio).floor())
    }

    /// Raises the ratio, if necessary, so that `estimated` calibrates to at
    /// least `reported`. Used when a provider rejects a request as too large
    /// without saying how large it was: the true size is at least the limit.
    /// The result is clamped like any other observation.
    pub fn raise_to(&mut self, estimated: u64, reported: u64) {
        if estimated == 0 {
            return;
        }
        let floor = (to_f64(reported) / to_f64(estimated)).clamp(Self::MIN_RATIO, Self::MAX_RATIO);
        if floor > self.ratio {
            self.ratio = floor;
            self.samples = self.samples.saturating_add(1);
        }
    }

    /// Forgets everything learned, e.g. after a model switch.
    pub fn reset(&mut self) {
        self.ratio = 1.0;
        self.samples = 0;
    }
}

#[allow(clippy::cast_precision_loss)]
fn to_f64(value: u64) -> f64 {
    value as f64
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn from_f64(value: f64) -> u64 {
    if value.is_nan() || value <= 0.0 {
        0
    } else if value >= 18_446_744_073_709_551_615.0 {
        u64::MAX
    } else {
        value as u64
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{ToolCall, ToolCallId};
    use serde_json::json;

    use super::*;

    const PROSE: &str = "Context engineering is the practice of deciding what a language model \
        sees at every step of a long task. A session that runs for several hours reads far more \
        text than any window can hold, so the harness has to forget on purpose: it drops stale \
        tool output first, and only when that is not enough does it ask the model to write a \
        summary of the conversation so far. Getting this right matters more than almost any \
        other design decision, because a model that has lost the user's instructions will \
        confidently do the wrong thing.";

    const CODE: &str = r#"pub fn estimate_messages(messages: &[Message]) -> u64 {
    let mut total = 0;
    for message in messages.iter() {
        if message.tool_calls.is_empty() && message.content.len() == 1 {
            total += estimate_text(&message.text());
        } else {
            total += MESSAGE_OVERHEAD_TOKENS + estimate_message(message);
        }
    }
    match total.checked_add(1) {
        Some(value) => value,
        None => u64::MAX,
    }
}
"#;

    const JSON: &str = r#"{"id":"call_81","type":"function","function":{"name":"read_file","arguments":{"path":"crates/harness-core/src/message.rs","offset":1,"limit":200}},"results":[{"ok":true,"lines":134,"truncated":false},{"ok":false,"error":"permission denied"}]}"#;

    const CJK: &str = "コンテキストウィンドウは有限なので、長時間のセッションでは古いツール出力を\
        削除し、必要に応じて会話を要約します。上下文窗口是有限的，因此需要压缩历史记录。";

    fn chars_per_token(text: &str) -> f64 {
        to_f64(text.chars().count() as u64) / to_f64(estimate_text(text))
    }

    #[test]
    fn empty_and_whitespace_only_text_cost_nothing_or_little() {
        assert_eq!(estimate_text(""), 0);
        assert_eq!(estimate_text(" "), 0);
        assert_eq!(estimate_text("\n"), 1);
    }

    #[test]
    fn known_short_strings_match_reference_tokenisers() {
        // Reference counts from the cl100k tokeniser.
        assert_eq!(estimate_text("The quick brown fox jumps over the lazy dog."), 10);
        assert_eq!(estimate_text("Hello, world!"), 4);
    }

    #[test]
    fn prose_lands_in_the_expected_density_band() {
        assert_eq!(classify_text(PROSE), ContentKind::Prose);
        let density = chars_per_token(PROSE);
        assert!((3.6..=4.8).contains(&density), "prose chars/token = {density}");
    }

    #[test]
    fn code_lands_in_the_expected_density_band() {
        assert_eq!(classify_text(CODE), ContentKind::Code);
        let density = chars_per_token(CODE);
        assert!((2.4..=3.8).contains(&density), "code chars/token = {density}");
    }

    #[test]
    fn json_lands_in_the_expected_density_band() {
        assert_eq!(classify_text(JSON), ContentKind::Json);
        let density = chars_per_token(JSON);
        assert!((2.2..=3.6).contains(&density), "json chars/token = {density}");
    }

    #[test]
    fn cjk_costs_about_one_token_or_more_per_character() {
        assert_eq!(classify_text(CJK), ContentKind::Cjk);
        let density = chars_per_token(CJK);
        assert!((0.6..=1.0).contains(&density), "cjk chars/token = {density}");
    }

    #[test]
    fn repeated_punctuation_and_indentation_are_cheap() {
        let rule = "=".repeat(80);
        assert!(estimate_text(&rule) <= 12, "rule = {}", estimate_text(&rule));
        let indent = " ".repeat(64);
        assert!(estimate_text(&indent) <= 4);
    }

    #[test]
    fn long_identifiers_split_into_several_pieces() {
        assert_eq!(estimate_text("a"), 1);
        assert!(estimate_text("internationalization") >= 3);
        assert!(estimate_text("camelCaseIdentifierName") >= 4);
        assert!(estimate_text("9f86d081884c7d659a2feaa0c55ad015") >= 10);
    }

    #[test]
    fn non_ascii_text_never_panics_and_is_monotonic() {
        let samples = ["naïve café", "Привет, мир", "🙂🙂🙂", "→ • — “quoted”", "\u{FEFF}bom"];
        for sample in samples {
            let single = estimate_text(sample);
            let double = estimate_text(&format!("{sample}{sample}"));
            assert!(single > 0);
            assert!(double >= single);
        }
        assert_eq!(estimate_text("🙂🙂🙂"), 6);
    }

    #[test]
    fn estimate_is_linear_in_repetition() {
        let once = estimate_text(PROSE);
        let repeated = format!("{PROSE} {PROSE} {PROSE} {PROSE}");
        let four = estimate_text(&repeated);
        assert!(four >= once * 4 - 4 && four <= once * 4 + 4);
    }

    #[test]
    fn value_estimate_tracks_serialised_text() {
        let value: Value = serde_json::from_str(JSON).unwrap();
        let structural = to_f64(estimate_value(&value));
        let textual = to_f64(estimate_text(JSON));
        let ratio = structural / textual;
        assert!((0.75..=1.35).contains(&ratio), "ratio = {ratio}");
        assert_eq!(estimate_value(&json!(null)), 1);
        assert_eq!(estimate_value(&json!(1_234_567)), 3);
        assert_eq!(estimate_value(&json!(-12)), 1);
        assert_eq!(estimate_value(&json!(1.5)), 4);
    }

    #[test]
    fn message_estimate_includes_framing_images_and_tool_calls() {
        let plain = Message::user("Hello, world!");
        assert_eq!(estimate_message(&plain), MESSAGE_OVERHEAD_TOKENS + 4);

        let mut with_image = Message::user("look");
        with_image
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "A".repeat(90_000) });
        assert_eq!(estimate_message(&with_image), MESSAGE_OVERHEAD_TOKENS + 1 + IMAGE_TOKENS);

        let call = ToolCall {
            id: ToolCallId::from("call-1"),
            name: "read_file".into(),
            arguments: json!({"path": "src/main.rs"}),
        };
        let assistant = Message::assistant("").with_tool_calls(vec![call]);
        assert!(estimate_message(&assistant) > MESSAGE_OVERHEAD_TOKENS + 14);

        let result = Message::tool(ToolCallId::from("call-1"), "read_file", "fn main() {}");
        assert!(estimate_message(&result) > estimate_text("fn main() {}"));
        assert_eq!(
            estimate_messages(&[plain.clone(), result.clone()]),
            estimate_message(&plain) + estimate_message(&result)
        );
    }

    #[test]
    fn tool_estimate_covers_name_description_and_schema() {
        assert_eq!(estimate_tools(&[]), 0);
        let spec = ToolSpec {
            name: "read_file".into(),
            description: "Read a UTF-8 text file from the workspace.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string", "description": "Workspace path"}},
                "required": ["path"]
            }),
        };
        let one = estimate_tools(std::slice::from_ref(&spec));
        assert!((40..=90).contains(&one), "tool estimate = {one}");
        assert_eq!(estimate_tools(&[spec.clone(), spec]), one * 2);
    }

    #[test]
    fn usage_accounting_resolves_prompt_size() {
        let anthropic = Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 9_000,
            cache_write_tokens: 500,
        };
        assert_eq!(UsageAccounting::Auto.prompt_tokens(&anthropic), 9_510);
        assert_eq!(UsageAccounting::CacheExclusive.prompt_tokens(&anthropic), 9_510);
        let openai = Usage {
            input_tokens: 9_510,
            output_tokens: 5,
            cache_read_tokens: 9_000,
            cache_write_tokens: 0,
        };
        assert_eq!(UsageAccounting::Auto.prompt_tokens(&openai), 9_510);
        assert_eq!(UsageAccounting::CacheInclusive.prompt_tokens(&openai), 9_510);
        let saturating =
            Usage { input_tokens: u64::MAX, cache_write_tokens: 1, ..Usage::default() };
        assert_eq!(UsageAccounting::Auto.prompt_tokens(&saturating), u64::MAX);
    }

    #[test]
    fn ledger_starts_neutral_and_adopts_the_first_sample() {
        let mut ledger = TokenLedger::new();
        assert_eq!(ledger.calibrate(1_000), 1_000);
        assert!(ledger.observe(10_000, 12_000));
        assert!((ledger.ratio() - 1.2).abs() < 1e-9);
        assert_eq!(ledger.calibrate(1_000), 1_200);
        assert_eq!(ledger.samples(), 1);
    }

    #[test]
    fn ledger_converges_on_a_stable_ratio() {
        let mut ledger = TokenLedger::new();
        ledger.observe(10_000, 8_000);
        for _ in 0..40 {
            ledger.observe(10_000, 13_000);
        }
        assert!((ledger.ratio() - 1.3).abs() < 0.001, "ratio = {}", ledger.ratio());
    }

    #[test]
    fn ledger_clamps_outliers_and_ignores_tiny_or_empty_samples() {
        let mut ledger = TokenLedger::new();
        assert!(!ledger.observe(100, 5_000));
        assert!(!ledger.observe(10_000, 0));
        assert_eq!(ledger.samples(), 0);
        ledger.observe(1_000, 1_000_000);
        assert!((ledger.ratio() - TokenLedger::MAX_RATIO).abs() < 1e-9);
        ledger.reset();
        ledger.observe(1_000_000, 1);
        assert!((ledger.ratio() - TokenLedger::MIN_RATIO).abs() < 1e-9);
        assert_eq!(ledger.calibrate(u64::MAX), u64::MAX / 2 + 1);
    }

    #[test]
    fn ledger_converts_back_and_can_be_raised() {
        let mut ledger = TokenLedger::new();
        ledger.observe(1_000, 1_250);
        assert_eq!(ledger.uncalibrate(1_250), 1_000);
        assert_eq!(ledger.uncalibrate(0), 0);

        ledger.raise_to(1_000, 1_100);
        assert!((ledger.ratio() - 1.25).abs() < 1e-9, "never lowers the ratio");
        ledger.raise_to(1_000, 2_000);
        assert!((ledger.ratio() - 2.0).abs() < 1e-9);
        assert_eq!(ledger.samples(), 2);
        ledger.raise_to(1_000, 1_000_000);
        assert!((ledger.ratio() - TokenLedger::MAX_RATIO).abs() < 1e-9);
        ledger.raise_to(0, 5);
        assert!((ledger.ratio() - TokenLedger::MAX_RATIO).abs() < 1e-9);
    }

    #[test]
    fn ledger_smoothing_is_clamped() {
        let mut eager = TokenLedger::new().with_smoothing(7.0);
        eager.observe(1_000, 1_000);
        eager.observe(1_000, 2_000);
        assert!((eager.ratio() - 2.0).abs() < 1e-9);
        let mut nan = TokenLedger::new().with_smoothing(f64::NAN);
        nan.observe(1_000, 1_500);
        assert!((nan.ratio() - 1.5).abs() < 1e-9);
    }
}
