//! Interactive terminal frontend for the Harness agent runtime.

#![forbid(unsafe_code)]

mod app;
mod state;
mod ui;

pub use app::run;
pub use state::{
    AppState, InputState, NoticeLevel, RunState, ScrollState, ToolState, ToolStatus,
    TranscriptEntry,
};
