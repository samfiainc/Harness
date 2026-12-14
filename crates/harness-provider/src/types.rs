use std::pin::Pin;

use futures::Stream;
use harness_core::{Message, ToolCall, ToolSpec, Usage};
use serde_json::Value;

use crate::{ProviderError, ProviderStateSink, ReasoningConfig};

/// Output-token limit of a request built with [`CompletionRequest::new`] or
/// [`Default`].
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;

/// One model completion.
///
/// Build it with [`Self::new`], or with a struct literal that ends in
/// `..CompletionRequest::default()` so that options added later do not break
/// the call site.
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: u32,
    pub temperature: Option<f32>,
    /// Caller bookkeeping. `run_id` and `step`, when present, identify the
    /// request to the provider; see the crate README, "Request identity".
    pub metadata: Value,
    /// Model reasoning to request; `None` leaves the provider's default.
    pub reasoning: Option<ReasoningConfig>,
    /// Receives the turn's opaque continuation state; see [`ProviderStateSink`].
    pub provider_state: Option<ProviderStateSink>,
}

impl Default for CompletionRequest {
    /// An empty request: no model, no messages, default limits.
    fn default() -> Self {
        Self::new(String::new(), Vec::new())
    }
}

impl CompletionRequest {
    #[must_use]
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: Vec::new(),
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            temperature: None,
            metadata: Value::Null,
            reasoning: None,
            provider_state: None,
        }
    }

    #[must_use]
    pub fn with_reasoning(mut self, reasoning: impl Into<ReasoningConfig>) -> Self {
        self.reasoning = Some(reasoning.into());
        self
    }

    /// Collects the turn's continuation state into `sink`.
    #[must_use]
    pub fn with_provider_state(mut self, sink: ProviderStateSink) -> Self {
        self.provider_state = Some(sink);
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    Done(StopReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    Cancelled,
}

pub type ProviderStream =
    Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send + 'static>>;
