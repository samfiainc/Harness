//! Safe, transactional coding tools.

#![forbid(unsafe_code)]

mod checkpoint;
mod background;
mod apply_patch;
mod diff;
mod artifacts;
mod edit_file;
mod error;
mod file_index;
mod file_ops;
mod fs;
mod instructions;
mod git;
mod list_files;
mod process_policy;
mod read_file;
mod read_files;
mod redact;
mod registry;
mod repo_map;
pub mod repo_map_go;
pub mod repo_map_java;
mod repo_map_ruby;
pub mod repo_map_cpp;
mod run_command;
mod search;
mod tool;
mod tree;
mod workspace;
mod write_file;

pub use checkpoint::{Checkpoint, CheckpointSummary, RestoreReport};
pub use background::{
    BackgroundProcessError, BackgroundProcessId, BackgroundProcessRegistry,
    BackgroundProcessSnapshot, BackgroundProcessStatus,
};
pub use apply_patch::ApplyPatch;
pub use diff::unified_diff;
pub use artifacts::{ArtifactError, ArtifactRef, ArtifactStore, DEFAULT_MAX_ARTIFACT_BYTES};
pub use edit_file::EditFile;
pub use error::ToolError;
pub use file_index::{FileIndex, FileIndexEntry, FileIndexSnapshot, MetadataFingerprint};
pub use instructions::{
    InstructionFile, MAX_INSTRUCTION_FILE_BYTES, MAX_INSTRUCTION_FILES,
    MAX_INSTRUCTION_TOTAL_BYTES, RepositoryInstructions, discover_instructions,
};
pub use git::{GitDiff, GitStatus};
pub use file_ops::{DeleteFile, MoveFile};
pub use list_files::ListFiles;
pub use process_policy::{
    DangerousOption, ProcessPolicy, ProcessPolicyError, find_dangerous_option,
    validate_working_directory,
};
pub use read_file::ReadFile;
pub use read_files::ReadFiles;
pub use redact::{REDACTED, SecretRedactor, StreamingSecretRedactor};
pub use registry::ToolRegistry;
pub use repo_map::RepositoryMap;
pub use repo_map_ruby::{RubySymbol, extract_ruby_symbols};
pub use run_command::RunCommand;
pub use search::SearchContent;
pub use tool::{SharedTool, Tool, ToolContext, ToolOutput};
pub use tree::DirectoryTree;
pub use workspace::Workspace;
pub use write_file::WriteFile;

/// Construct a registry with non-process standard coding tools.
pub fn standard_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(ApplyPatch).expect("apply_patch registration");
    registry.register(ListFiles).expect("list_files registration");
    registry.register(DirectoryTree).expect("directory_tree registration");
    registry.register(ReadFile).expect("read_file registration");
    registry.register(ReadFiles).expect("read_files registration");
    registry.register(WriteFile).expect("write_file registration");
    registry.register(EditFile).expect("edit_file registration");
    registry.register(DeleteFile).expect("delete_file registration");
    registry.register(MoveFile).expect("move_file registration");
    registry.register(RunCommand).expect("run_command registration");
    registry.register(SearchContent).expect("search_content registration");
    registry.register(RepositoryMap).expect("repository_map registration");
    registry.register(GitStatus).expect("git_status registration");
    registry.register(GitDiff).expect("git_diff registration");
    registry
}
