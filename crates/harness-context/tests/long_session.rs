//! End-to-end simulation of long agent sessions through the public API only.

mod common;
#[path = "common/provider.rs"]
mod provider;

use common::{random_transcript, result, source_text};
use harness_context::{
    ContextBudget, ContextError, ContextManager, SummaryStrategy, is_context_overflow, is_pruned,
    parse_summary_message, validate_transcript,
};
use harness_core::{Message, Role, ToolCall, ToolCallId, ToolSpec, Usage};
use harness_provider::{ProviderError, ProviderErrorKind};
use provider::{RecordingProvider, Reply};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn tools() -> Vec<ToolSpec> {
    ["read_file", "edit_file", "run_command"]
        .into_iter()
        .map(|name| ToolSpec {
            name: name.into(),
            description: format!("The {name} tool operates on the workspace."),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        })
        .collect()
}

/// Appends one assistant step with one or two tool calls and their results.
fn append_step(messages: &mut Vec<Message>, rng: &mut fastrand::Rng, step: usize) {
    let path = common::PATHS[rng.usize(..common::PATHS.len())];
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for slot in 0..rng.usize(1..=2) {
        let id = format!("s{step}-{slot}");
        let (name, arguments, output) = match rng.u8(..5) {
            0 | 1 => {
                let lines =
                    if rng.u8(..12) == 0 { rng.usize(300..700) } else { rng.usize(20..120) };
                ("read_file", json!({"path": path}), source_text(rng, lines))
            }
            2 => (
                "edit_file",
                json!({"path": path, "old_string": "a", "new_string": "b"}),
                "ok".into(),
            ),
            _ => {
                let lines = rng.usize(5..80);
                (
                    "run_command",
                    json!({"command": format!("cargo test step_{step}")}),
                    source_text(rng, lines),
                )
            }
        };
        calls.push(ToolCall { id: ToolCallId::from(id.as_str()), name: name.into(), arguments });
        results.push(result(&id, name, output, rng.u8(..15) == 0));
    }
    messages.push(Message::assistant("Continuing with the next step.").with_tool_calls(calls));
    messages.extend(results);
}

#[tokio::test]
async fn a_long_session_never_outgrows_its_window() {
    const STEPS: usize = 700;
    let budget = ContextBudget::new(32_000, 4_000);
    let mut manager = ContextManager::with_budget(budget);
    let tools = tools();
    let replies =
        (0..400).map(|n| Reply::text(format!("<summary>## 1. Goals\nSUMMARY-{n}\n</summary>")));
    let provider = RecordingProvider::new(replies);
    let mut rng = fastrand::Rng::with_seed(42);
    let mut messages =
        vec![Message::user("Port the whole workspace to the new API. Do NOT touch the tests.")];

    let mut rewrites = 0_usize;
    let mut prunes = 0_usize;
    let mut peak = 0_u64;
    let mut last_generation = 0;
    for step in 0..STEPS {
        let before = messages.clone();
        let mut rewritten = false;

        // What an agent loop does before every request.
        manager.set_tools(&tools);
        if manager.status(&messages, &tools).should_prune {
            let report = manager.prune(&mut messages);
            if !report.is_noop() {
                rewritten = true;
                prunes += 1;
                assert!(report.tokens_saved() >= manager.config().prune.min_savings_tokens);
            }
        }
        if manager.status(&messages, &tools).should_compact {
            let report = manager
                .compact(&mut messages, &provider, "model", CancellationToken::new())
                .await
                .unwrap_or_else(|error| panic!("step {step}: {error}"));
            rewritten = true;
            assert!(matches!(report.strategy, SummaryStrategy::Model { .. }));
            assert_eq!(report.generation, last_generation + 1, "summaries are updated in place");
            last_generation = report.generation;
            assert!(!report.status.should_compact, "step {step}: {:?}", report.status);
        }

        // Invariants at request time.
        let status = manager.status(&messages, &tools);
        assert!(!status.must_compact, "step {step}: {status:?}");
        assert!(status.used <= status.usable);
        peak = peak.max(status.used);
        assert_eq!(validate_transcript(&messages), Ok(()), "step {step}");
        let summaries = messages.iter().filter(|m| parse_summary_message(m).is_some()).count();
        assert!(summaries <= 1);
        if summaries == 1 {
            assert!(parse_summary_message(&messages[0]).is_some());
        }
        if rewritten {
            rewrites += 1;
        } else {
            // No transformation ran: the previous request is a byte-identical
            // prefix of this one, so the provider's prompt cache still hits.
            assert_eq!(messages, before);
        }

        // The provider reports 15% more prompt tokens than the raw estimate.
        let raw = manager.ledger().uncalibrate(status.used);
        let usage =
            Usage { input_tokens: raw + raw * 15 / 100, output_tokens: 200, ..Usage::default() };
        manager.record_usage(usage, &messages, &tools);
        append_step(&mut messages, &mut rng, step);
        if step % 50 == 49 {
            messages.push(Message::assistant("Milestone reached."));
            messages.push(Message::user(format!("Good. Continue with phase {}.", step / 50 + 1)));
        }
    }

    assert!((manager.ledger().ratio() - 1.15).abs() < 0.02, "ratio = {}", manager.ledger().ratio());
    assert!(manager.compactions() >= 5, "compactions = {}", manager.compactions());
    assert!(prunes >= 1, "pruning never ran");
    assert!(peak > budget.prune_threshold, "the session never filled up (peak {peak})");
    // Rewrites are bounded: every prune pass had to free at least
    // `min_savings_tokens` (asserted above), so passes are that much new tool
    // output apart. In this deliberately tiny window a step is ~3% of the
    // usable context, yet most requests still extend a cached prefix.
    assert!(
        rewrites * 3 < STEPS,
        "{rewrites} rewrites ({prunes} prunes, {} compactions) in {STEPS} steps",
        manager.compactions()
    );
    assert!(messages.iter().any(is_pruned) || manager.compactions() > 0);

    // Every compaction after the first was anchored on the previous summary.
    let requests = provider.requests();
    assert_eq!(requests.len(), manager.compactions() as usize);
    for (index, request) in requests.iter().enumerate().skip(1) {
        let prompt = request.messages[1].text();
        let anchor = format!("<previous_summary>\n## 1. Goals\nSUMMARY-{}\n", index - 1);
        assert!(prompt.starts_with(&anchor), "compaction {index} was not anchored");
    }
    // File history accumulated across all of them.
    assert_eq!(manager.files().len(), common::PATHS.len());
    let plan = manager.restoration_plan(&messages);
    assert!(!plan.files.is_empty() && plan.files.len() <= 5);
    assert!(plan.total_tokens <= manager.config().restore_max_tokens);
}

