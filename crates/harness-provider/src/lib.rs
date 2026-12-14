//! Streaming model-provider abstractions.

#![forbid(unsafe_code)]

mod anthropic;
mod error;
mod mock;
mod openai;
mod provider;
mod retry;
mod types;

pub use anthropic::AnthropicProvider;
pub use error::{ProviderError, ProviderErrorKind};
pub use mock::{ScriptedProvider, text_response};
pub use openai::OpenAiProvider;
pub use provider::ModelProvider;
pub use retry::{RetryPolicy, RetrySafety};
pub use types::{CompletionRequest, ProviderStream, StopReason, StreamEvent};
