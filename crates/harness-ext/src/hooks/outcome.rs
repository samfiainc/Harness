//! The hook protocol: how one hook's exit status and output are interpreted,
//! and how the results of several hooks merge into one outcome.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::HookEventName;
use crate::{
    Scope,
    fsutil::{one_line, truncate_str},
};

/// Most bytes of additional context one event may add to the conversation.
pub const MAX_ADDITIONAL_CONTEXT_BYTES: usize = 64 * 1024;
/// Most bytes of one hook's reason fed back to the model.
pub const MAX_REASON_BYTES: usize = 16 * 1024;

/// What a hook wants done with the action it was consulted about.
///
/// Ordered by strength: when hooks disagree the strongest decision wins, so
/// one `Block` overrides any number of approvals.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookDecision {
    /// Proceed without asking the user.
    Approve,
    /// Ask the user to confirm.
    Ask,
    /// Do not proceed; the reason goes back to the model.
    Block,
}

/// How a hook process ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HookStatus {
    /// Exited normally with this status code.
    Exited(i32),
    /// Killed by a signal it did not handle.
    Signaled,
    /// Killed because it exceeded its timeout.
    TimedOut,
    /// Killed because the run was cancelled.
    Cancelled,
    /// Never started.
    SpawnFailed(String),
}

/// The record of one hook execution.
#[derive(Clone, Debug, PartialEq)]
pub struct HookRun {
    pub command: String,
    pub scope: Scope,
    pub status: HookStatus,
    pub duration: Duration,
    /// Captured standard output, at most the runner's output limit.
    pub stdout: String,
    /// Captured standard error, at most the runner's output limit.
    pub stderr: String,
    /// Whether either stream produced more than was captured.
    pub output_truncated: bool,
    pub decision: Option<HookDecision>,
    pub reason: Option<String>,
    pub additional_context: Option<String>,
    pub updated_input: Option<Value>,
    /// A non-blocking problem with this hook, shown to the user.
    pub warning: Option<String>,
}

impl HookRun {
    #[must_use]
    pub fn new(command: &str, scope: Scope, status: HookStatus) -> Self {
        Self {
            command: command.to_owned(),
            scope,
            status,
            duration: Duration::ZERO,
            stdout: String::new(),
            stderr: String::new(),
            output_truncated: false,
            decision: None,
            reason: None,
            additional_context: None,
            updated_input: None,
            warning: None,
        }
    }

    /// Apply the hook protocol to this run's status and captured output.
    ///
    /// - exit 0: success. Standard output may be a JSON object with
    ///   `decision` (`approve`, `block`, or `ask`), `reason`,
    ///   `additionalContext`, and `updatedInput`. For `UserPromptSubmit` and
    ///   `SessionStart`, non-JSON output is itself additional context.
    /// - exit 2: block; standard error is the reason given to the model.
    /// - anything else: a non-blocking warning.
    pub fn interpret(&mut self, event: HookEventName) {
        let label = one_line(&self.command, 80);
        match &self.status {
            HookStatus::Exited(0) => self.interpret_success(event, &label),
            HookStatus::Exited(2) => {
                let stderr = self.stderr.trim();
                self.decision = Some(HookDecision::Block);
                self.reason = Some(if stderr.is_empty() {
                    format!("hook `{label}` blocked this action without giving a reason")
                } else {
                    truncate_str(stderr, MAX_REASON_BYTES).to_owned()
                });
            }
            HookStatus::Exited(code) => {
                let detail = one_line(&self.stderr, 200);
                let separator = if detail.is_empty() { "" } else { ": " };
                self.warning =
                    Some(format!("hook `{label}` exited with status {code}{separator}{detail}"));
            }
            HookStatus::Signaled => {
                self.warning = Some(format!("hook `{label}` was terminated by a signal"));
            }
            HookStatus::TimedOut => {
                self.warning = Some(format!("hook `{label}` timed out and was killed"));
            }
            HookStatus::Cancelled => {}
            HookStatus::SpawnFailed(error) => {
                self.warning = Some(format!("hook `{label}` could not be started: {error}"));
            }
        }
    }

