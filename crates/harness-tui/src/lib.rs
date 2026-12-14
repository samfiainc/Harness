//! Interactive terminal frontend for the Harness agent runtime.

#![forbid(unsafe_code)]

mod app;
#[allow(dead_code)] // wired into the application state next
mod approval;
#[allow(dead_code)] // adopted by the shell in the next commit
mod clipboard;
#[allow(dead_code)] // wired into the application state next
mod commands;
#[allow(dead_code)] // wired into the application state next
mod completion;
#[allow(dead_code)] // consumed by the transcript renderer
mod diff;
#[allow(dead_code)] // consumed by the transcript renderer
mod gitinfo;
mod highlight;
#[allow(dead_code)] // wired into the application state next
mod history;
mod input;
#[allow(dead_code)] // consumed by the transcript renderer
mod markdown;
mod state;
#[allow(dead_code)] // adopted by the shell in the next commit
mod terminal;
#[allow(dead_code)] // consumed by the markdown and transcript renderers
mod text;
mod theme;
#[allow(dead_code)] // consumed by the transcript renderer
mod tools;
mod ui;

pub use app::run;
pub use approval::{
    APPROVAL_OPTIONS, ApprovalChoice, ApprovalDeliveryError, ApprovalModal, ApprovalRequest,
    ApprovalResponder, ApprovalResponse, ChannelApprovalResponder, UnconfiguredApprovals,
};
pub use commands::{
    COMMANDS, Command, CommandError, CommandHandler, CommandOutcome, CommandSpec,
    UnavailableCommands,
};
pub use completion::{
    Completion, CompletionItem, CompletionKind, MAX_INDEXED_FILES, index_workspace,
};
pub use gitinfo::current_branch;
pub use history::{
    DEFAULT_HISTORY_LIMIT, HISTORY_FILE_NAME, MAX_HISTORY_ENTRY_BYTES, PromptHistory,
};
pub use input::{InputState, MAX_INPUT_BYTES};
pub use state::{
    AppState, NoticeLevel, RunState, ScrollState, ToolState, ToolStatus, TranscriptEntry,
};
pub use theme::{Theme, ThemeName, UnknownTheme};
