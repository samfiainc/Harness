//! Human-readable rendering of run events for a plain terminal.

use std::io::{IsTerminal, Write};

use harness_core::{
    Event, EventKind, MICROS_PER_MINOR_UNIT, ModelPricing, ToolCall, ToolResult, Usage,
};
use serde_json::Value;

const MAX_SUMMARY_CHARS: usize = 120;
const MAX_ERROR_LINES: usize = 12;

/// ANSI styling that degrades to plain text when colour is unwanted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Style {
    color: bool,
}

impl Style {
    /// Colour only when stderr is a terminal and `NO_COLOR` is unset.
    #[must_use]
    pub fn detect() -> Self {
        let disabled = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        Self { color: std::io::stderr().is_terminal() && !disabled }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn plain() -> Self {
        Self { color: false }
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.color { format!("\u{1b}[{code}m{text}\u{1b}[0m") } else { text.to_owned() }
    }

    #[must_use]
    pub fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    #[must_use]
    pub fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    #[must_use]
    pub fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    #[must_use]
    pub fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    #[must_use]
    pub fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }
}

/// One line describing what a tool call does, e.g. `read_file src/main.rs`.
#[must_use]
pub fn summarize_call(call: &ToolCall) -> String {
    let detail = call.arguments.as_object().and_then(|arguments| {
        if let Some(Value::String(command)) = arguments.get("command") {
            let mut line = command.clone();
            if let Some(Value::Array(args)) = arguments.get("args") {
                for arg in args {
                    line.push(' ');
                    line.push_str(arg.as_str().unwrap_or_default());
                }
            }
            return Some(line);
        }
        for key in ["path", "file_path", "pattern", "query", "url", "description"] {
            if let Some(Value::String(value)) = arguments.get(key) {
                return Some(value.clone());
            }
        }
        if let Some(Value::Array(paths)) = arguments.get("paths") {
            let names: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
            return Some(names.join(", "));
        }
        None
    });
    match detail {
        Some(detail) => format!("{} {}", call.name, clip(&single_line(&detail), MAX_SUMMARY_CHARS)),
        None if call.arguments.as_object().is_some_and(serde_json::Map::is_empty) => {
            call.name.clone()
        }
        None => format!(
            "{} {}",
            call.name,
            clip(&single_line(&call.arguments.to_string()), MAX_SUMMARY_CHARS)
        ),
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// Format a duration the way a person reads it: `8 ms`, `1.4 s`, `2m 05s`.
#[must_use]
pub fn format_duration(duration: std::time::Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis} ms")
    } else if millis < 60_000 {
        format!("{:.1} s", duration.as_secs_f64())
    } else {
        format!("{}m {:02}s", duration.as_secs() / 60, duration.as_secs() % 60)
    }
}

/// Format a token count compactly: `812`, `12.3k`, `1.2M`.
#[must_use]
pub fn format_tokens(tokens: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let value = tokens as f64;
    if tokens < 1000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{:.1}k", value / 1000.0)
    } else {
        format!("{:.1}M", value / 1_000_000.0)
    }
}

#[must_use]
pub fn format_usage(usage: Usage) -> String {
    let mut line = format!(
        "{} in · {} out",
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );
    if usage.cache_read_tokens > 0 {
        line.push_str(&format!(" · {} cached", format_tokens(usage.cache_read_tokens)));
    }
    line
}

/// Format a cost in micro-cents as dollars, keeping small amounts legible:
/// `$0.0042`, `$0.37`, `$12.50`.
#[must_use]
pub fn format_cost(micros: u128) -> String {
    let micro_dollars = micros / (MICROS_PER_MINOR_UNIT * 100 / 1_000_000);
    let dollars = micro_dollars / 1_000_000;
    let fraction = micro_dollars % 1_000_000;
    if dollars == 0 && fraction < 10_000 {
        format!("${dollars}.{:04}", fraction / 100)
    } else {
        format!("${dollars}.{:02}", fraction / 10_000)
    }
}

/// Usage plus its list-price cost when the model's pricing is known.
#[must_use]
pub fn format_usage_and_cost(usage: Usage, pricing: Option<ModelPricing>) -> String {
    match pricing {
        Some(pricing) => {
            format!("{} · {}", format_usage(usage), format_cost(pricing.cost(usage).total_micros()))
        }
        None => format_usage(usage),
    }
}

/// Where run events go.
pub trait EventSink: Send {
    fn event(&mut self, event: &Event) -> std::io::Result<()>;

    /// Called when status output is about to interrupt streamed text.
    fn break_line(&mut self) {}
}

/// Writes each event as one line of JSON to stdout.
///
/// Stream deltas are included, so a consumer can render incrementally; the
/// complete `message` event that follows each stream is authoritative.
#[derive(Default)]
pub struct JsonLines;

impl EventSink for JsonLines {
    fn event(&mut self, event: &Event) -> std::io::Result<()> {
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(&mut stdout, event)?;
        stdout.write_all(b"\n")?;
        stdout.flush()
    }
}

/// Streams events to stdout (assistant text) and stderr (everything else).
pub struct Renderer {
    style: Style,
    /// Whether assistant text has been written without a trailing newline.
    mid_line: bool,
    pricing: Option<ModelPricing>,
}

impl Renderer {
    #[must_use]
    pub const fn new(style: Style, pricing: Option<ModelPricing>) -> Self {
        Self { style, mid_line: false, pricing }
    }
}

