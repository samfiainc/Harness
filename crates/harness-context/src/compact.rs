//! Summarising compaction: replace the old part of a transcript with a
//! structured summary written by the model.

use std::ops::Range;

use futures::StreamExt;
use harness_core::{Message, Role, Usage};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, StopReason, StreamEvent,
};
use serde_json::json;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::{
    cut::choose_cut,
    files::FileTracker,
    render::{RenderLimits, render_message},
    summary::{
        SUMMARY_SYSTEM_PROMPT, build_prompt, extract_summary, fallback_summary,
        parse_summary_message, summary_message,
    },
    tokens::{estimate_message, estimate_messages, estimate_text},
    truncate::truncate_middle,
};

/// Tokens set aside in every summariser request for the system prompt, the
/// section instructions and the file-activity list.
const PROMPT_OVERHEAD_TOKENS: u64 = 4_000;

/// Policy for [`compact_messages`].
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionConfig {
    /// Tokens of the most recent messages kept verbatim after the summary.
    pub keep_recent_tokens: u64,
    /// Output-token limit of each summariser call; bounds the summary size.
    pub summary_max_output_tokens: u32,
    /// Prompt tokens one summariser call may use. A head that renders larger
    /// than this (minus room for instructions and the running summary) is
    /// summarised in several sequential calls.
    pub summarizer_input_tokens: u64,
    /// Cap on each user, assistant or system message in the rendered head.
    pub max_message_tokens: u64,
    /// Cap on each tool result in the rendered head.
    pub max_tool_result_tokens: u64,
    /// Cap on the arguments of each tool call in the rendered head.
    pub max_arguments_tokens: u64,
    /// Most summariser calls one compaction may make. If the head needs more
    /// chunks, the oldest ones are folded in through the model-free digest.
    pub max_chunks: usize,
    /// When the summariser fails, fall back to the deterministic digest
    /// instead of returning the error.
    pub fallback_on_error: bool,
    /// Extra guidance appended to the summary instructions, e.g. the focus a
    /// user gave to a manual compaction.
    pub instructions: Option<String>,
    /// Sampling temperature for the summariser; `None` uses the provider's
    /// default (some models reject an explicit value).
    pub temperature: Option<f32>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            keep_recent_tokens: 20_000,
            summary_max_output_tokens: 8_192,
            summarizer_input_tokens: 120_000,
            max_message_tokens: 6_000,
            max_tool_result_tokens: 1_500,
            max_arguments_tokens: 400,
            max_chunks: 12,
            fallback_on_error: true,
            instructions: None,
            temperature: None,
        }
    }
}

impl CompactionConfig {
    const fn render_limits(&self) -> RenderLimits {
        RenderLimits {
            message_tokens: self.max_message_tokens,
            tool_result_tokens: self.max_tool_result_tokens,
            arguments_tokens: self.max_arguments_tokens,
        }
    }
}

/// How a compaction's summary was produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SummaryStrategy {
    /// Written by the model.
    Model {
        /// Summariser calls made (more than one when the head was chunked).
        calls: usize,
        /// Oldest chunks that exceeded [`CompactionConfig::max_chunks`] and
        /// entered the summary through the model-free digest instead.
        digested_chunks: usize,
    },
    /// The model-free digest, because the summariser failed.
    Fallback {
        /// Why the summariser could not be used.
        reason: String,
    },
}

impl SummaryStrategy {
    const fn label(&self) -> &'static str {
        match self {
            Self::Model { .. } => "model",
            Self::Fallback { .. } => "fallback",
        }
    }
}

/// The outcome of a compaction, ready to replace the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionResult {
    /// Leading system messages, unchanged.
    pub pinned_prefix: Vec<Message>,
    /// The user-role message carrying the summary.
    pub summary_message: Message,
    /// The most recent messages, verbatim.
    pub kept_tail: Vec<Message>,
    /// Number of messages the summary replaces.
    pub removed_count: usize,
    /// Estimated transcript tokens before compaction.
    pub tokens_before: u64,
    /// Estimated transcript tokens after compaction.
    pub tokens_after: u64,
    /// How the summary was produced.
    pub strategy: SummaryStrategy,
    /// How many compactions the summary has been through (1 for the first).
    pub generation: u32,
    /// Tokens the summariser calls consumed.
    pub summarizer_usage: Usage,
}

