//! Safe, transactional coding tools.

#![forbid(unsafe_code)]

mod edit_file;
mod error;
mod file_ops;
mod fs;
mod list_files;
mod read_file;
mod registry;
mod repo_map;
mod run_command;
mod search;
mod tool;
mod workspace;
mod write_file;

pub use edit_file::EditFile;
pub use error::ToolError;
pub use file_ops::{DeleteFile, MoveFile};
pub use list_files::ListFiles;
pub use read_file::ReadFile;
pub use registry::ToolRegistry;
pub use repo_map::RepositoryMap;
pub use run_command::RunCommand;
pub use search::SearchContent;
pub use tool::{SharedTool, Tool, ToolContext, ToolOutput};
pub use workspace::Workspace;
pub use write_file::WriteFile;

/// Construct a registry with non-process standard coding tools.
pub fn standard_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(ListFiles).expect("list_files registration");
    registry.register(ReadFile).expect("read_file registration");
    registry.register(WriteFile).expect("write_file registration");
    registry.register(EditFile).expect("edit_file registration");
    registry.register(DeleteFile).expect("delete_file registration");
    registry.register(MoveFile).expect("move_file registration");
    registry.register(RunCommand).expect("run_command registration");
    registry.register(SearchContent).expect("search_content registration");
    registry.register(RepositoryMap).expect("repository_map registration");
    registry
}