impl EventSink for Renderer {
    /// End a partially written assistant line so status output starts cleanly.
    fn break_line(&mut self) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
    }

    fn event(&mut self, event: &Event) -> std::io::Result<()> {
        let style = self.style;
        match &event.kind {
            EventKind::TextDelta { delta, .. } => {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(delta.as_bytes())?;
                stdout.flush()?;
                self.mid_line = !delta.ends_with('\n');
            }
            EventKind::ToolCallStarted(call) => {
                self.break_line();
                eprintln!("{} {}", style.cyan("●"), style.bold(&summarize_call(call)));
            }
            EventKind::ToolCallFinished(result) => {
                self.break_line();
                for line in result_lines(result, style) {
                    eprintln!("{line}");
                }
            }
            EventKind::Warning { message } => {
                self.break_line();
                eprintln!("{} {message}", style.yellow("warning:"));
            }
            EventKind::Error { message, .. } => {
                self.break_line();
                eprintln!("{} {message}", style.red("error:"));
            }
            EventKind::RunFinished { usage, .. } => {
                self.break_line();
                let summary = format_usage_and_cost(*usage, self.pricing);
                eprintln!("{}", style.dim(&format!("  {summary}")));
            }
            _ => {}
        }
        Ok(())
    }
}

fn result_lines(result: &ToolResult, style: Style) -> Vec<String> {
    let duration = format_duration(result.duration);
    if !result.is_error {
        let suffix = if result.truncated { " · output truncated" } else { "" };
        return vec![style.dim(&format!("  └ done in {duration}{suffix}"))];
    }
    let mut lines =
        vec![format!("  └ {} {}", style.red("failed"), style.dim(&format!("in {duration}")))];
    let total = result.output.lines().count();
    lines.extend(
        result.output.lines().take(MAX_ERROR_LINES).map(|line| format!("    {}", style.dim(line))),
    );
    if total > MAX_ERROR_LINES {
        lines.push(style.dim(&format!("    … {} more lines", total - MAX_ERROR_LINES)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    #[test]
    fn call_summaries_prefer_the_meaningful_argument() {
        let cases = [
            (
                ToolCall::new("read_file", json!({"path": "src/main.rs", "limit": 5})),
                "read_file src/main.rs",
            ),
            (
                ToolCall::new("run_command", json!({"command": "cargo", "args": ["test", "-q"]})),
                "run_command cargo test -q",
            ),
            (ToolCall::new("bash", json!({"command": "ls\n  -la"})), "bash ls -la"),
            (ToolCall::new("read_files", json!({"paths": ["a", "b"]})), "read_files a, b"),
            (ToolCall::new("git_status", json!({})), "git_status"),
            (
                ToolCall::new("task", json!({"description": "find the parser", "prompt": "long"})),
                "task find the parser",
            ),
            (ToolCall::new("odd", json!({"flag": true})), "odd {\"flag\":true}"),
        ];
        for (call, expected) in cases {
            assert_eq!(summarize_call(&call), expected);
        }
    }

    #[test]
    fn long_summaries_are_clipped_on_character_boundaries() {
        let call = ToolCall::new("bash", json!({"command": "é".repeat(500)}));
        let summary = summarize_call(&call);
        assert_eq!(summary.chars().count(), "bash ".len() + MAX_SUMMARY_CHARS);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn durations_and_tokens_are_humanised() {
        assert_eq!(format_duration(Duration::from_millis(8)), "8 ms");
        assert_eq!(format_duration(Duration::from_millis(1400)), "1.4 s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m 05s");
        assert_eq!(format_tokens(812), "812");
        assert_eq!(format_tokens(12_300), "12.3k");
        assert_eq!(format_tokens(1_200_000), "1.2M");
        let usage = Usage {
            input_tokens: 1500,
            output_tokens: 20,
            cache_read_tokens: 1000,
            cache_write_tokens: 0,
        };
        assert_eq!(format_usage(usage), "1.5k in · 20 out · 1.0k cached");
        assert_eq!(format_usage(Usage::default()), "0 in · 0 out");
    }

    #[test]
    fn costs_are_formatted_in_dollars_from_micro_cents() {
        // $3 / $15 per million tokens, expressed in micro-cents per million.
        let pricing = ModelPricing::new(300_000_000, 1_500_000_000, 30_000_000, 375_000_000);
        let usage = Usage { input_tokens: 1_000_000, output_tokens: 100_000, ..Usage::default() };
        assert_eq!(format_cost(pricing.cost(usage).total_micros()), "$4.50");
        let small = Usage { input_tokens: 1_000, output_tokens: 80, ..Usage::default() };
        assert_eq!(format_cost(pricing.cost(small).total_micros()), "$0.0042");
        assert_eq!(format_cost(0), "$0.0000");
        assert_eq!(format_usage_and_cost(small, Some(pricing)), "1.0k in · 80 out · $0.0042");
        assert_eq!(format_usage_and_cost(small, None), "1.0k in · 80 out");
    }

    #[test]
    fn failed_results_show_a_bounded_excerpt() {
        let mut result = ToolResult::failure(
            "c".into(),
            (0..40).map(|n| format!("line {n}\n")).collect::<String>(),
        );
        result.duration = Duration::from_millis(3);
        let lines = result_lines(&result, Style::plain());
        assert_eq!(lines[0], "  └ failed in 3 ms");
        assert_eq!(lines.len(), 1 + MAX_ERROR_LINES + 1);
        assert_eq!(lines.last().unwrap(), "    … 28 more lines");

        let mut ok = ToolResult::success("c".into(), "fine");
        ok.truncated = true;
        assert_eq!(result_lines(&ok, Style::plain()), ["  └ done in 0 ms · output truncated"]);
    }

    #[test]
    fn plain_style_emits_no_escape_codes() {
        let style = Style::plain();
        assert_eq!(style.red("x"), "x");
        assert_eq!(Style { color: true }.red("x"), "\u{1b}[31mx\u{1b}[0m");
    }
}