impl CompactionResult {
    /// The compacted transcript: pinned prefix, summary, verbatim tail.
    #[must_use]
    pub fn into_messages(self) -> Vec<Message> {
        let mut messages = self.pinned_prefix;
        messages.reserve(1 + self.kept_tail.len());
        messages.push(self.summary_message);
        messages.extend(self.kept_tail);
        messages
    }
}

/// Why context management could not complete.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum ContextError {
    /// The cancellation token fired; the transcript is unchanged.
    #[error("context compaction was cancelled")]
    Cancelled,
    /// Everything already fits in the verbatim tail; there is no older part
    /// to summarise. Lower `keep_recent_tokens` to force a compaction.
    #[error("nothing to compact: the transcript has no messages older than the kept tail")]
    NothingToCompact,
    /// The summariser failed and the fallback digest is disabled.
    #[error("the summariser model failed: {0}")]
    Summarizer(#[source] ProviderError),
    /// The summariser replied without any text and the fallback digest is
    /// disabled.
    #[error("the summariser model returned an empty summary")]
    EmptySummary,
}

enum SummariserFailure {
    Cancelled,
    Provider(ProviderError),
    Empty,
}

struct Chunk {
    /// Head-relative message range rendered into `text`.
    range: Range<usize>,
    text: String,
}

/// Renders the head step by step and groups the steps into chunks of at most
/// `budget` tokens. Depends only on its arguments, so identical input always
/// yields identical chunks.
fn chunk_head(head: &[Message], limits: &RenderLimits, budget: u64) -> Vec<Chunk> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut current = Chunk { range: 0..0, text: String::new() };
    let mut current_tokens = 0_u64;
    let mut start = 0;
    while start < head.len() {
        let mut end = start + 1;
        while end < head.len() && head[end].role == Role::Tool {
            end += 1;
        }
        let mut step = String::new();
        for message in &head[start..end] {
            render_message(&mut step, message, limits);
        }
        // A single step larger than a whole chunk (many parallel tool calls)
        // is shortened rather than split, keeping calls next to results.
        if let Some(shortened) = truncate_middle(&step, budget) {
            step = shortened;
        }
        let step_tokens = estimate_text(&step);
        if !current.text.is_empty() && current_tokens + step_tokens > budget {
            chunks.push(std::mem::replace(
                &mut current,
                Chunk { range: start..start, text: String::new() },
            ));
            current_tokens = 0;
        }
        current.text.push_str(&step);
        current.range.end = end;
        current_tokens += step_tokens;
        start = end;
    }
    if !current.text.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn run_summariser(
    provider: &dyn ModelProvider,
    request: CompletionRequest,
    cancellation: &CancellationToken,
) -> Result<(String, Usage), SummariserFailure> {
    // A reply cannot legitimately be longer than its output-token limit;
    // stop reading one that is rather than buffer it without bound.
    let max_bytes = (request.max_output_tokens as usize).saturating_mul(16).max(64 * 1024);
    let classify = |error: ProviderError| {
        if error.kind == ProviderErrorKind::Cancelled {
            SummariserFailure::Cancelled
        } else {
            SummariserFailure::Provider(error)
        }
    };
    let mut stream = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(SummariserFailure::Cancelled),
        stream = provider.complete(request, cancellation.clone()) => stream.map_err(classify)?,
    };
    let mut text = String::new();
    let mut usage = Usage::default();
    loop {
        let event = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(SummariserFailure::Cancelled),
            event = stream.next() => event,
        };
        match event {
            None
            | Some(Ok(StreamEvent::Done(
                StopReason::EndTurn
                | StopReason::MaxTokens
                | StopReason::StopSequence
                | StopReason::ToolUse,
            ))) => break,
            Some(Ok(StreamEvent::Done(StopReason::Cancelled))) => {
                return Err(SummariserFailure::Cancelled);
            }
            Some(Ok(StreamEvent::TextDelta(delta))) => {
                text.push_str(&delta);
                if text.len() > max_bytes {
                    break;
                }
            }
            // Providers report usage cumulatively within one response.
            Some(Ok(StreamEvent::Usage(reported))) => usage = reported,
            Some(Ok(StreamEvent::ReasoningDelta(_) | StreamEvent::ToolCall(_))) => {}
            Some(Err(error)) => return Err(classify(error)),
        }
    }
    extract_summary(&text).map(|summary| (summary, usage)).ok_or(SummariserFailure::Empty)
}

