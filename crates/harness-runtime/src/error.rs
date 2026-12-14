use harness_provider::ProviderError;
use thiserror::Error;

use crate::StoreError;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error("session cannot run while it is {0:?}")]
    InvalidState(harness_core::SessionStatus),
    #[error("invalid workspace: {0}")]
    Workspace(String),
    #[error("checkpoint failed: {0}")]
    Checkpoint(String),
    #[error("provider protocol error: {0}")]
    Protocol(String),
    #[error("run stopped: the model repeated the same tool calls {repeats} times in a row")]
    Stalled { repeats: usize },
    #[error("the prompt was blocked by a hook: {0}")]
    PromptBlocked(String),
    #[error("run cancelled")]
    Cancelled,
}
