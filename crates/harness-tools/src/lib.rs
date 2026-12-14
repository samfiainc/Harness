//! Safe, transactional coding tools.

#![forbid(unsafe_code)]

mod apply_patch;
mod artifacts;
mod background;
mod background_tools;
mod checkpoint;
mod diff;
mod edit_file;
mod error;
mod file_index;
mod file_ops;
mod fs;
mod fuzzy;
mod git;
mod git_tools;
mod glob;
mod html_text;
mod instructions;
mod list_files;
mod multi_edit;
mod process_policy;
mod program;
mod read_file;
mod read_files;
mod redact;
mod registry;
mod repo_map;
pub mod repo_map_cpp;
pub mod repo_map_go;
pub mod repo_map_java;
mod repo_map_ruby;
mod run_command;
mod search;
mod shell;
mod todo;
mod tool;
mod tree;
pub mod truncate;
mod web_fetch;
mod workspace;
mod write_file;

pub use apply_patch::{ApplyPatch, patch_paths};
pub use artifacts::{ArtifactError, ArtifactRef, ArtifactStore, DEFAULT_MAX_ARTIFACT_BYTES};
pub use background::{
    BackgroundOutputChunk, BackgroundProcessError, BackgroundProcessId, BackgroundProcessInfo,
    BackgroundProcessRegistry, BackgroundProcessSnapshot, BackgroundProcessStatus,
    DEFAULT_MAX_RUNNING_PROCESSES,
};
pub use background_tools::{
    BashBackground, BashKill, BashList, BashOutput, SessionToolState, session_tools,
};
pub use checkpoint::{Checkpoint, CheckpointSummary, RestoreReport};
pub use diff::{DiffStats, compact_diff, diff_stats, unified_diff};
pub use edit_file::EditFile;
pub use error::ToolError;
pub use file_index::{FileIndex, FileIndexEntry, FileIndexSnapshot, MetadataFingerprint};
pub use file_ops::{DeleteFile, MoveFile};
pub use git::{GitDiff, GitStatus};
pub use git_tools::{GitBlame, GitBranch, GitCommit, GitLog, GitShow};
pub use glob::Glob;
pub use html_text::{HtmlText, html_to_text, html_to_text_with};
pub use instructions::{
    InstructionFile, MAX_INSTRUCTION_FILE_BYTES, MAX_INSTRUCTION_FILES,
    MAX_INSTRUCTION_TOTAL_BYTES, RepositoryInstructions, discover_instructions,
};
pub use list_files::ListFiles;
pub use multi_edit::MultiEdit;
pub use process_policy::{
    CommandClassification, CommandRisk, DangerousOption, ProcessPolicy, ProcessPolicyError,
    classify_argv, classify_command, find_dangerous_option, validate_working_directory,
};
pub use program::resolve_program;
pub use read_file::ReadFile;
pub use read_files::ReadFiles;
pub use redact::{REDACTED, SecretRedactor, StreamingSecretRedactor};
pub use registry::ToolRegistry;
pub use repo_map::RepositoryMap;
pub use repo_map_ruby::{RubySymbol, extract_ruby_symbols};
pub use run_command::RunCommand;
pub use search::SearchContent;
pub use shell::{Bash, EnvPolicy, ShellConfig, is_sensitive_env_name};
pub use todo::{
    MAX_TODO_CONTENT_BYTES, MAX_TODO_ID_BYTES, MAX_TODO_ITEMS, TodoCounts, TodoError, TodoItem,
    TodoList, TodoPriority, TodoRead, TodoStatus, TodoWrite, render_todos, todo_counts,
};
pub use tool::{SharedTool, Tool, ToolContext, ToolOutput};
pub use tree::DirectoryTree;
pub use truncate::{Truncated, truncate_head, truncate_line, truncate_middle};
pub use web_fetch::{
    AddressClass, BlockedAddress, DEFAULT_MAX_DOWNLOAD_BYTES, DEFAULT_MAX_REDIRECTS, WebFetch,
    classify_address,
};
pub use workspace::Workspace;
pub use write_file::WriteFile;

