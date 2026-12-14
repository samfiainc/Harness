//! Middle-out truncation of oversized text.
//!
//! The beginning of a tool output says what ran and the end says how it
//! finished; the middle is the part that can be dropped with the least loss.

use harness_core::{ContentPart, Message, Role};
use serde_json::{Value, json};

use crate::{
    prune::{PruneReport, group_thousands, is_pruned},
    tokens::{estimate_message, estimate_text},
};

/// Shortens `text` to roughly `max_tokens` by removing its middle, preferring
/// to cut at line boundaries. Returns `None` when the text already fits.
pub(crate) fn truncate_middle(text: &str, max_tokens: u64) -> Option<String> {
    let estimate = estimate_text(text);
    if estimate <= max_tokens {
        return None;
    }
    // Scale by this text's own density, then shrink until the estimate fits:
    // the kept ends may be denser than the average.
    let length = text.len() as u128;
    let mut budget =
        usize::try_from(length * u128::from(max_tokens) / u128::from(estimate)).unwrap_or(0);
    loop {
        let candidate = cut(text, budget);
        if budget == 0 || estimate_text(&candidate) <= max_tokens {
            return Some(candidate);
        }
        budget = budget * 4 / 5;
    }
}

fn cut(text: &str, budget: usize) -> String {
    let head_budget = budget * 3 / 5;
    let tail_budget = budget - head_budget;
    let head_end = snap_back(text, head_budget);
    let tail_start = snap_forward(text, text.len().saturating_sub(tail_budget)).max(head_end);
    let omitted = &text[head_end..tail_start];
    let lines = omitted.lines().count();
    let mut out = String::with_capacity(head_end + (text.len() - tail_start) + 64);
    out.push_str(&text[..head_end]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "[… {} line{} ({} bytes) omitted …]\n",
        group_thousands(lines),
        if lines == 1 { "" } else { "s" },
        group_thousands(omitted.len()),
    ));
    out.push_str(&text[tail_start..]);
    out
}

/// Largest cut position `<= limit` that ends on a line when one is close,
/// otherwise on a character boundary.
fn snap_back(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    match text[..end].rfind('\n') {
        Some(newline) if end - newline <= end / 4 + 1 => newline + 1,
        _ => end,
    }
}

