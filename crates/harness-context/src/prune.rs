//! Tool-result pruning ("microcompaction"): the cheap, model-free first line
//! of defence against a filling context window.
//!
//! Tool output dominates long sessions, and most of it stops mattering a few
//! steps after it was produced. Pruning replaces the content of old tool
//! results with a one-line stub that says what was there and how to get it
//! back. Messages are never added, removed or reordered — only the content of
//! tool-result messages changes — so the tool-call ↔ tool-result pairing
//! invariant holds by construction.

use std::collections::HashMap;

use harness_core::{ContentPart, Message, Role, ToolCall, ToolCallId};
use serde_json::{Value, json};

use crate::{
    files::{FileOpKind, file_ops},
    tokens::estimate_message,
    transcript::tool_result_is_error,
};

/// Every stub starts with this marker; results carrying it are never pruned
/// again, which makes pruning idempotent.
pub const PRUNED_PREFIX: &str = "[tool output pruned:";

/// Longest argument excerpt quoted in a stub, in characters.
const MAX_DESCRIPTOR_CHARS: usize = 96;

/// Policy for [`prune_tool_results`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PruneConfig {
    /// Tokens of the most recent tool output that are always kept intact.
    pub protect_recent_tokens: u64,
    /// Number of most recent turns that are never touched. A turn here is one
    /// assistant message together with the tool results that answer it — the
    /// unit an autonomous run is made of, however few user messages it has.
    pub protect_recent_turns: usize,
    /// Results smaller than this are not worth replacing with a stub.
    pub min_result_tokens: u64,
    /// Tools whose results are never pruned. A trailing `*` matches a prefix.
    pub protected_tools: Vec<String>,
    /// Also prune reads that a later read or edit of the same file made
    /// redundant, even inside the protected token window.
    pub deduplicate: bool,
    /// A pass that would free fewer tokens than this does nothing. Every pass
    /// rewrites the transcript from the oldest pruned result onwards and so
    /// invalidates the provider's prompt cache from that point; freeing a
    /// little at that price is a bad trade. The default is half the protected
    /// window, so passes are at least that much new tool output apart.
    pub min_savings_tokens: u64,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            protect_recent_tokens: 40_000,
            protect_recent_turns: 3,
            min_result_tokens: 120,
            protected_tools: vec!["todo_*".into(), "skill".into()],
            deduplicate: true,
            min_savings_tokens: 20_000,
        }
    }
}

impl PruneConfig {
    fn protects(&self, tool: &str) -> bool {
        self.protected_tools.iter().any(|pattern| match pattern.strip_suffix('*') {
            Some(prefix) => tool.starts_with(prefix),
            None => tool == pattern,
        })
    }
}

/// What one pruning pass changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PruneReport {
    /// Results replaced because they were old and large.
    pub pruned: usize,
    /// Results replaced because a later read or edit superseded them.
    pub deduplicated: usize,
    /// Results shortened by [`crate::truncate_tool_results`].
    pub truncated: usize,
    /// Estimated transcript tokens before the pass.
    pub tokens_before: u64,
    /// Estimated transcript tokens after the pass.
    pub tokens_after: u64,
    /// Index of the earliest rewritten message: everything before it is
    /// byte-identical, so a provider prompt cache stays valid up to here.
    pub first_modified: Option<usize>,
}

impl PruneReport {
    /// Estimated tokens the pass freed.
    #[must_use]
    pub const fn tokens_saved(&self) -> u64 {
        self.tokens_before.saturating_sub(self.tokens_after)
    }

    /// Whether the pass left the transcript untouched.
    #[must_use]
    pub const fn is_noop(&self) -> bool {
        self.first_modified.is_none()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Reason {
    Old,
    Superseded,
    Stale,
}

impl Reason {
    const fn label(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::Superseded => "superseded",
            Self::Stale => "stale",
        }
    }
}

struct CallInfo<'a> {
    call: &'a ToolCall,
    /// Position among all tool calls of the transcript, in order.
    sequence: usize,
}

struct FileEvent<'a> {
    sequence: usize,
    kind: FileOpKind,
    partial: bool,
    arguments: &'a Value,
}