/// Compacts a transcript: summarises everything older than a token-budgeted
/// tail and returns the pieces of the replacement transcript.
///
/// * The cut never separates a tool call from its result, leading system
///   messages stay in place, and the most recent step is always kept
///   verbatim (see [`choose_cut`]).
/// * If the head starts with the summary of an earlier compaction, that
///   summary is *updated* with the newer messages (anchored re-compaction)
///   rather than being summarised again from scratch, so detail does not
///   erode with every generation.
/// * A head too large for one summariser call is split deterministically on
///   step boundaries and folded in sequentially: each call updates the
///   running summary with the next chunk.
/// * If the summariser fails for any reason other than cancellation, a
///   deterministic model-free digest is used instead (unless
///   [`CompactionConfig::fallback_on_error`] is off), so a compaction error
///   never ends a run.
///
/// `files` is the file activity to list in the summary; it should cover the
/// session up to and including the head. The input slice is not modified.
///
/// # Errors
///
/// [`ContextError::Cancelled`] when `cancellation` fires,
/// [`ContextError::NothingToCompact`] when there is no head, and — only with
/// the fallback disabled — [`ContextError::Summarizer`] or
/// [`ContextError::EmptySummary`].
pub async fn compact_messages(
    messages: &[Message],
    files: &FileTracker,
    provider: &dyn ModelProvider,
    model: &str,
    config: &CompactionConfig,
    cancellation: CancellationToken,
) -> Result<CompactionResult, ContextError> {
    if cancellation.is_cancelled() {
        return Err(ContextError::Cancelled);
    }
    let point =
        choose_cut(messages, config.keep_recent_tokens).ok_or(ContextError::NothingToCompact)?;
    let head = &messages[point.prefix_end..point.cut];
    let existing = head.first().and_then(parse_summary_message);
    let fresh = if existing.is_some() { &head[1..] } else { head };
    if fresh.is_empty() {
        return Err(ContextError::NothingToCompact);
    }
    let generation = existing.as_ref().map_or(1, |summary| summary.generation.saturating_add(1));
    let previous = existing.map(|summary| summary.body);

    // Reserve room for the running summary at its largest, so chunking does
    // not depend on what the model writes.
    let running_summary = previous
        .as_deref()
        .map_or(0, estimate_text)
        .max(u64::from(config.summary_max_output_tokens));
    let chunk_budget = config
        .summarizer_input_tokens
        .saturating_sub(PROMPT_OVERHEAD_TOKENS + running_summary)
        .max(1_000);
    let mut chunks = chunk_head(fresh, &config.render_limits(), chunk_budget);
    let max_chunks = config.max_chunks.max(1);
    let digested_chunks = chunks.len().saturating_sub(max_chunks);
    let mut summary = previous.clone();
    if digested_chunks > 0 {
        let digested_end = chunks[digested_chunks - 1].range.end;
        summary = Some(fallback_summary(&fresh[..digested_end], previous.as_deref(), files));
        chunks.drain(..digested_chunks);
    }

    let mut usage = Usage::default();
    let mut failure = None;
    let total = chunks.len();
    for (index, chunk) in chunks.iter().enumerate() {
        let part = (total > 1).then_some((index + 1, total));
        let prompt = build_prompt(
            summary.as_deref(),
            &chunk.text,
            files,
            config.instructions.as_deref(),
            part,
        );
        let request = CompletionRequest {
            model: model.to_owned(),
            messages: vec![Message::system(SUMMARY_SYSTEM_PROMPT), Message::user(prompt)],
            tools: Vec::new(),
            max_output_tokens: config.summary_max_output_tokens,
            temperature: config.temperature,
            metadata: json!({"purpose": "context_compaction", "part": index + 1, "parts": total}),
            ..CompletionRequest::default()
        };
        match run_summariser(provider, request, &cancellation).await {
            Ok((text, call_usage)) => {
                usage.accumulate(call_usage);
                summary = Some(text);
            }
            Err(SummariserFailure::Cancelled) => return Err(ContextError::Cancelled),
            Err(other) => {
                failure = Some(other);
                break;
            }
        }
    }

    let (summary, strategy) = match (failure, summary) {
        (None, Some(summary)) => {
            (summary, SummaryStrategy::Model { calls: total, digested_chunks })
        }
        (failure, _) => {
            let error = match failure {
                Some(SummariserFailure::Provider(error)) => ContextError::Summarizer(error),
                _ => ContextError::EmptySummary,
            };
            if !config.fallback_on_error {
                return Err(error);
            }
            (
                fallback_summary(fresh, previous.as_deref(), files),
                SummaryStrategy::Fallback { reason: error.to_string() },
            )
        }
    };

    let summary_message = summary_message(&summary, generation, strategy.label());
    let pinned_prefix = messages[..point.prefix_end].to_vec();
    let kept_tail = messages[point.cut..].to_vec();
    let tokens_after = estimate_messages(&pinned_prefix)
        + estimate_message(&summary_message)
        + estimate_messages(&kept_tail);
    Ok(CompactionResult {
        pinned_prefix,
        summary_message,
        kept_tail,
        removed_count: head.len(),
        tokens_before: estimate_messages(messages),
        tokens_after,
        strategy,
        generation,
        summarizer_usage: usage,
    })
}