/// Smallest cut position `>= limit` that starts a line when one is close,
/// otherwise a character boundary.
fn snap_forward(text: &str, limit: usize) -> usize {
    let mut start = limit.min(text.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let rest = text.len() - start;
    match text[start..].find('\n') {
        Some(newline) if newline <= rest / 4 => start + newline + 1,
        _ => start,
    }
}

/// Shortens every tool result larger than `max_result_tokens` by cutting out
/// its middle, largest first, until the transcript estimate is at or below
/// `target_tokens` (or for every oversized result when no target is given).
///
/// This is the last resort for a transcript that is still too large after
/// pruning and compaction — typically because one recent tool call returned
/// an enormous output. Unlike pruning it may touch the most recent results,
/// but it keeps the head and tail of each so the outcome stays readable.
/// Messages are never added, removed or reordered.
pub fn truncate_tool_results(
    messages: &mut [Message],
    max_result_tokens: u64,
    target_tokens: Option<u64>,
) -> PruneReport {
    let sizes: Vec<u64> = messages.iter().map(estimate_message).collect();
    let tokens_before: u64 = sizes.iter().sum();
    let mut report =
        PruneReport { tokens_before, tokens_after: tokens_before, ..Default::default() };
    let mut oversized: Vec<usize> = (0..messages.len())
        .filter(|&index| {
            messages[index].role == Role::Tool
                && sizes[index] > max_result_tokens
                && !is_pruned(&messages[index])
        })
        .collect();
    oversized.sort_by(|&left, &right| sizes[right].cmp(&sizes[left]).then(left.cmp(&right)));
    for index in oversized {
        if target_tokens.is_some_and(|target| report.tokens_after <= target) {
            break;
        }
        let message = &messages[index];
        let text = message.text();
        // Framing and images are outside the text budget.
        let overhead = sizes[index].saturating_sub(estimate_text(&text));
        let Some(shortened) = truncate_middle(&text, max_result_tokens.saturating_sub(overhead))
        else {
            continue;
        };
        let mut replacement = message.clone();
        let mut content = vec![ContentPart::text(shortened)];
        content.extend(message.content.iter().filter(|part| part.as_text().is_none()).cloned());
        replacement.content = content;
        match &mut replacement.metadata {
            Value::Object(fields) => {
                fields.insert("context_truncated".into(), Value::Bool(true));
            }
            Value::Null => replacement.metadata = json!({"context_truncated": true}),
            _ => {}
        }
        let size = estimate_message(&replacement);
        if size >= sizes[index] {
            continue;
        }
        messages[index] = replacement;
        report.tokens_after = report.tokens_after - sizes[index] + size;
        report.truncated += 1;
        report.first_modified = Some(report.first_modified.map_or(index, |first| first.min(index)));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        testkit::{random_transcript, result},
        tokens::estimate_messages,
        transcript::validate_transcript,
    };

    fn numbered(lines: usize) -> String {
        (0..lines).map(|line| format!("line {line}: the quick brown fox\n")).collect()
    }

    #[test]
    fn text_that_fits_is_left_alone() {
        assert_eq!(truncate_middle("short", 10), None);
        assert_eq!(truncate_middle("", 0), None);
    }

    #[test]
    fn keeps_head_and_tail_on_line_boundaries() {
        let text = numbered(1_000);
        let shortened = truncate_middle(&text, 200).unwrap();
        assert!(estimate_text(&shortened) <= 200);
        assert!(shortened.starts_with("line 0: the quick brown fox\n"));
        assert!(shortened.ends_with("line 999: the quick brown fox\n"));
        let marker = shortened.lines().find(|line| line.starts_with("[… ")).unwrap();
        assert!(marker.ends_with("omitted …]"), "{marker}");
        for line in shortened.lines().filter(|line| !line.starts_with("[… ")) {
            assert!(line.starts_with("line ") && line.ends_with("fox"), "partial line: {line}");
        }
        let kept = shortened.lines().count() - 1;
        assert!(marker.contains(&format!("{} lines", 1_000 - kept)), "{marker} / kept {kept}");
    }

    #[test]
    fn handles_single_line_and_multibyte_text() {
        let line = "x".repeat(10_000);
        let shortened = truncate_middle(&line, 50).unwrap();
        assert!(estimate_text(&shortened) <= 50);
        assert!(shortened.starts_with('x') && shortened.ends_with('x'));

        let cjk = "上下文窗口".repeat(2_000);
        let shortened = truncate_middle(&cjk, 100).unwrap();
        assert!(estimate_text(&shortened) <= 100);
        assert!(shortened.contains("omitted"));
    }

    #[test]
    fn zero_budget_leaves_only_the_marker() {
        let shortened = truncate_middle(&numbered(10), 0).unwrap();
        assert!(shortened.starts_with("[… 10 lines"));
        assert_eq!(shortened.lines().count(), 1);
    }

    #[test]
    fn truncates_only_oversized_tool_results() {
        let mut messages = vec![
            Message::user(numbered(500)),
            Message::assistant("").with_tool_calls(vec![
                crate::testkit::call("a", "run_command", json!({"command": "make"})),
                crate::testkit::call("b", "run_command", json!({"command": "ls"})),
            ]),
            result("a", "run_command", numbered(2_000), false),
            result("b", "run_command", numbered(5), false),
        ];
        let original = messages.clone();
        let report = truncate_tool_results(&mut messages, 500, None);
        assert_eq!(report.truncated, 1);
        assert_eq!(report.first_modified, Some(2));
        assert_eq!(report.tokens_after, estimate_messages(&messages));
        assert!(estimate_message(&messages[2]) <= 500);
        assert_eq!(messages[2].metadata["context_truncated"], true);
        assert_eq!(messages[2].metadata["is_error"], false);
        assert_eq!(messages[0], original[0]);
        assert_eq!(messages[3], original[3]);
        assert_eq!(validate_transcript(&messages), Ok(()));
        assert!(truncate_tool_results(&mut messages, 500, None).is_noop());
    }

    #[test]
    fn target_stops_after_the_largest_results() {
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![
                crate::testkit::call("a", "run_command", json!({"command": "a"})),
                crate::testkit::call("b", "run_command", json!({"command": "b"})),
            ]),
            result("a", "run_command", numbered(1_000), false),
            result("b", "run_command", numbered(3_000), false),
        ];
        let total = estimate_messages(&messages);
        let report = truncate_tool_results(&mut messages, 400, Some(total / 2));
        assert_eq!(report.truncated, 1);
        assert!(estimate_message(&messages[3]) <= 400);
        assert!(estimate_message(&messages[2]) > 400);
        assert!(truncate_tool_results(&mut messages, 400, Some(u64::MAX)).is_noop());
    }

    #[test]
    fn images_survive_truncation() {
        let mut messages = vec![result("a", "screenshot", numbered(3_000), false)];
        messages[0]
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        truncate_tool_results(&mut messages, 2_000, None);
        assert_eq!(messages[0].content.len(), 2);
        assert!(estimate_message(&messages[0]) <= 2_000);
    }

    #[test]
    fn random_transcripts_stay_valid_and_bounded() {
        for seed in 0..100_u64 {
            let original = random_transcript(seed, 40);
            let mut messages = original.clone();
            let report = truncate_tool_results(&mut messages, 300, None);
            assert_eq!(validate_transcript(&messages), Ok(()), "seed {seed}");
            assert_eq!(report.tokens_after, estimate_messages(&messages));
            for (old, new) in original.iter().zip(&messages) {
                assert_eq!(old.tool_call_id, new.tool_call_id);
                if new.role == Role::Tool {
                    assert!(estimate_message(new) <= 300, "seed {seed}");
                } else {
                    assert_eq!(old, new);
                }
            }
            let mut again = original.clone();
            assert_eq!(truncate_tool_results(&mut again, 300, None), report);
            assert_eq!(again, messages);
        }
    }
}
