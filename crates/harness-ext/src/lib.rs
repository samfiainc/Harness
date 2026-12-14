//! Extensibility layer for Harness.
//!
//! This crate discovers and interprets the user- and project-supplied files that
//! customise an agent: skills, custom slash commands, hooks, custom agents, and
//! layered instruction ("memory") files. It is a pure library: every filesystem
//! root and environment variable is injected, nothing reads process globals, and
//! a malformed file produces a [`Diagnostic`] instead of aborting startup.

#![forbid(unsafe_code)]

pub mod agents;
pub mod commands;
mod diagnostic;
mod env;
mod extension_set;
pub mod frontmatter;
mod fsutil;
pub mod hooks;
mod loader;
pub mod memory;
pub mod skills;

pub use agents::{AgentCatalog, AgentDefinition, ToolAccess};
pub use commands::{
    AttachedFile, Command, CommandCatalog, CommandError, ExpandedCommand, parse_invocation,
};
pub use diagnostic::{Diagnostic, Scope, Severity};
pub use env::{DEFAULT_USER_DIR_NAME, ExtEnv, HARNESS_HOME_VAR};
pub use extension_set::{ExtensionSet, LoadOptions};
pub use memory::{InstructionFile, InstructionLimits, Instructions};
pub use skills::{LoadedSkill, Skill, SkillCatalog, SkillError, SkillTool};
