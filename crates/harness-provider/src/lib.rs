//! Streaming model-provider abstractions.

#![forbid(unsafe_code)]

mod anthropic;
mod error;
mod gemini;
mod mock;
mod ollama;
mod openai;
mod provider;
mod types;

pub use anthropic::AnthropicProvider;
pub use error::{ProviderError, ProviderErrorKind};
pub use gemini::GeminiProvider;
pub use mock::{ScriptedProvider, text_response};
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use provider::ModelProvider;
pub use types::{CompletionRequest, ProviderStream, StopReason, StreamEvent};
