//! Streaming model-provider abstractions.

#![forbid(unsafe_code)]

mod anthropic;
mod error;
mod mock;
mod openai;
mod provider;
mod rate_limit;
mod types;

pub use anthropic::AnthropicProvider;
pub use error::{ProviderError, ProviderErrorKind};
pub use mock::{ScriptedProvider, text_response};
pub use openai::OpenAiProvider;
pub use provider::ModelProvider;
pub use rate_limit::{RateLimitCache, RateLimitSnapshot, RateLimitWindow};
pub use types::{CompletionRequest, ProviderStream, StopReason, StreamEvent};
