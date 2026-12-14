//! Choosing where a transcript is split into a summarised head and a
//! verbatim tail.

use harness_core::{Message, Role};

use crate::tokens::estimate_message;

/// How a transcript is partitioned for compaction.
///
/// `messages[..prefix_end]` are leading system messages and stay in place,
/// `messages[prefix_end..cut]` is the head to summarise, and
/// `messages[cut..]` is the tail kept verbatim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CutPoint {
    /// End of the pinned system prefix.
    pub prefix_end: usize,
    /// First message of the verbatim tail.
    pub cut: usize,
}

/// Picks the cut for a compaction, or `None` when there is no head to
/// summarise.
///
/// The tail is grown backwards from the end one *step* at a time — a step is
/// an assistant message together with the tool results that follow it, or any
/// other single message — for as long as it stays within
/// `keep_recent_tokens`. A cut therefore never lands between a tool call and
/// its result. The most recent step is always kept, even when it alone
/// exceeds the budget: the model must see what it just did.
#[must_use]
pub fn choose_cut(messages: &[Message], keep_recent_tokens: u64) -> Option<CutPoint> {
    let prefix_end = messages.iter().take_while(|message| message.role == Role::System).count();
    let mut cut = messages.len();
    let mut tail_tokens = 0_u64;
    for index in (prefix_end..messages.len()).rev() {
        tail_tokens = tail_tokens.saturating_add(estimate_message(&messages[index]));
        // A tool result belongs to the step of the assistant message before
        // it; only a non-tool message can start a tail. Stray tool messages
        // at the very start of the head are swept into the tail's first step
        // rather than ever being separated from a call.
        if messages[index].role == Role::Tool {
            continue;
        }
        if cut != messages.len() && tail_tokens > keep_recent_tokens {
            break;
        }
        cut = index;
    }
    (cut > prefix_end && cut < messages.len()).then_some(CutPoint { prefix_end, cut })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        testkit::{call, random_transcript, result},
        transcript::validate_transcript,
    };

    fn transcript() -> Vec<Message> {
        vec![
            Message::system("system"),
            Message::user("first request"),
            Message::assistant("").with_tool_calls(vec![
                call("a", "read_file", json!({"path": "a.rs"})),
                call("b", "read_file", json!({"path": "b.rs"})),
            ]),
            result("a", "read_file", "alpha\n".repeat(200), false),
            result("b", "read_file", "beta\n".repeat(200), false),
            Message::assistant("first answer"),
            Message::user("second request"),
            Message::assistant("").with_tool_calls(vec![call(
                "c",
                "run_command",
                json!({"command": "make"}),
            )]),
            result("c", "run_command", "ok\n".repeat(50), false),
            Message::assistant("second answer"),
        ]
    }

    #[test]
    fn zero_budget_keeps_only_the_last_step() {
        assert_eq!(choose_cut(&transcript(), 0), Some(CutPoint { prefix_end: 1, cut: 9 }));
    }

    #[test]
    fn tail_grows_by_whole_steps_within_budget() {
        let messages = transcript();
        let last_two: u64 = messages[7..].iter().map(estimate_message).sum();
        assert_eq!(choose_cut(&messages, last_two), Some(CutPoint { prefix_end: 1, cut: 7 }));
        // One token short of the tool step: it is left in the head whole.
        assert_eq!(choose_cut(&messages, last_two - 1), Some(CutPoint { prefix_end: 1, cut: 9 }));
        let with_user = last_two + estimate_message(&messages[6]);
        assert_eq!(choose_cut(&messages, with_user), Some(CutPoint { prefix_end: 1, cut: 6 }));
    }

    #[test]
    fn never_cuts_between_a_call_and_its_results() {
        let messages = transcript();
        for budget in 0..2_000 {
            if let Some(point) = choose_cut(&messages, budget) {
                assert_ne!(messages[point.cut].role, Role::Tool, "budget {budget}");
                assert_eq!(validate_transcript(&messages[point.cut..]), Ok(()));
                assert_eq!(validate_transcript(&messages[..point.cut]), Ok(()));
            }
        }
    }

    #[test]
    fn nothing_to_summarise_yields_none() {
        assert_eq!(choose_cut(&[], 100), None);
        assert_eq!(choose_cut(&[Message::system("only")], 100), None);
        assert_eq!(choose_cut(&[Message::system("s"), Message::user("one step")], 0), None);
        assert_eq!(choose_cut(&transcript(), u64::MAX), None);
    }

    #[test]
    fn oversized_last_step_is_still_kept() {
        let mut messages = transcript();
        messages.truncate(5);
        assert_eq!(choose_cut(&messages, 10), Some(CutPoint { prefix_end: 1, cut: 2 }));
    }

    #[test]
    fn dangling_calls_and_stray_results_stay_with_their_step() {
        let mut dangling = transcript();
        dangling.push(Message::assistant("").with_tool_calls(vec![call(
            "d",
            "run_command",
            json!({"command": "ls"}),
        )]));
        assert_eq!(choose_cut(&dangling, 0), Some(CutPoint { prefix_end: 1, cut: 10 }));

        let stray = vec![
            result("x", "read_file", "orphan", false),
            Message::user("hello"),
            result("y", "read_file", "orphan", false),
        ];
        assert_eq!(choose_cut(&stray, 0), Some(CutPoint { prefix_end: 0, cut: 1 }));
        let only_tools = vec![result("x", "read_file", "orphan", false)];
        assert_eq!(choose_cut(&only_tools, 0), None);
    }

    #[test]
    fn random_transcripts_split_into_two_valid_halves() {
        for seed in 0..300_u64 {
            let messages = random_transcript(seed, 50);
            let budget = fastrand::Rng::with_seed(seed).u64(0..40_000);
            let Some(point) = choose_cut(&messages, budget) else { continue };
            assert!(point.prefix_end < point.cut && point.cut < messages.len());
            assert!(messages[..point.prefix_end].iter().all(|m| m.role == Role::System));
            assert_eq!(validate_transcript(&messages[..point.cut]), Ok(()), "seed {seed}");
            assert_eq!(validate_transcript(&messages[point.cut..]), Ok(()), "seed {seed}");
            let tail: u64 = messages[point.cut..].iter().map(estimate_message).sum();
            let first_step_end = (point.cut + 1..messages.len())
                .find(|&index| messages[index].role != Role::Tool)
                .unwrap_or(messages.len());
            // Within budget unless the tail is the single mandatory step.
            assert!(tail <= budget || first_step_end == messages.len(), "seed {seed}");
        }
    }
}