/// Replaces the content of old tool results with short stubs.
///
/// Two passes run over the transcript:
///
/// 1. **Deduplication** (when enabled): a read whose every file was later
///    read again in full (or with identical arguments), or edited, is
///    replaced regardless of its size rank — the later result or the edit
///    makes it redundant or wrong.
/// 2. **Size pruning**: results outside the protected recent token window are
///    replaced largest first. With `target_tokens`, the pass stops as soon as
///    the transcript estimate is at or below the target; without it every
///    eligible result is replaced.
///
/// Never touched: the most recent [`PruneConfig::protect_recent_turns`]
/// turns, results flagged as errors after the last user message, results of
/// [`PruneConfig::protected_tools`], results below
/// [`PruneConfig::min_result_tokens`], and anything that is not a tool result.
///
/// A pass whose total savings would be below
/// [`PruneConfig::min_savings_tokens`] changes nothing.
///
/// The function is deterministic and idempotent: identical input yields
/// identical output, and a second unbounded pass changes nothing.
pub fn prune_tool_results(
    messages: &mut [Message],
    config: &PruneConfig,
    target_tokens: Option<u64>,
) -> PruneReport {
    let sizes: Vec<u64> = messages.iter().map(estimate_message).collect();
    let tokens_before: u64 = sizes.iter().sum();
    let mut report =
        PruneReport { tokens_before, tokens_after: tokens_before, ..Default::default() };

    // Plan every replacement first: a pass that would free too little is
    // abandoned as a whole rather than invalidating the prompt cache for it.
    let replacements = plan(messages, &sizes, config, target_tokens);
    let savings: u64 =
        replacements.iter().map(|(index, _, _, stub_size)| sizes[*index] - stub_size).sum();
    if savings < config.min_savings_tokens {
        return report;
    }
    for (index, reason, stub_message, stub_size) in replacements {
        messages[index] = stub_message;
        report.tokens_after = report.tokens_after - sizes[index] + stub_size;
        match reason {
            Reason::Old => report.pruned += 1,
            Reason::Superseded | Reason::Stale => report.deduplicated += 1,
        }
        report.first_modified = Some(report.first_modified.map_or(index, |first| first.min(index)));
    }
    report
}

fn plan(
    messages: &[Message],
    sizes: &[u64],
    config: &PruneConfig,
    target_tokens: Option<u64>,
) -> Vec<(usize, Reason, Message, u64)> {
    let mut calls: HashMap<&ToolCallId, CallInfo<'_>> = HashMap::new();
    let mut sequence = 0;
    for message in messages.iter().filter(|message| message.role == Role::Assistant) {
        for call in &message.tool_calls {
            calls.entry(&call.id).or_insert(CallInfo { call, sequence });
            sequence += 1;
        }
    }

    let recent_start = recent_turns_start(messages, config.protect_recent_turns);
    let last_user = messages.iter().rposition(|message| message.role == Role::User);
    let eligible = |index: usize| -> bool {
        let message = &messages[index];
        if message.role != Role::Tool || index >= recent_start {
            return false;
        }
        if sizes[index] < config.min_result_tokens || is_pruned(message) {
            return false;
        }
        if tool_result_is_error(message) && last_user.is_none_or(|user| index > user) {
            return false;
        }
        !config.protects(tool_name(message, &calls))
    };

    let mut actions: Vec<(usize, Reason, Message, u64)> = Vec::new();
    let mut planned = vec![false; messages.len()];
    let mut total: u64 = sizes.iter().sum();
    // Builds the stub for one result; a stub that would not be smaller than
    // what it replaces is not worth having.
    let replacement = |index: usize, reason: Reason| -> Option<(Message, u64)> {
        let call = lookup(&messages[index], &calls).map(|info| info.call);
        let stub = stub_text(&messages[index], call, reason);
        let message = stubbed(&messages[index], stub, reason, sizes[index]);
        let size = estimate_message(&message);
        (size < sizes[index]).then_some((message, size))
    };

    if config.deduplicate {
        let events = file_events(messages, &calls);
        for index in (0..messages.len()).filter(|&index| eligible(index)) {
            let Some(info) = lookup(&messages[index], &calls) else { continue };
            let Some(reason) = superseded(info, &events) else { continue };
            let Some((message, size)) = replacement(index, reason) else { continue };
            planned[index] = true;
            total = total - sizes[index] + size;
            actions.push((index, reason, message, size));
        }
    }

    // Walk backwards to find where the protected window of recent tool
    // output ends; everything before that point is a size candidate.
    let mut window = 0_u64;
    let mut candidates: Vec<usize> = Vec::new();
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        if message.role != Role::Tool || is_pruned(message) || planned[index] {
            continue;
        }
        if window >= config.protect_recent_tokens && eligible(index) {
            candidates.push(index);
        }
        window = window.saturating_add(sizes[index]);
    }
    candidates.sort_by(|&left, &right| sizes[right].cmp(&sizes[left]).then(left.cmp(&right)));
    for index in candidates {
        if target_tokens.is_some_and(|target| total <= target) {
            break;
        }
        let Some((message, size)) = replacement(index, Reason::Old) else { continue };
        total = total - sizes[index] + size;
        actions.push((index, Reason::Old, message, size));
    }
    actions.sort_by_key(|(index, ..)| *index);
    actions
}

