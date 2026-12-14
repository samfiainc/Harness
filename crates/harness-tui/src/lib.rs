//! Interactive terminal frontend for the Harness agent runtime.

#![forbid(unsafe_code)]

mod state;

pub use state::{
    AppState, InputState, NoticeLevel, RunState, ScrollState, ToolState, ToolStatus,
    TranscriptEntry,
};