#[cfg(test)]
mod tests {
    use harness_provider::{ScriptedProvider, text_response};
    use serde_json::json;

    use super::*;
    use crate::{
        testkit::{call, random_transcript, result},
        testprovider::{RecordingProvider, Reply},
        transcript::validate_transcript,
    };

    fn session() -> Vec<Message> {
        vec![
            Message::system("You are a coding agent."),
            Message::user("Fix the parser. Do NOT change the public API."),
            Message::assistant("Reading the parser.").with_tool_calls(vec![call(
                "a",
                "read_file",
                json!({"path": "src/parser.rs"}),
            )]),
            result("a", "read_file", "fn parse() {}\n".repeat(40), false),
            Message::assistant("").with_tool_calls(vec![call(
                "b",
                "edit_file",
                json!({"path": "src/parser.rs"}),
            )]),
            result("b", "edit_file", "ok", false),
            Message::user("Now run the tests."),
            Message::assistant("").with_tool_calls(vec![call(
                "c",
                "run_command",
                json!({"command": "cargo test"}),
            )]),
            result("c", "run_command", "test result: ok", false),
            Message::assistant("All tests pass."),
        ]
    }

    fn config() -> CompactionConfig {
        CompactionConfig { keep_recent_tokens: 0, ..CompactionConfig::default() }
    }

