//! Streaming model-provider abstractions.
//!
//! [`ModelProvider`] is the boundary between Harness and a model vendor. The
//! adapters translate each vendor's streaming API into [`StreamEvent`]s.
//! [`ProviderRegistry`] builds a provider from a `provider/model` spec,
//! [`RetryingProvider`] and [`FallbackProvider`] add retries and failover, and
//! [`ModelCatalog`] describes model limits and prices. See the crate README.

#![forbid(unsafe_code)]

mod anthropic;
mod catalog;
mod error;
mod fallback;
mod gemini;
mod http;
mod image;
mod mock;
mod ollama;
mod openai;
mod openai_responses;
mod provider;
mod provider_state;
mod rate_limit;
mod reasoning;
mod registry;
mod retry;
mod retrying;
mod tool_args;
mod types;

pub use anthropic::{AnthropicProvider, PromptCaching, ThinkingMismatch};
pub use catalog::{
    CatalogModelId, ModelCapabilities, ModelCatalog, ModelCatalogError, ModelLimits, ModelOption,
    ModelSpec, ProviderId, ReasoningControl, TopEffort, WireModelId,
};
pub use error::{ProviderError, ProviderErrorKind};
pub use fallback::{FallbackProvider, FallbackTarget};
pub use gemini::GeminiProvider;
pub use mock::{ScriptedProvider, text_response};
pub use ollama::OllamaProvider;
pub use openai::{MaxTokensParam, OpenAiProvider};
pub use openai_responses::OpenAiResponsesProvider;
pub use provider::ModelProvider;
pub use provider_state::{MAX_PROVIDER_STATE_BYTES, ProviderStateSink, strip_provider_state};
pub use rate_limit::{RateLimitCache, RateLimitSnapshot, RateLimitTracker, RateLimitWindow};
pub use reasoning::{ReasoningConfig, ReasoningEffort};
pub use registry::{
    ProviderApi, ProviderDescription, ProviderRegistry, RegistryError, ResolvedModel,
    UsageAccounting,
};
pub use retry::{RetryNotice, RetryPolicy, RetrySafety};
pub use retrying::RetryingProvider;
pub use tool_args::{INVALID_TOOL_ARGUMENTS_KEY, invalid_tool_arguments};
pub use types::{
    CompletionRequest, DEFAULT_MAX_OUTPUT_TOKENS, ProviderStream, StopReason, StreamEvent,
};