#[tokio::test]
async fn a_session_survives_a_summariser_outage() {
    let mut manager = ContextManager::with_budget(ContextBudget::new(32_000, 4_000));
    // Every summariser call fails for the whole session.
    let provider = RecordingProvider::new((0..200).map(|_| Reply::server_error()));
    let mut rng = fastrand::Rng::with_seed(7);
    let mut messages = vec![Message::user("Keep going until the migration is finished.")];
    for step in 0..300 {
        if manager.status(&messages, &[]).should_prune {
            manager.prune(&mut messages);
        }
        if manager.status(&messages, &[]).should_compact {
            let report = manager
                .compact(&mut messages, &provider, "model", CancellationToken::new())
                .await
                .unwrap();
            assert!(matches!(report.strategy, SummaryStrategy::Fallback { .. }));
        }
        let status = manager.status(&messages, &[]);
        assert!(!status.must_compact, "step {step}: {status:?}");
        assert_eq!(validate_transcript(&messages), Ok(()));
        append_step(&mut messages, &mut rng, step);
    }
    assert!(manager.compactions() >= 2);
    // The user's request is still quoted after repeated fallback digests.
    assert!(messages[0].text().contains("Keep going until the migration is finished."));
}

#[tokio::test]
async fn overflow_errors_lead_to_one_compaction_and_a_fitting_retry() {
    let budget = ContextBudget::new(32_000, 4_000);
    let mut manager = ContextManager::with_budget(budget);
    let tools = tools();
    // The estimator believes this transcript fits comfortably …
    let mut rng = fastrand::Rng::with_seed(3);
    let mut messages = vec![Message::system("You are a coding agent."), Message::user("Go.")];
    let mut step = 0;
    while manager.status(&messages, &tools).used < 18_000 {
        let length = messages.len();
        append_step(&mut messages, &mut rng, step);
        step += 1;
        if manager.status(&messages, &tools).used > 23_000 {
            messages.truncate(length);
        }
    }
    let believed = manager.status(&messages, &tools);
    assert!(!believed.must_compact, "{believed:?}");

    // … but the provider rejects the request.
    let rejection = ProviderError::new(
        ProviderErrorKind::InvalidRequest,
        "prompt is too long: 31022 tokens > 28000 maximum",
    );
    assert!(is_context_overflow(&rejection));
    manager.record_overflow(&messages, &tools);
    assert!(manager.status(&messages, &tools).must_compact);

    let provider = RecordingProvider::new([Reply::text("<summary>recovered</summary>")]);
    let report =
        manager.compact(&mut messages, &provider, "model", CancellationToken::new()).await.unwrap();
    assert!(!report.status.should_compact, "{:?}", report.status);
    assert!(!manager.status(&messages, &tools).must_compact);
    assert_eq!(validate_transcript(&messages), Ok(()));
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(messages[0].text(), "You are a coding agent.");
    assert_eq!(parse_summary_message(&messages[1]).unwrap().body, "recovered");

    // An unrelated failure is not treated as an overflow.
    let other = ProviderError::new(ProviderErrorKind::RateLimited, "tokens per minute exceeded");
    assert!(!is_context_overflow(&other));
}

#[tokio::test]
async fn compacting_a_transcript_that_fits_reports_nothing_to_do() {
    let mut manager = ContextManager::with_budget(ContextBudget::new(200_000, 16_000));
    let mut messages = random_transcript(11, 6);
    let original = messages.clone();
    let provider = RecordingProvider::new([]);
    let error = manager
        .compact(&mut messages, &provider, "model", CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error, ContextError::NothingToCompact);
    assert_eq!(messages, original);
    assert!(provider.requests().is_empty());
}