    async fn run(
        messages: &[Message],
        provider: &dyn ModelProvider,
        config: &CompactionConfig,
    ) -> Result<CompactionResult, ContextError> {
        let files = FileTracker::from_messages(messages);
        compact_messages(
            messages,
            &files,
            provider,
            "summary-model",
            config,
            CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn replaces_the_head_with_a_model_summary() {
        let messages = session();
        let usage = Usage { input_tokens: 900, output_tokens: 120, ..Usage::default() };
        let provider = ScriptedProvider::new([text_response(
            "<summary>\n## 1. User goals and explicit instructions\nFix the parser.\n</summary>",
            usage,
        )]);
        let result = run(&messages, &provider, &config()).await.unwrap();
        assert_eq!(provider.requests(), 1);
        assert_eq!(result.pinned_prefix, messages[..1]);
        assert_eq!(result.kept_tail, messages[9..]);
        assert_eq!(result.removed_count, 8);
        assert_eq!(result.generation, 1);
        assert_eq!(result.strategy, SummaryStrategy::Model { calls: 1, digested_chunks: 0 });
        assert_eq!(result.summarizer_usage, usage);
        assert_eq!(result.tokens_before, estimate_messages(&messages));
        let summary = parse_summary_message(&result.summary_message).unwrap();
        assert_eq!(summary.body, "## 1. User goals and explicit instructions\nFix the parser.");
        assert_eq!(result.summary_message.metadata["context_summary"]["strategy"], "model");

        let tokens_after = result.tokens_after;
        let compacted = result.into_messages();
        assert_eq!(compacted.len(), 3);
        assert_eq!(tokens_after, estimate_messages(&compacted));
        assert!(tokens_after < estimate_messages(&messages));
        assert_eq!(validate_transcript(&compacted), Ok(()));
    }

    #[tokio::test]
    async fn request_carries_the_structured_prompt_and_no_tools() {
        let messages = session();
        let provider = RecordingProvider::new([Reply::text("<summary>s</summary>")]);
        let config = CompactionConfig {
            summary_max_output_tokens: 2_048,
            temperature: Some(0.0),
            instructions: Some("Focus on the parser.".into()),
            ..config()
        };
        run(&messages, &provider, &config).await.unwrap();
        let request = &provider.requests()[0];
        assert_eq!(request.model, "summary-model");
        assert!(request.tools.is_empty());
        assert_eq!(request.max_output_tokens, 2_048);
        assert_eq!(request.temperature, Some(0.0));
        assert_eq!(request.metadata["purpose"], "context_compaction");
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, Role::System);
        assert_eq!(request.messages[0].text(), SUMMARY_SYSTEM_PROMPT);
        let prompt = provider.prompt(0);
        assert!(
            prompt
                .contains("<message role=\"user\">\nFix the parser. Do NOT change the public API.")
        );
        assert!(prompt.contains("<tool_call name=\"run_command\">{\"command\":\"cargo test\"}"));
        assert!(prompt.contains("Modified (most recent first):\n- src/parser.rs"));
        assert!(prompt.contains("## 8. Things the user said NOT to do"));
        assert!(prompt.ends_with("Focus on the parser.\n"));
        // The system prompt and the kept tail are not part of the head.
        assert!(!prompt.contains("You are a coding agent."));
        assert!(!prompt.contains("All tests pass."));
        assert!(!prompt.contains("previous_summary"));
    }

    #[tokio::test]
    async fn tail_budget_keeps_recent_steps_verbatim() {
        let messages = session();
        let tail: u64 = messages[6..].iter().map(estimate_message).sum();
        let provider = ScriptedProvider::text("summary");
        let config = CompactionConfig { keep_recent_tokens: tail, ..config() };
        let result = run(&messages, &provider, &config).await.unwrap();
        assert_eq!(result.kept_tail, messages[6..]);
        assert_eq!(result.removed_count, 5);
        assert_eq!(validate_transcript(&result.into_messages()), Ok(()));
    }

    #[tokio::test]
    async fn previous_summary_is_updated_not_resummarised() {
        let first_provider = ScriptedProvider::text("<summary>FIRST-SUMMARY-BODY</summary>");
        let mut messages =
            run(&session(), &first_provider, &config()).await.unwrap().into_messages();
        messages.push(Message::user("Now document it."));
        messages.push(Message::assistant("Documented."));

        let provider = RecordingProvider::new([Reply::text("<summary>SECOND</summary>")]);
        let result = run(&messages, &provider, &config()).await.unwrap();
        let prompt = provider.prompt(0);
        assert!(prompt.starts_with("<previous_summary>\nFIRST-SUMMARY-BODY\n</previous_summary>"));
        assert!(prompt.contains("Produce an UPDATED summary"));
        // The old summary is context, never part of the transcript to summarise.
        let transcript = &prompt[prompt.find("<transcript>").unwrap()..];
        assert!(!transcript.contains("FIRST-SUMMARY-BODY"));
        assert!(!transcript.contains("context_summary"));
        assert!(transcript.contains("All tests pass."));
        assert!(transcript.contains("Now document it."));

        assert_eq!(result.generation, 2);
        assert_eq!(result.removed_count, 3);
        let summary = parse_summary_message(&result.summary_message).unwrap();
        assert_eq!(summary, crate::ExistingSummary { body: "SECOND".into(), generation: 2 });
        let compacted = result.into_messages();
        assert_eq!(compacted.len(), 3);
        assert_eq!(compacted.iter().filter(|m| parse_summary_message(m).is_some()).count(), 1);
    }

    #[tokio::test]
    async fn nothing_to_compact_is_reported_without_calling_the_model() {
        let provider = ScriptedProvider::text("unused");
        let config = CompactionConfig { keep_recent_tokens: u64::MAX, ..config() };
        assert_eq!(run(&session(), &provider, &config).await, Err(ContextError::NothingToCompact));

        // A head that is only an earlier summary has nothing new in it.
        let only_summary = vec![summary_message("old", 1, "model"), Message::assistant("hi")];
        let result = run(&only_summary, &provider, &self::config()).await;
        assert_eq!(result, Err(ContextError::NothingToCompact));
        assert_eq!(provider.requests(), 0);
    }

    fn long_session(steps: usize) -> Vec<Message> {
        let mut messages = vec![Message::user("Refactor every module. Never delete tests.")];
        for step in 0..steps {
            let id = format!("c{step}");
            messages.push(Message::assistant(format!("STEP-{step}-MARKER")).with_tool_calls(vec![
                call(&id, "run_command", json!({"command": format!("make step-{step}")})),
            ]));
            messages.push(result(&id, "run_command", "compiled module\n".repeat(120), false));
        }
        messages.push(Message::assistant("done"));
        messages
    }

    #[tokio::test]
    async fn oversized_heads_are_folded_chunk_by_chunk() {
        let messages = long_session(30);
        let config = CompactionConfig {
            summarizer_input_tokens: 6_000,
            summary_max_output_tokens: 500,
            max_chunks: 64,
            ..config()
        };
        let replies: Vec<Reply> =
            (0..40).map(|n| Reply::text(format!("<summary>RUNNING-{n}</summary>"))).collect();
        let provider = RecordingProvider::new(replies);
        let result = run(&messages, &provider, &config).await.unwrap();
        let requests = provider.requests();
        let calls = requests.len();
        assert!(calls > 2, "expected several chunks, got {calls}");
        assert_eq!(result.strategy, SummaryStrategy::Model { calls, digested_chunks: 0 });
        assert_eq!(
            parse_summary_message(&result.summary_message).unwrap().body,
            format!("RUNNING-{}", calls - 1)
        );

        // Every step appears in exactly one chunk, in order, and each call
        // after the first is anchored on the previous call's summary.
        let mut next_step = 0;
        for (index, request) in requests.iter().enumerate() {
            let prompt = request.messages[1].text();
            assert!(estimate_text(&prompt) <= 6_000, "chunk {index} is over the input budget");
            assert!(prompt.contains(&format!("part {} of {calls}", index + 1)));
            assert_eq!(request.metadata["parts"], calls);
            if index == 0 {
                assert!(!prompt.contains("<previous_summary>"));
            } else {
                let anchor = format!("<previous_summary>\nRUNNING-{}\n", index - 1);
                assert!(prompt.starts_with(&anchor));
            }
            while prompt.contains(&format!("STEP-{next_step}-MARKER\n")) {
                assert!(prompt.contains(&format!("make step-{next_step}\"")));
                next_step += 1;
            }
        }
        assert_eq!(next_step, 30);

        // Chunking is deterministic: an identical run sends identical prompts.
        let replies: Vec<Reply> =
            (0..40).map(|n| Reply::text(format!("<summary>RUNNING-{n}</summary>"))).collect();
        let again = RecordingProvider::new(replies);
        run(&messages, &again, &config).await.unwrap();
        let prompts = |provider: &RecordingProvider| -> Vec<String> {
            provider.requests().iter().map(|request| request.messages[1].text()).collect()
        };
        assert_eq!(prompts(&provider), prompts(&again));
    }

    #[tokio::test]
    async fn chunks_beyond_the_limit_enter_through_the_digest() {
        let messages = long_session(30);
        let config = CompactionConfig {
            summarizer_input_tokens: 6_000,
            summary_max_output_tokens: 500,
            max_chunks: 2,
            ..config()
        };
        let provider =
            RecordingProvider::new([Reply::text("<summary>A</summary>"), Reply::text("B")]);
        let result = run(&messages, &provider, &config).await.unwrap();
        let SummaryStrategy::Model { calls: 2, digested_chunks } = result.strategy else {
            panic!("unexpected strategy {:?}", result.strategy);
        };
        assert!(digested_chunks > 0);
        let first = provider.prompt(0);
        assert!(first.starts_with("<previous_summary>\n(This is an automatic digest"));
        assert!(first.contains("  > Refactor every module. Never delete tests."));
        assert!(first.contains("part 1 of 2"));
        assert!(!first.contains("STEP-0-MARKER\n"));
        assert!(provider.prompt(1).contains("STEP-29-MARKER\n"));
        assert_eq!(parse_summary_message(&result.summary_message).unwrap().body, "B");
    }

    #[tokio::test]
    async fn a_single_oversized_step_is_shortened_to_fit() {
        let calls: Vec<_> = (0..40)
            .map(|n| call(&format!("p{n}"), "read_file", json!({"path": format!("f{n}.rs")})))
            .collect();
        let mut messages =
            vec![Message::user("read everything"), Message::assistant("").with_tool_calls(calls)];
        for n in 0..40 {
            messages.push(result(&format!("p{n}"), "read_file", "fn x() {}\n".repeat(300), false));
        }
        messages.push(Message::assistant("done"));
        let config = CompactionConfig {
            summarizer_input_tokens: 6_000,
            summary_max_output_tokens: 500,
            ..config()
        };
        let provider = RecordingProvider::new([Reply::text("one"), Reply::text("two")]);
        run(&messages, &provider, &config).await.unwrap();
        for index in 0..provider.requests().len() {
            assert!(estimate_text(&provider.prompt(index)) <= 6_000);
        }
    }

    #[tokio::test]
    async fn provider_failure_falls_back_to_the_digest() {
        let messages = session();
        for reply in [
            Reply::server_error(),
            Reply::ErrorAfter(
                vec![StreamEvent::TextDelta("<summary>partial".into())],
                ProviderError::new(ProviderErrorKind::Network, "connection reset"),
            ),
        ] {
            let provider = RecordingProvider::new([reply]);
            let result = run(&messages, &provider, &config()).await.unwrap();
            let SummaryStrategy::Fallback { reason } = &result.strategy else {
                panic!("expected fallback, got {:?}", result.strategy);
            };
            assert!(reason.starts_with("the summariser model failed:"), "{reason}");
            let body = parse_summary_message(&result.summary_message).unwrap().body;
            assert!(body.contains("  > Fix the parser. Do NOT change the public API."));
            assert!(body.contains("- src/parser.rs"));
            assert!(!body.contains("partial"));
            assert_eq!(result.summary_message.metadata["context_summary"]["strategy"], "fallback");
            assert_eq!(result.kept_tail, messages[9..]);
            assert_eq!(validate_transcript(&result.into_messages()), Ok(()));
        }
    }

    #[tokio::test]
    async fn empty_reply_falls_back_to_the_digest() {
        let provider = RecordingProvider::new([Reply::text("<summary>  </summary>")]);
        let result = run(&session(), &provider, &config()).await.unwrap();
        assert_eq!(
            result.strategy,
            SummaryStrategy::Fallback {
                reason: "the summariser model returned an empty summary".into()
            }
        );
    }

    #[tokio::test]
    async fn failure_in_a_later_chunk_digests_the_whole_head() {
        let messages = long_session(30);
        let config = CompactionConfig {
            summarizer_input_tokens: 6_000,
            summary_max_output_tokens: 500,
            ..config()
        };
        let provider =
            RecordingProvider::new([Reply::text("<summary>A</summary>"), Reply::server_error()]);
        let result = run(&messages, &provider, &config).await.unwrap();
        assert!(matches!(result.strategy, SummaryStrategy::Fallback { .. }));
        let body = parse_summary_message(&result.summary_message).unwrap().body;
        assert!(body.contains("`make step-29` — succeeded"));
        assert!(body.contains("  > Refactor every module. Never delete tests."));
    }

    #[tokio::test]
    async fn fallback_keeps_an_existing_summary() {
        let mut messages = vec![summary_message("ANCHOR-BODY", 4, "model")];
        messages.extend(session().into_iter().skip(1));
        let provider = RecordingProvider::new([Reply::server_error()]);
        let result = run(&messages, &provider, &config()).await.unwrap();
        assert_eq!(result.generation, 5);
        let body = parse_summary_message(&result.summary_message).unwrap().body;
        assert!(body.contains("### Earlier summary, carried forward\nANCHOR-BODY\n"));
    }

    #[tokio::test]
    async fn errors_surface_when_the_fallback_is_disabled() {
        let config = CompactionConfig { fallback_on_error: false, ..config() };
        let provider = RecordingProvider::new([Reply::server_error()]);
        let error = run(&session(), &provider, &config).await.unwrap_err();
        assert_eq!(
            error,
            ContextError::Summarizer(ProviderError::new(
                ProviderErrorKind::Server,
                "upstream overloaded"
            ))
        );
        assert_eq!(error.to_string(), "the summariser model failed: Server: upstream overloaded");
        let provider = RecordingProvider::new([Reply::text("")]);
        assert_eq!(run(&session(), &provider, &config).await, Err(ContextError::EmptySummary));
    }

    #[tokio::test]
    async fn cancellation_before_the_call_makes_no_request() {
        let provider = RecordingProvider::new([Reply::text("unused")]);
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let messages = session();
        let files = FileTracker::new();
        let result =
            compact_messages(&messages, &files, &provider, "m", &config(), cancellation).await;
        assert_eq!(result, Err(ContextError::Cancelled));
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn cancellation_mid_stream_aborts_without_falling_back() {
        let provider = RecordingProvider::new([Reply::Hang(vec![StreamEvent::TextDelta(
            "<summary>half".into(),
        )])]);
        let cancellation = CancellationToken::new();
        let messages = session();
        let files = FileTracker::new();
        let config = config();
        let compaction =
            compact_messages(&messages, &files, &provider, "m", &config, cancellation.clone());
        let canceller = async {
            tokio::task::yield_now().await;
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(compaction, canceller);
        assert_eq!(result, Err(ContextError::Cancelled));
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn provider_reported_cancellation_is_not_a_failure_to_digest() {
        for reply in [
            Reply::Error(ProviderError::cancelled()),
            Reply::Events(vec![
                StreamEvent::TextDelta("x".into()),
                StreamEvent::Done(StopReason::Cancelled),
            ]),
        ] {
            let provider = RecordingProvider::new([reply]);
            assert_eq!(run(&session(), &provider, &config()).await, Err(ContextError::Cancelled));
        }
    }

    #[tokio::test]
    async fn truncated_and_noisy_streams_still_yield_a_summary() {
        let provider = RecordingProvider::new([Reply::Events(vec![
            StreamEvent::ReasoningDelta("thinking".into()),
            StreamEvent::TextDelta("<summary>cut ".into()),
            StreamEvent::Usage(Usage { input_tokens: 5, output_tokens: 1, ..Usage::default() }),
            StreamEvent::TextDelta("off".into()),
            StreamEvent::Usage(Usage { input_tokens: 5, output_tokens: 3, ..Usage::default() }),
            StreamEvent::Done(StopReason::MaxTokens),
            StreamEvent::TextDelta("ignored after done".into()),
        ])]);
        let result = run(&session(), &provider, &config()).await.unwrap();
        assert_eq!(parse_summary_message(&result.summary_message).unwrap().body, "cut off");
        assert_eq!(result.summarizer_usage.output_tokens, 3);

        // A stream that ends without a Done event is still accepted.
        let provider =
            RecordingProvider::new([Reply::Events(vec![StreamEvent::TextDelta("no done".into())])]);
        let result = run(&session(), &provider, &config()).await.unwrap();
        assert_eq!(parse_summary_message(&result.summary_message).unwrap().body, "no done");
    }

    #[tokio::test]
    async fn runaway_replies_are_cut_off() {
        let flood: Vec<StreamEvent> =
            (0..400).map(|_| StreamEvent::TextDelta("word ".repeat(100))).collect();
        let provider = RecordingProvider::new([Reply::Hang(flood)]);
        let config = CompactionConfig { summary_max_output_tokens: 16, ..config() };
        let result = run(&session(), &provider, &config).await.unwrap();
        let size = result.summary_message.text().len();
        assert!((64 * 1024..80 * 1024).contains(&size), "summary bytes = {size}");
    }

    #[tokio::test]
    async fn random_transcripts_compact_into_valid_transcripts() {
        for seed in 0..150_u64 {
            let messages = random_transcript(seed, 40);
            let mut rng = fastrand::Rng::with_seed(seed);
            let config = CompactionConfig {
                keep_recent_tokens: rng.u64(0..30_000),
                summarizer_input_tokens: rng.u64(2_000..60_000),
                summary_max_output_tokens: 512,
                max_chunks: rng.usize(1..6),
                ..CompactionConfig::default()
            };
            // Alternate between a working and a failing summariser.
            let replies: Vec<Reply> = if seed % 3 == 0 {
                vec![Reply::server_error()]
            } else {
                (0..8).map(|_| Reply::text("<summary>## 1. ok</summary>")).collect()
            };
            let provider = RecordingProvider::new(replies);
            let result = match run(&messages, &provider, &config).await {
                Ok(result) => result,
                Err(ContextError::NothingToCompact) => continue,
                Err(other) => panic!("seed {seed}: {other}"),
            };
            for request in provider.requests() {
                let prompt = estimate_text(&request.messages[1].text());
                assert!(
                    prompt <= config.summarizer_input_tokens.max(6_000),
                    "seed {seed}: {prompt}"
                );
            }
            let removed = result.removed_count;
            let prefix = result.pinned_prefix.len();
            let tokens_after = result.tokens_after;
            let compacted = result.into_messages();
            assert_eq!(validate_transcript(&compacted), Ok(()), "seed {seed}");
            assert_eq!(compacted.len(), messages.len() - removed + 1);
            assert_eq!(compacted[..prefix], messages[..prefix]);
            assert_eq!(compacted[prefix + 1..], messages[prefix + removed..]);
            assert!(parse_summary_message(&compacted[prefix]).is_some());
            assert_eq!(tokens_after, estimate_messages(&compacted));
        }
    }
}
