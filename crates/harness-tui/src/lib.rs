//! Interactive terminal frontend for the Harness agent runtime.

#![forbid(unsafe_code)]

mod app;
#[allow(dead_code)] // consumed by the transcript renderer
mod diff;
#[allow(dead_code)] // consumed by the transcript renderer
mod highlight;
#[allow(dead_code)] // consumed by the transcript renderer
mod markdown;
mod state;
#[allow(dead_code)] // consumed by the markdown and transcript renderers
mod text;
mod theme;
#[allow(dead_code)] // consumed by the transcript renderer
mod tools;
mod ui;

pub use app::run;
pub use state::{
    AppState, InputState, NoticeLevel, RunState, ScrollState, ToolState, ToolStatus,
    TranscriptEntry,
};
pub use theme::{Theme, ThemeName, UnknownTheme};
