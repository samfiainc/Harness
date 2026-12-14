//! Benchmarks for the hot, model-free paths on a 5,000-message transcript.
//!
//! Run with `cargo bench -p harness-context`. These paths run on every agent
//! step (estimation, status) or every threshold crossing (pruning, cut
//! selection), so they must stay far below the latency of a model request.

#[path = "../tests/common/mod.rs"]
mod common;

use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use harness_context::{
    ContextBudget, ContextManager, FileTracker, PruneConfig, choose_cut, estimate_messages,
    estimate_text, prune_tool_results, truncate_tool_results, validate_transcript,
};
use harness_core::Message;

const MESSAGES: usize = 5_000;

/// A valid transcript of exactly [`MESSAGES`] messages (the generator is
/// asked for more steps than needed and the result is cut on a step boundary
/// and padded with plain assistant messages).
fn transcript() -> Vec<Message> {
    let mut messages = common::random_transcript(2024, 3_000);
    assert!(messages.len() >= MESSAGES, "generator produced only {} messages", messages.len());
    let mut end = MESSAGES;
    while messages[end].role == harness_core::Role::Tool {
        end -= 1;
    }
    messages.truncate(end);
    while messages.len() < MESSAGES {
        messages.push(Message::assistant("Continuing."));
    }
    assert_eq!(validate_transcript(&messages), Ok(()));
    messages
}

fn bytes(messages: &[Message]) -> u64 {
    messages.iter().map(|message| message.text().len() as u64).sum()
}

fn estimation(criterion: &mut Criterion) {
    let messages = transcript();
    let mut rng = fastrand::Rng::with_seed(1);
    let code = common::source_text(&mut rng, 2_000);
    let prose = "The harness forgets on purpose so that long sessions keep fitting. ".repeat(1_500);

    let mut group = criterion.benchmark_group("estimate");
    group.throughput(Throughput::Bytes(code.len() as u64));
    group.bench_function("text_code_100kb", |bench| bench.iter(|| estimate_text(black_box(&code))));
    group.throughput(Throughput::Bytes(prose.len() as u64));
    group.bench_function("text_prose_100kb", |bench| {
        bench.iter(|| estimate_text(black_box(&prose)))
    });
    group.throughput(Throughput::Bytes(bytes(&messages)));
    group.bench_function("messages_5k", |bench| {
        bench.iter(|| estimate_messages(black_box(&messages)));
    });
    let manager = ContextManager::with_budget(ContextBudget::new(200_000, 16_000));
    group.bench_function("status_5k", |bench| {
        bench.iter(|| manager.status(black_box(&messages), &[]));
    });
    group.finish();
}

fn pruning(criterion: &mut Criterion) {
    let messages = transcript();
    let config = PruneConfig::default();
    let mut group = criterion.benchmark_group("prune");
    group.throughput(Throughput::Elements(messages.len() as u64));
    group.bench_function("all_eligible_5k", |bench| {
        bench.iter_batched_ref(
            || messages.clone(),
            |messages| prune_tool_results(messages, &config, None),
            BatchSize::LargeInput,
        );
    });
    let target = estimate_messages(&messages) * 3 / 4;
    group.bench_function("to_target_5k", |bench| {
        bench.iter_batched_ref(
            || messages.clone(),
            |messages| prune_tool_results(messages, &config, Some(target)),
            BatchSize::LargeInput,
        );
    });
    // The steady state: a transcript that was already pruned.
    let mut settled = messages.clone();
    prune_tool_results(&mut settled, &config, None);
    group.bench_function("already_pruned_5k", |bench| {
        bench.iter_batched_ref(
            || settled.clone(),
            |messages| prune_tool_results(messages, &config, None),
            BatchSize::LargeInput,
        );
    });
    group.bench_function("truncate_oversized_5k", |bench| {
        bench.iter_batched_ref(
            || messages.clone(),
            |messages| truncate_tool_results(messages, 2_000, None),
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

fn structure(criterion: &mut Criterion) {
    let messages = transcript();
    let mut group = criterion.benchmark_group("structure");
    group.throughput(Throughput::Elements(messages.len() as u64));
    group.bench_function("validate_5k", |bench| {
        bench.iter(|| validate_transcript(black_box(&messages)));
    });
    group.bench_function("choose_cut_5k", |bench| {
        bench.iter(|| choose_cut(black_box(&messages), 20_000));
    });
    group.bench_function("file_tracker_5k", |bench| {
        bench.iter(|| FileTracker::from_messages(black_box(&messages)));
    });
    group.finish();
}

criterion_group!(benches, estimation, pruning, structure);
criterion_main!(benches);
