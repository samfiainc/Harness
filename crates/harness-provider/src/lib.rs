//! Streaming model-provider abstractions.

#![forbid(unsafe_code)]

mod error;
mod mock;
mod openai;
mod provider;
mod types;

pub use error::{ProviderError, ProviderErrorKind};
pub use mock::{ScriptedProvider, text_response};
pub use openai::OpenAiProvider;
pub use provider::ModelProvider;
pub use types::{CompletionRequest, ProviderStream, StopReason, StreamEvent};