/// Index of the first message of the `turns`-th most recent assistant turn.
fn recent_turns_start(messages: &[Message], turns: usize) -> usize {
    if turns == 0 {
        return messages.len();
    }
    let mut seen = 0;
    for index in (0..messages.len()).rev() {
        if messages[index].role == Role::Assistant {
            seen += 1;
            if seen == turns {
                return index;
            }
        }
    }
    0
}

fn lookup<'a, 'b>(
    message: &Message,
    calls: &'b HashMap<&ToolCallId, CallInfo<'a>>,
) -> Option<&'b CallInfo<'a>> {
    message.tool_call_id.as_ref().and_then(|id| calls.get(id))
}

fn tool_name<'a>(message: &'a Message, calls: &HashMap<&ToolCallId, CallInfo<'a>>) -> &'a str {
    lookup(message, calls)
        .map(|info| info.call.name.as_str())
        .or(message.name.as_deref())
        .unwrap_or("tool")
}

/// Whether a tool result has already been replaced by a stub.
#[must_use]
pub fn is_pruned(message: &Message) -> bool {
    matches!(
        message.content.first(),
        Some(ContentPart::Text { text }) if text.starts_with(PRUNED_PREFIX)
    )
}

/// Successful file operations per path, in transcript order.
fn file_events<'a>(
    messages: &'a [Message],
    calls: &HashMap<&ToolCallId, CallInfo<'a>>,
) -> HashMap<String, Vec<FileEvent<'a>>> {
    let mut events: HashMap<String, Vec<FileEvent<'a>>> = HashMap::new();
    for message in messages {
        if message.role != Role::Tool || tool_result_is_error(message) {
            continue;
        }
        let Some(info) = lookup(message, calls) else { continue };
        for op in file_ops(info.call) {
            events.entry(op.path).or_default().push(FileEvent {
                sequence: info.sequence,
                kind: op.kind,
                partial: op.partial,
                arguments: &info.call.arguments,
            });
        }
    }
    events
}

/// Decides whether a read result was made redundant by later operations on
/// every file it covers.
fn superseded(info: &CallInfo<'_>, events: &HashMap<String, Vec<FileEvent<'_>>>) -> Option<Reason> {
    let ops = file_ops(info.call);
    if ops.is_empty() || ops.iter().any(|op| op.kind != FileOpKind::Read) {
        return None;
    }
    let mut reason = Reason::Superseded;
    for op in &ops {
        let later = events.get(&op.path)?.iter().filter(|event| event.sequence > info.sequence);
        let mut covered = false;
        for event in later {
            match event.kind {
                FileOpKind::Write | FileOpKind::Delete => {
                    covered = true;
                    reason = Reason::Stale;
                }
                FileOpKind::Read => {
                    covered |= !event.partial || *event.arguments == info.call.arguments;
                }
            }
        }
        if !covered {
            return None;
        }
    }
    Some(reason)
}

fn stubbed(original: &Message, stub: String, reason: Reason, original_tokens: u64) -> Message {
    let mut message = original.clone();
    message.content = vec![ContentPart::text(stub)];
    let note = json!({"reason": reason.label(), "original_tokens": original_tokens});
    match &mut message.metadata {
        Value::Object(fields) => {
            fields.insert("pruned".into(), note);
        }
        Value::Null => message.metadata = json!({"pruned": note}),
        _ => {}
    }
    message
}

