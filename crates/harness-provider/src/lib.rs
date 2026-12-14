//! Streaming model-provider abstractions.

#![forbid(unsafe_code)]

mod anthropic;
mod catalog;
mod error;
mod gemini;
mod mock;
mod ollama;
mod openai;
mod openai_responses;
mod provider;
mod rate_limit;
mod retry;
mod types;

pub use anthropic::{AnthropicProvider, PromptCaching};
pub use catalog::{
    CatalogModelId, ModelCapabilities, ModelCatalog, ModelCatalogError, ModelLimits, ModelOption,
    ModelSpec, ProviderId, WireModelId,
};
pub use error::{ProviderError, ProviderErrorKind};
pub use gemini::GeminiProvider;
pub use mock::{ScriptedProvider, text_response};
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use openai_responses::OpenAiResponsesProvider;
pub use provider::ModelProvider;
pub use rate_limit::{RateLimitCache, RateLimitSnapshot, RateLimitWindow};
pub use retry::{RetryPolicy, RetrySafety};
pub use types::{CompletionRequest, ProviderStream, StopReason, StreamEvent};