    fn interpret_success(&mut self, event: HookEventName, label: &str) {
        let stdout = self.stdout.trim();
        if stdout.is_empty() {
            return;
        }
        let plain_is_context =
            matches!(event, HookEventName::UserPromptSubmit | HookEventName::SessionStart);
        if !stdout.starts_with('{') {
            if plain_is_context {
                self.additional_context = Some(stdout.to_owned());
            }
            return;
        }
        let output = match serde_json::from_str::<Value>(stdout) {
            Ok(output) => output,
            Err(error) => {
                self.warning = Some(if self.output_truncated {
                    format!(
                        "hook `{label}` printed more JSON than the output limit; it was ignored"
                    )
                } else {
                    format!("hook `{label}` printed invalid JSON, which was ignored: {error}")
                });
                return;
            }
        };
        // Claude Code nests some fields under `hookSpecificOutput`; accept
        // them there too so existing hooks work unchanged.
        let specific = output.get("hookSpecificOutput");
        let field = |name: &str| output.get(name).or_else(|| specific.and_then(|s| s.get(name)));
        let text = |name: &str| {
            field(name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        };

        let decision = text("decision").or_else(|| text("permissionDecision"));
        self.decision = match decision {
            None => None,
            Some("approve" | "allow") => Some(HookDecision::Approve),
            Some("ask") => Some(HookDecision::Ask),
            Some("block" | "deny") => Some(HookDecision::Block),
            Some(other) => {
                self.warning = Some(format!(
                    "hook `{label}` returned unknown decision `{other}`; expected approve, block, or ask"
                ));
                None
            }
        };
        if output.get("continue") == Some(&Value::Bool(false)) {
            self.decision = Some(HookDecision::Block);
        }
        self.reason = text("reason")
            .or_else(|| text("permissionDecisionReason"))
            .or_else(|| text("stopReason"))
            .map(|reason| truncate_str(reason, MAX_REASON_BYTES).to_owned());
        if self.decision == Some(HookDecision::Block) && self.reason.is_none() {
            self.reason =
                Some(format!("hook `{label}` blocked this action without giving a reason"));
        }
        self.additional_context = text("additionalContext").map(str::to_owned);
        match field("updatedInput") {
            None | Some(Value::Null) => {}
            Some(input @ Value::Object(_)) if event == HookEventName::PreToolUse => {
                self.updated_input = Some(input.clone());
            }
            Some(_) => {
                self.warning = Some(format!(
                    "hook `{label}` returned `updatedInput`, which is only honoured as a JSON \
                     object on PreToolUse; it was ignored"
                ));
            }
        }
    }
}

/// The merged result of every hook that ran for one event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HookOutcome {
    /// The strongest decision any hook made (`Block` > `Ask` > `Approve`), or
    /// `None` when no hook expressed one and the action should proceed under
    /// the normal permission rules.
    pub decision: Option<HookDecision>,
    /// Reasons from the hooks that made the winning decision, one per line.
    pub reason: Option<String>,
    /// Text hooks asked to add to the conversation, in configuration order.
    pub additional_context: Vec<String>,
    /// Replacement tool input from a `PreToolUse` hook. Never set when the
    /// outcome is a block.
    pub updated_input: Option<Value>,
    /// Non-blocking problems to show the user.
    pub warnings: Vec<String>,
    /// Whether the run was cancelled before every hook finished. A cancelled
    /// outcome carries no decision.
    pub cancelled: bool,
    /// Every hook execution, in configuration order.
    pub runs: Vec<HookRun>,
}