fn stub_text(message: &Message, call: Option<&ToolCall>, reason: Reason) -> String {
    let name = call.map(|call| call.name.as_str()).or(message.name.as_deref()).unwrap_or("tool");
    let mut stub = format!("{PRUNED_PREFIX} {name}");
    if let Some(descriptor) = call.and_then(describe_call) {
        stub.push(' ');
        stub.push_str(&descriptor);
    }
    stub.push_str(" — ");
    let lines: usize = message
        .content
        .iter()
        .filter_map(ContentPart::as_text)
        .map(|text| text.lines().count())
        .sum();
    let images = message.content.iter().filter(|part| part.as_text().is_none()).count();
    stub.push_str(&group_thousands(lines));
    stub.push_str(if lines == 1 { " line" } else { " lines" });
    if images > 0 {
        stub.push_str(&format!(", {images} image{}", if images == 1 { "" } else { "s" }));
    }
    stub.push_str(match reason {
        Reason::Old => "; re-run the tool if needed]",
        Reason::Superseded => {
            ", superseded by a later read of the same file; use the later result]"
        }
        Reason::Stale => ", stale after a later edit of the file; re-read it if needed]",
    });
    stub
}

/// A short, single-line description of what a call operated on.
fn describe_call(call: &ToolCall) -> Option<String> {
    let ops = file_ops(call);
    if let Some(first) = ops.first() {
        let mut text = first.path.clone();
        if let Some(second) = ops.get(1) {
            text.push_str(", ");
            text.push_str(&second.path);
        }
        if ops.len() > 2 {
            text.push_str(&format!(" (+{} more)", ops.len() - 2));
        }
        return Some(excerpt(&text));
    }
    ["command", "cmd", "pattern", "query", "path", "url", "name"]
        .iter()
        .find_map(|key| call.arguments.get(key).and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .map(excerpt)
}

fn excerpt(text: &str) -> String {
    let mut out = String::new();
    for (count, ch) in text.trim().chars().enumerate() {
        if count == MAX_DESCRIPTOR_CHARS {
            out.push('…');
            break;
        }
        out.push(if ch.is_control() { ' ' } else { ch });
    }
    out
}

pub(crate) fn group_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        testkit::{call, random_transcript, result},
        tokens::estimate_messages,
        transcript::validate_transcript,
    };

    fn big(lines: usize) -> String {
        "    let value = compute(input, &mut state)?;\n".repeat(lines)
    }

    /// `steps` single-call read steps over distinct files, then a final answer.
    fn reads(steps: usize, lines: usize) -> Vec<Message> {
        let mut messages = vec![Message::user("survey the code")];
        for step in 0..steps {
            let id = format!("c{step}");
            messages.push(Message::assistant("").with_tool_calls(vec![call(
                &id,
                "read_file",
                json!({"path": format!("src/file_{step}.rs")}),
            )]));
            messages.push(result(&id, "read_file", big(lines), false));
        }
        messages.push(Message::assistant("done"));
        messages
    }

    fn config() -> PruneConfig {
        PruneConfig {
            protect_recent_tokens: 0,
            protect_recent_turns: 1,
            min_result_tokens: 20,
            min_savings_tokens: 0,
            ..PruneConfig::default()
        }
    }

    #[test]
    fn stub_names_the_tool_argument_and_size() {
        let mut messages = reads(2, 1_234);
        let report = prune_tool_results(&mut messages, &config(), None);
        assert_eq!(
            messages[2].text(),
            "[tool output pruned: read_file src/file_0.rs — 1,234 lines; re-run the tool if needed]"
        );
        assert_eq!(report.pruned, 2);
        assert_eq!(report.deduplicated, 0);
        assert_eq!(report.first_modified, Some(2));
        assert_eq!(report.tokens_after, estimate_messages(&messages));
        assert!(report.tokens_saved() > 20_000);
        assert_eq!(messages[2].metadata["pruned"]["reason"], "old");
        assert_eq!(messages[2].metadata["is_error"], false);
        assert!(messages[2].metadata["pruned"]["original_tokens"].as_u64().unwrap() > 10_000);
        assert_eq!(validate_transcript(&messages), Ok(()));
    }

    #[test]
    fn recent_token_window_is_kept_intact() {
        let mut messages = reads(6, 100);
        let per_result = estimate_message(&messages[2]);
        let config = PruneConfig { protect_recent_tokens: per_result * 2, ..config() };
        let report = prune_tool_results(&mut messages, &config, None);
        // The two most recent results fill the window; the four before go.
        assert_eq!(report.pruned, 4);
        assert!(is_pruned(&messages[2]) && is_pruned(&messages[8]));
        assert!(!is_pruned(&messages[10]) && !is_pruned(&messages[12]));
    }

    #[test]
    fn default_window_protects_small_sessions_entirely() {
        let mut messages = reads(10, 50);
        let before = messages.clone();
        let report = prune_tool_results(&mut messages, &PruneConfig::default(), None);
        assert!(report.is_noop());
        assert_eq!(report.tokens_saved(), 0);
        assert_eq!(messages, before);
    }

    #[test]
    fn recent_turns_are_never_touched() {
        let mut messages = reads(5, 100);
        let config = PruneConfig { protect_recent_turns: 3, ..config() };
        prune_tool_results(&mut messages, &config, None);
        // Turns from the end: final answer, read 4, read 3.
        assert!(!is_pruned(&messages[10]) && !is_pruned(&messages[8]));
        assert!(is_pruned(&messages[6]) && is_pruned(&messages[2]));

        let mut all = reads(5, 100);
        let untouched = all.clone();
        let config = PruneConfig { protect_recent_turns: 99, ..config };
        assert!(prune_tool_results(&mut all, &config, None).is_noop());
        assert_eq!(all, untouched);

        let mut none = reads(2, 100);
        let config = PruneConfig { protect_recent_turns: 0, ..config };
        assert_eq!(prune_tool_results(&mut none, &config, None).pruned, 2);
    }

    #[test]
    fn target_prunes_largest_first_and_stops_early() {
        let mut messages = vec![Message::user("go")];
        for (step, lines) in [50_usize, 400, 100, 300].into_iter().enumerate() {
            let id = format!("c{step}");
            messages.push(Message::assistant("").with_tool_calls(vec![call(
                &id,
                "run_command",
                json!({"command": format!("make step-{step}")}),
            )]));
            messages.push(result(&id, "run_command", big(lines), false));
        }
        messages.push(Message::assistant("done"));
        let total = estimate_messages(&messages);
        let largest = estimate_message(&messages[4]);
        let mut one = messages.clone();
        let report = prune_tool_results(&mut one, &config(), Some(total - largest / 2));
        assert_eq!(report.pruned, 1);
        assert!(is_pruned(&one[4]));
        assert!(one[4].text().contains("run_command make step-1 — 400 lines"));

        let mut two = messages.clone();
        let report = prune_tool_results(&mut two, &config(), Some(total - largest - 10));
        assert_eq!(report.pruned, 2);
        assert!(is_pruned(&two[4]) && is_pruned(&two[8]) && !is_pruned(&two[6]));

        let mut already_under = messages.clone();
        assert!(prune_tool_results(&mut already_under, &config(), Some(total)).is_noop());
    }

    #[test]
    fn target_accounts_for_the_size_of_the_stubs() {
        let messages = reads(30, 12);
        let total = estimate_messages(&messages);
        for target in [total - 500, total - 1_500, total - 2_500] {
            let mut pruned = messages.clone();
            let report = prune_tool_results(&mut pruned, &config(), Some(target));
            assert!(report.tokens_after <= target, "target {target}: {report:?}");
            assert_eq!(report.tokens_after, estimate_messages(&pruned));
        }
    }

    #[test]
    fn protected_tools_and_small_results_survive() {
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![
                call("t", "todo_write", json!({"todos": []})),
                call("s", "skill", json!({"name": "debugging"})),
                call("k", "skills_search", json!({"query": "x"})),
                call("r", "read_file", json!({"path": "tiny.rs"})),
            ]),
            result("t", "todo_write", big(200), false),
            result("s", "skill", big(200), false),
            result("k", "skills_search", big(200), false),
            result("r", "read_file", "fn main() {}", false),
            Message::assistant("ok"),
        ];
        let report = prune_tool_results(&mut messages, &config(), None);
        assert_eq!(report.pruned, 1);
        assert!(!is_pruned(&messages[2]) && !is_pruned(&messages[3]) && !is_pruned(&messages[5]));
        assert!(is_pruned(&messages[4]));
        assert!(messages[4].text().contains("skills_search x — 200 lines"));
    }

    #[test]
    fn errors_after_the_last_user_message_are_kept() {
        let mut messages = vec![
            Message::user("first"),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "run_command",
                json!({"command": "make"}),
            )]),
            result("a", "run_command", big(100), true),
            Message::user("second"),
            Message::assistant("").with_tool_calls(vec![call(
                "b",
                "run_command",
                json!({"command": "make"}),
            )]),
            result("b", "run_command", big(100), true),
            Message::assistant("").with_tool_calls(vec![call(
                "c",
                "run_command",
                json!({"command": "ls"}),
            )]),
            result("c", "run_command", big(100), false),
            Message::assistant("still failing"),
        ];
        let report = prune_tool_results(&mut messages, &config(), None);
        assert_eq!(report.pruned, 2);
        assert!(is_pruned(&messages[2]), "errors from earlier user turns may go");
        assert!(!is_pruned(&messages[5]), "errors in the current user turn stay");
        assert!(is_pruned(&messages[7]));
        assert_eq!(messages[2].metadata["is_error"], true);
    }

    #[test]
    fn later_full_read_supersedes_earlier_reads_inside_the_window() {
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "read_file",
                json!({"path": "a.rs"}),
            )]),
            result("a", "read_file", big(100), false),
            Message::assistant("").with_tool_calls(vec![call(
                "b",
                "read_file",
                json!({"path": "a.rs", "offset": 1, "limit": 50}),
            )]),
            result("b", "read_file", big(50), false),
            Message::assistant("").with_tool_calls(vec![call(
                "c",
                "read_file",
                json!({"path": "./a.rs"}),
            )]),
            result("c", "read_file", big(100), false),
            Message::assistant("ok"),
        ];
        let config = PruneConfig { protect_recent_tokens: u64::MAX, ..config() };
        let report = prune_tool_results(&mut messages, &config, None);
        assert_eq!((report.pruned, report.deduplicated), (0, 2));
        assert_eq!(
            messages[2].text(),
            "[tool output pruned: read_file a.rs — 100 lines, superseded by a later read of the \
             same file; use the later result]"
        );
        assert!(is_pruned(&messages[4]));
        assert!(!is_pruned(&messages[6]));
        assert_eq!(messages[2].metadata["pruned"]["reason"], "superseded");
    }

    #[test]
    fn partial_reads_only_supersede_identical_requests() {
        let range = json!({"path": "a.rs", "offset": 10, "limit": 40});
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "read_file",
                json!({"path": "a.rs"}),
            )]),
            result("a", "read_file", big(100), false),
            Message::assistant("").with_tool_calls(vec![call("b", "read_file", range.clone())]),
            result("b", "read_file", big(40), false),
            Message::assistant("").with_tool_calls(vec![call("c", "read_file", range)]),
            result("c", "read_file", big(40), false),
            Message::assistant("ok"),
        ];
        let config = PruneConfig { protect_recent_tokens: u64::MAX, ..config() };
        let report = prune_tool_results(&mut messages, &config, None);
        assert_eq!(report.deduplicated, 1);
        assert!(!is_pruned(&messages[2]), "a range read does not replace a full read");
        assert!(is_pruned(&messages[4]), "an identical range read does");
    }

    #[test]
    fn later_edit_makes_a_read_stale_unless_the_edit_failed() {
        let build = |edit_failed: bool| {
            vec![
                Message::user("go"),
                Message::assistant("")
                    .with_tool_calls(vec![call("a", "read_file", json!({"path": "a.rs"}))]),
                result("a", "read_file", big(100), false),
                Message::assistant("").with_tool_calls(vec![call(
                    "b",
                    "apply_patch",
                    json!({"patch": "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** End Patch"}),
                )]),
                result("b", "apply_patch", "applied", edit_failed),
                Message::assistant("ok"),
            ]
        };
        let config = PruneConfig { protect_recent_tokens: u64::MAX, ..config() };
        let mut edited = build(false);
        let report = prune_tool_results(&mut edited, &config, None);
        assert_eq!(report.deduplicated, 1);
        assert_eq!(
            edited[2].text(),
            "[tool output pruned: read_file a.rs — 100 lines, stale after a later edit of the \
             file; re-read it if needed]"
        );
        let mut failed = build(true);
        assert!(prune_tool_results(&mut failed, &config, None).is_noop());
    }

    #[test]
    fn multi_file_reads_need_every_file_superseded() {
        let both = json!({"files": [{"path": "a.rs"}, {"path": "b.rs"}]});
        let build = |second: &str| {
            vec![
                Message::user("go"),
                Message::assistant("").with_tool_calls(vec![call("m", "read_files", both.clone())]),
                result("m", "read_files", big(100), false),
                Message::assistant("").with_tool_calls(vec![
                    call("a", "read_file", json!({"path": "a.rs"})),
                    call("b", "read_file", json!({"path": second})),
                ]),
                result("a", "read_file", big(50), false),
                result("b", "read_file", big(50), false),
                Message::assistant("ok"),
            ]
        };
        let config = PruneConfig { protect_recent_tokens: u64::MAX, ..config() };
        let mut partial = build("c.rs");
        assert!(prune_tool_results(&mut partial, &config, None).is_noop());
        let mut full = build("b.rs");
        let report = prune_tool_results(&mut full, &config, None);
        assert_eq!(report.deduplicated, 1);
        assert!(full[2].text().contains("read_files a.rs, b.rs — 100 lines, superseded"));
    }

    #[test]
    fn deduplication_can_be_disabled_and_respects_recent_turns() {
        let build = || {
            vec![
                Message::user("go"),
                Message::assistant("").with_tool_calls(vec![call(
                    "a",
                    "read_file",
                    json!({"path": "a.rs"}),
                )]),
                result("a", "read_file", big(100), false),
                Message::assistant("").with_tool_calls(vec![call(
                    "b",
                    "read_file",
                    json!({"path": "a.rs"}),
                )]),
                result("b", "read_file", big(100), false),
            ]
        };
        let mut disabled = build();
        let config =
            PruneConfig { protect_recent_tokens: u64::MAX, deduplicate: false, ..config() };
        assert!(prune_tool_results(&mut disabled, &config, None).is_noop());

        let mut protected = build();
        let config = PruneConfig {
            protect_recent_tokens: u64::MAX,
            protect_recent_turns: 2,
            min_savings_tokens: 0,
            ..PruneConfig::default()
        };
        assert!(prune_tool_results(&mut protected, &config, None).is_noop());
    }

    #[test]
    fn images_are_dropped_and_counted_in_the_stub() {
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "screenshot",
                json!({"url": "http://localhost"}),
            )]),
            result("a", "screenshot", "captured", false),
            Message::assistant("ok"),
        ];
        messages[2]
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        prune_tool_results(&mut messages, &config(), None);
        assert_eq!(
            messages[2].text(),
            "[tool output pruned: screenshot http://localhost — 1 line, 1 image; re-run the tool \
             if needed]"
        );
        assert_eq!(messages[2].content.len(), 1);
    }

    #[test]
    fn long_and_multiline_arguments_are_abbreviated() {
        let command = format!("echo start\n{}", "x".repeat(400));
        let mut messages = vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "run_command",
                json!({"command": command}),
            )]),
            result("a", "run_command", big(100), false),
            Message::assistant("ok"),
        ];
        prune_tool_results(&mut messages, &config(), None);
        let stub = messages[2].text();
        assert!(stub.starts_with("[tool output pruned: run_command echo start xxx"));
        assert!(stub.contains('…'));
        assert!(!stub.contains('\n'));
        assert!(stub.chars().count() < 200);
    }

    #[test]
    fn orphan_results_and_unusual_metadata_are_handled() {
        let mut orphan = Message::tool("nobody".into(), "mystery", big(100));
        orphan.metadata = json!("opaque");
        let mut unnamed = Message::tool("nobody-2".into(), "x", big(100));
        unnamed.name = None;
        unnamed.metadata = Value::Null;
        let mut messages = vec![Message::user("go"), orphan, unnamed, Message::assistant("ok")];
        let report = prune_tool_results(&mut messages, &config(), None);
        assert_eq!(report.pruned, 2);
        assert!(messages[1].text().starts_with("[tool output pruned: mystery — 100 lines"));
        assert_eq!(messages[1].metadata, json!("opaque"));
        assert!(messages[2].text().starts_with("[tool output pruned: tool — 100 lines"));
        assert_eq!(messages[2].metadata["pruned"]["reason"], "old");
    }

    #[test]
    fn passes_below_the_minimum_savings_change_nothing() {
        let build = || reads(3, 100);
        let per_result = estimate_message(&build()[2]);
        let mut skipped = build();
        let untouched = skipped.clone();
        let config = PruneConfig { min_savings_tokens: per_result * 3, ..config() };
        let report = prune_tool_results(&mut skipped, &config, None);
        assert!(report.is_noop());
        assert_eq!(report.tokens_after, report.tokens_before);
        assert_eq!(skipped, untouched);

        let mut applied = build();
        let config = PruneConfig { min_savings_tokens: per_result, ..config };
        assert_eq!(prune_tool_results(&mut applied, &config, None).pruned, 3);
    }

    #[test]
    fn empty_transcript_is_a_noop() {
        let report = prune_tool_results(&mut [], &PruneConfig::default(), Some(0));
        assert_eq!(report, PruneReport::default());
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1_000), "1,000");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn random_transcripts_keep_every_invariant() {
        for seed in 0..300_u64 {
            let original = random_transcript(seed, 60);
            let mut rng = fastrand::Rng::with_seed(seed ^ 0x9E37_79B9);
            let config = PruneConfig {
                protect_recent_tokens: rng.u64(0..30_000),
                protect_recent_turns: rng.usize(0..5),
                min_result_tokens: rng.u64(1..300),
                deduplicate: rng.bool(),
                min_savings_tokens: if rng.bool() { 0 } else { rng.u64(0..20_000) },
                ..PruneConfig::default()
            };
            let before = estimate_messages(&original);
            let target = if rng.bool() { Some(rng.u64(0..=before)) } else { None };

            let mut pruned = original.clone();
            let report = prune_tool_results(&mut pruned, &config, target);
            assert_eq!(validate_transcript(&pruned), Ok(()), "seed {seed}");
            assert_eq!(pruned.len(), original.len());
            assert_eq!(report.tokens_before, before);
            assert_eq!(report.tokens_after, estimate_messages(&pruned), "seed {seed}");
            assert!(report.tokens_after <= report.tokens_before);

            let recent = recent_turns_start(&original, config.protect_recent_turns);
            let mut changed = 0;
            for (index, (old, new)) in original.iter().zip(&pruned).enumerate() {
                assert_eq!(old.id, new.id);
                assert_eq!(old.role, new.role);
                assert_eq!(old.tool_call_id, new.tool_call_id);
                assert_eq!(old.tool_calls, new.tool_calls);
                if old == new {
                    continue;
                }
                changed += 1;
                assert_eq!(old.role, Role::Tool, "seed {seed}: only tool results change");
                assert!(index < recent, "seed {seed}: recent turn {index} was modified");
                assert!(is_pruned(new));
                assert_ne!(old.name.as_deref(), Some("todo_write"));
                assert!(report.first_modified.is_some_and(|first| first <= index));
            }
            assert_eq!(changed, report.pruned + report.deduplicated, "seed {seed}");
            assert_eq!(report.is_noop(), changed == 0);
            assert!(changed == 0 || report.tokens_saved() >= config.min_savings_tokens);

            // Deterministic for identical input.
            let mut again = original.clone();
            assert_eq!(prune_tool_results(&mut again, &config, target), report);
            assert_eq!(again, pruned);

            // Idempotent once nothing more is eligible.
            let mut full = original.clone();
            prune_tool_results(&mut full, &config, None);
            let settled = full.clone();
            assert!(prune_tool_results(&mut full, &config, None).is_noop(), "seed {seed}");
            assert_eq!(full, settled);
        }
    }
}
