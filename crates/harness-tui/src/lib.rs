//! Interactive terminal frontend for the Harness agent runtime.
//!
//! The crate is layered so that almost everything is testable without a terminal:
//!
//! * [`AppState`] is a pure reducer over runtime events plus interaction state.
//! * The render layer turns an `AppState` into a Ratatui frame, and is tested against
//!   Ratatui's `TestBackend`.
//! * [`run`] is the thin async shell that owns the terminal and the agent.
//!
//! Embedders call [`run`] with an [`Agent`](harness_runtime::Agent), a session, and
//! [`TuiOptions`]; the [`CommandHandler`] and [`ApprovalResponder`] traits are the seams
//! through which runtime-backed slash commands and tool approvals are wired in.

#![forbid(unsafe_code)]

mod app;
mod approval;
mod clipboard;
mod commands;
mod completion;
mod diff;
mod gitinfo;
mod highlight;
mod history;
mod input;
mod keymap;
mod keys;
mod markdown;
mod state;
mod terminal;
mod text;
mod theme;
mod tools;
mod transcript;
mod ui;
mod undo;

pub use app::{TuiOptions, run};
pub use approval::{
    APPROVAL_OPTIONS, ApprovalChoice, ApprovalDeliveryError, ApprovalModal, ApprovalRequest,
    ApprovalResponder, ApprovalResponse, ChannelApprovalResponder, UnconfiguredApprovals,
};
pub use commands::{
    COMMANDS, Command, CommandError, CommandHandler, CommandOutcome, CommandSpec, CopyTarget,
    CustomCommands, ExportFormat, UnavailableCommands,
};
pub use completion::{
    Completion, CompletionItem, CompletionKind, MAX_INDEXED_FILES, index_workspace,
};
pub use gitinfo::current_branch;
pub use history::{
    DEFAULT_HISTORY_LIMIT, HISTORY_FILE_NAME, HistorySearch, MAX_HISTORY_ENTRY_BYTES, PromptHistory,
};
pub use input::{InputState, MAX_INPUT_BYTES};
pub use state::{
    AppState, MAX_QUEUED_PROMPTS, MAX_TODOS, MAX_TOOL_OUTPUT_BYTES, NoticeLevel, Overlay, RunState,
    ScrollState, SessionChoice, SessionPicker, Submission, TaskReport, TodoCounts, TodoEntry,
    TodoState, ToolState, ToolStatus, TranscriptEntry,
};
pub use theme::{Theme, ThemeName, UnknownTheme};
pub use transcript::{RenderStats, TranscriptView};
pub use ui::draw;
pub use undo::CheckpointCommands;

#[cfg(test)]
mod test_support {
    /// A fresh, uniquely named directory under the system temp directory.
    pub(crate) fn unique_temp_dir(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "harness-tui-{name}-{}-{}-{:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        std::fs::create_dir_all(&directory).expect("create temp dir");
        // Workspaces are canonicalised by the runtime; hand back the canonical path.
        dunce::canonicalize(directory).expect("canonical temp dir")
    }
}