impl HookOutcome {
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        self.decision == Some(HookDecision::Block)
    }

    /// The text to give the model when the action was blocked.
    #[must_use]
    pub fn block_feedback(&self) -> Option<&str> {
        self.is_blocked().then(|| self.reason.as_deref().unwrap_or("blocked by a hook"))
    }

    /// Merge runs, which must be in configuration order.
    ///
    /// The merge depends only on that order, never on which process finished
    /// first, so the same hooks always produce the same outcome.
    #[must_use]
    pub fn merge(runs: Vec<HookRun>) -> Self {
        let mut outcome = Self { runs, ..Self::default() };
        outcome.cancelled = outcome.runs.iter().any(|run| run.status == HookStatus::Cancelled);
        outcome.warnings = outcome.runs.iter().filter_map(|run| run.warning.clone()).collect();
        if outcome.cancelled {
            return outcome;
        }
        outcome.decision = outcome.runs.iter().filter_map(|run| run.decision).max();
        let reasons: Vec<&str> = outcome
            .runs
            .iter()
            .filter(|run| run.decision.is_some() && run.decision == outcome.decision)
            .filter_map(|run| run.reason.as_deref())
            .collect();
        outcome.reason = (!reasons.is_empty()).then(|| reasons.join("\n"));

        let mut budget = MAX_ADDITIONAL_CONTEXT_BYTES;
        for context in outcome.runs.iter().filter_map(|run| run.additional_context.as_deref()) {
            if context.len() > budget {
                outcome.warnings.push(format!(
                    "hook context beyond {MAX_ADDITIONAL_CONTEXT_BYTES} bytes was dropped"
                ));
                let kept = truncate_str(context, budget);
                if !kept.is_empty() {
                    outcome.additional_context.push(kept.to_owned());
                }
                break;
            }
            budget -= context.len();
            outcome.additional_context.push(context.to_owned());
        }

        if !outcome.is_blocked() {
            let mut inputs = outcome.runs.iter().filter_map(|run| run.updated_input.as_ref());
            if let Some(first) = inputs.next() {
                if inputs.any(|other| other != first) {
                    outcome.warnings.push(
                        "several hooks rewrote the tool input differently; the first one in \
                         configuration order was used"
                            .to_owned(),
                    );
                }
                outcome.updated_input = Some(first.clone());
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run(event: HookEventName, status: HookStatus, stdout: &str, stderr: &str) -> HookRun {
        let mut run = HookRun::new("check.sh --flag", Scope::User, status);
        run.stdout = stdout.to_owned();
        run.stderr = stderr.to_owned();
        run.interpret(event);
        run
    }

    fn ok(event: HookEventName, stdout: &str) -> HookRun {
        run(event, HookStatus::Exited(0), stdout, "")
    }

    const PRE: HookEventName = HookEventName::PreToolUse;

    #[test]
    fn silent_success_expresses_nothing() {
        let run = ok(PRE, "  \n");
        assert_eq!((run.decision, &run.reason, &run.warning), (None, &None, &None));
        // Plain output is context only for prompt and session events.
        assert_eq!(ok(PRE, "formatted 3 files").additional_context, None);
        assert_eq!(
            ok(HookEventName::UserPromptSubmit, " branch: main \n").additional_context.as_deref(),
            Some("branch: main")
        );
        assert!(ok(HookEventName::SessionStart, "hi").additional_context.is_some());
    }

    #[test]
    fn json_output_sets_decision_reason_context_and_input() {
        let run = ok(
            PRE,
            r#"{"decision": "approve", "reason": "safe", "additionalContext": "ctx",
                "updatedInput": {"path": "b.rs"}}"#,
        );
        assert_eq!(run.decision, Some(HookDecision::Approve));
        assert_eq!(run.reason.as_deref(), Some("safe"));
        assert_eq!(run.additional_context.as_deref(), Some("ctx"));
        assert_eq!(run.updated_input, Some(json!({"path": "b.rs"})));
        assert_eq!(run.warning, None);

        assert_eq!(ok(PRE, r#"{"decision": "ask"}"#).decision, Some(HookDecision::Ask));
        let block = ok(PRE, r#"{"decision": "block"}"#);
        assert_eq!(block.decision, Some(HookDecision::Block));
        assert!(block.reason.unwrap().contains("without giving a reason"));
    }

    #[test]
    fn accepts_claude_code_aliases() {
        let run = ok(
            PRE,
            r#"{"hookSpecificOutput": {"permissionDecision": "deny",
                "permissionDecisionReason": "no", "additionalContext": "c",
                "updatedInput": {"a": 1}}}"#,
        );
        assert_eq!(run.decision, Some(HookDecision::Block));
        assert_eq!(run.reason.as_deref(), Some("no"));
        assert_eq!(run.additional_context.as_deref(), Some("c"));
        assert_eq!(run.updated_input, Some(json!({"a": 1})));
        assert_eq!(
            ok(PRE, r#"{"permissionDecision": "allow"}"#).decision,
            Some(HookDecision::Approve)
        );

        let stop = ok(HookEventName::Stop, r#"{"continue": false, "stopReason": "tests fail"}"#);
        assert_eq!(stop.decision, Some(HookDecision::Block));
        assert_eq!(stop.reason.as_deref(), Some("tests fail"));
    }

    #[test]
    fn malformed_output_warns_without_blocking() {
        let invalid = ok(PRE, "{not json");
        assert_eq!(invalid.decision, None);
        assert!(invalid.warning.unwrap().contains("invalid JSON"));

        let unknown = ok(PRE, r#"{"decision": "maybe"}"#);
        assert_eq!(unknown.decision, None);
        assert!(unknown.warning.unwrap().contains("unknown decision `maybe`"));

        let wrong_event = ok(HookEventName::PostToolUse, r#"{"updatedInput": {"a": 1}}"#);
        assert_eq!(wrong_event.updated_input, None);
        assert!(wrong_event.warning.is_some());
        let wrong_type = ok(PRE, r#"{"updatedInput": "str"}"#);
        assert_eq!(wrong_type.updated_input, None);
        assert!(wrong_type.warning.is_some());

        let mut truncated = HookRun::new("big", Scope::User, HookStatus::Exited(0));
        truncated.stdout = "{\"additionalContext\": \"aaaa".into();
        truncated.output_truncated = true;
        truncated.interpret(PRE);
        assert!(truncated.warning.unwrap().contains("output limit"));
    }

    #[test]
    fn exit_two_blocks_with_stderr() {
        let blocked =
            run(PRE, HookStatus::Exited(2), r#"{"decision": "approve"}"#, " no rm -rf \n");
        assert_eq!(blocked.decision, Some(HookDecision::Block));
        assert_eq!(blocked.reason.as_deref(), Some("no rm -rf"));
        let silent = run(PRE, HookStatus::Exited(2), "", "");
        assert!(silent.reason.unwrap().contains("`check.sh --flag` blocked"));
    }

    #[test]
    fn other_failures_are_warnings() {
        let failed = run(PRE, HookStatus::Exited(1), "", "boom\ntrace");
        assert_eq!(failed.decision, None);
        assert_eq!(
            failed.warning.as_deref(),
            Some("hook `check.sh --flag` exited with status 1: boom")
        );
        assert_eq!(
            run(PRE, HookStatus::Exited(127), "", "").warning.as_deref(),
            Some("hook `check.sh --flag` exited with status 127")
        );
        assert!(run(PRE, HookStatus::TimedOut, "", "").warning.unwrap().contains("timed out"));
        assert!(run(PRE, HookStatus::Signaled, "", "").warning.unwrap().contains("signal"));
        assert!(
            run(PRE, HookStatus::SpawnFailed("enoent".into()), "", "")
                .warning
                .unwrap()
                .contains("enoent")
        );
        assert_eq!(run(PRE, HookStatus::Cancelled, "", "").warning, None);
    }

    #[test]
    fn decisions_merge_by_strength_not_order() {
        let approve = || ok(PRE, r#"{"decision": "approve", "reason": "fine"}"#);
        let ask = || ok(PRE, r#"{"decision": "ask", "reason": "check"}"#);
        let block = |why: &str| run(PRE, HookStatus::Exited(2), "", why);
        assert!(
            HookDecision::Block > HookDecision::Ask && HookDecision::Ask > HookDecision::Approve
        );

        let none = HookOutcome::merge(vec![ok(PRE, ""), run(PRE, HookStatus::Exited(1), "", "")]);
        assert_eq!((none.decision, none.is_blocked(), none.warnings.len()), (None, false, 1));
        assert_eq!(none.block_feedback(), None);

        let approved = HookOutcome::merge(vec![ok(PRE, ""), approve()]);
        assert_eq!(
            (approved.decision, approved.reason.as_deref()),
            (Some(HookDecision::Approve), Some("fine"))
        );

        let asked = HookOutcome::merge(vec![ask(), approve()]);
        assert_eq!(
            (asked.decision, asked.reason.as_deref()),
            (Some(HookDecision::Ask), Some("check"))
        );

        for runs in [
            vec![block("a"), ask(), approve(), block("b")],
            vec![approve(), block("a"), block("b"), ask()],
        ] {
            let blocked = HookOutcome::merge(runs);
            assert!(blocked.is_blocked());
            assert_eq!(blocked.block_feedback(), Some("a\nb"));
        }
        assert_eq!(HookOutcome::merge(Vec::new()), HookOutcome::default());
    }

    #[test]
    fn context_is_collected_in_order_and_bounded() {
        let context = |text: &str| ok(HookEventName::UserPromptSubmit, text);
        let merged = HookOutcome::merge(vec![context("one"), context(""), context("two")]);
        assert_eq!(merged.additional_context, ["one", "two"]);

        let big = "x".repeat(MAX_ADDITIONAL_CONTEXT_BYTES - 1);
        let merged = HookOutcome::merge(vec![context(&big), context("yz"), context("never")]);
        assert_eq!(merged.additional_context.len(), 2);
        assert_eq!(merged.additional_context[1], "y");
        assert_eq!(
            merged.additional_context.iter().map(String::len).sum::<usize>(),
            MAX_ADDITIONAL_CONTEXT_BYTES
        );
        assert!(merged.warnings[0].contains("was dropped"));
    }

    #[test]
    fn first_updated_input_wins_and_blocks_discard_it() {
        let rewrite = |value: i32| ok(PRE, &format!(r#"{{"updatedInput": {{"v": {value}}}}}"#));
        let same = HookOutcome::merge(vec![rewrite(1), rewrite(1)]);
        assert_eq!(same.updated_input, Some(json!({"v": 1})));
        assert!(same.warnings.is_empty());

        let conflict = HookOutcome::merge(vec![ok(PRE, ""), rewrite(1), rewrite(2)]);
        assert_eq!(conflict.updated_input, Some(json!({"v": 1})));
        assert!(conflict.warnings[0].contains("rewrote the tool input differently"));

        let blocked =
            HookOutcome::merge(vec![rewrite(1), run(PRE, HookStatus::Exited(2), "", "no")]);
        assert_eq!(blocked.updated_input, None);
    }

    #[test]
    fn cancellation_discards_decisions() {
        let cancelled = HookOutcome::merge(vec![
            run(PRE, HookStatus::Exited(2), "", "no"),
            run(PRE, HookStatus::Cancelled, "", ""),
        ]);
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.decision, None);
        assert_eq!(cancelled.runs.len(), 2);
    }
}