/// Construct a registry with the standard coding tools.
///
/// Tools that keep per-session state (background processes, the todo list) get a fresh
/// [`SessionToolState`]. To share or inspect that state, build the registry yourself and
/// register [`session_tools`] with your own state.
pub fn standard_registry() -> ToolRegistry {
    registry_with_state(SessionToolState::default())
}

/// The standard tools, with the shell tools and per-session tools sharing
/// `state`: its shell configuration (including any sandbox), background
/// processes, and task list.
///
/// When the shell is sandboxed, the direct-argv `run_command` tool is left
/// out: it spawns processes without the shell, so it would not be confined.
pub fn registry_with_state(state: SessionToolState) -> ToolRegistry {
    let sandboxed = state.shell.sandbox_backend().is_some();
    let mut registry = ToolRegistry::new();
    registry.register(ApplyPatch).expect("apply_patch registration");
    registry.register(ListFiles).expect("list_files registration");
    registry.register(DirectoryTree).expect("directory_tree registration");
    registry.register(ReadFile).expect("read_file registration");
    registry.register(ReadFiles).expect("read_files registration");
    registry.register(WriteFile).expect("write_file registration");
    registry.register(EditFile).expect("edit_file registration");
    registry.register(MultiEdit).expect("multi_edit registration");
    registry.register(DeleteFile).expect("delete_file registration");
    registry.register(MoveFile).expect("move_file registration");
    if !sandboxed {
        registry.register(RunCommand).expect("run_command registration");
    }
    registry.register(Bash::new(state.shell.clone())).expect("bash registration");
    registry.register(SearchContent).expect("search_content registration");
    registry.register(Glob).expect("glob registration");
    registry.register(RepositoryMap).expect("repository_map registration");
    registry.register(GitStatus).expect("git_status registration");
    registry.register(GitDiff).expect("git_diff registration");
    registry.register(GitLog).expect("git_log registration");
    registry.register(GitShow).expect("git_show registration");
    registry.register(GitBlame).expect("git_blame registration");
    registry.register(GitBranch).expect("git_branch registration");
    registry.register(GitCommit).expect("git_commit registration");
    registry.register(WebFetch::new()).expect("web_fetch registration");
    for tool in session_tools(state) {
        registry.register_shared(tool).expect("session tool registration");
    }
    // Classification only applies to registered tools, so it comes last.
    classify_standard_tools(&mut registry);
    registry
}

/// Tools that only observe the workspace and may run concurrently.
pub const READ_TOOLS: &[&str] = &[
    "list_files",
    "directory_tree",
    "read_file",
    "read_files",
    "search_content",
    "glob",
    "repository_map",
    "git_status",
    "git_diff",
    "git_log",
    "git_show",
    "git_blame",
    "git_branch",
    "todo_read",
    // The task list is the agent's own scratch state, not the workspace:
    // updating it needs no approval.
    "todo_write",
    "bash_output",
    "bash_list",
];

/// Tools that modify workspace files through checkpointed transactions.
pub const EDIT_TOOLS: &[&str] =
    &["apply_patch", "write_file", "edit_file", "multi_edit", "delete_file", "move_file"];

/// Tools that start or control processes.
pub const EXECUTE_TOOLS: &[&str] =
    &["run_command", "bash", "bash_background", "bash_kill", "git_commit"];

/// Tools that contact the network.
pub const NETWORK_TOOLS: &[&str] = &["web_fetch"];

/// Apply the standard side-effect classification to whichever of the standard
/// tools are present in `registry`.
pub fn classify_standard_tools(registry: &mut ToolRegistry) {
    use harness_core::ToolKind;
    registry
        .classify(ToolKind::Read, READ_TOOLS)
        .classify(ToolKind::Edit, EDIT_TOOLS)
        .classify(ToolKind::Execute, EXECUTE_TOOLS)
        .classify(ToolKind::Network, NETWORK_TOOLS);
}
