//! Extensibility layer for Harness.
//!
//! This crate discovers and interprets the user- and project-supplied files that
//! customise an agent: skills, custom slash commands, hooks, custom agents, and
//! layered instruction ("memory") files. It is a pure library: every filesystem
//! root and environment variable is injected, nothing reads process globals, and
//! a malformed file produces a [`Diagnostic`] instead of aborting startup.

#![forbid(unsafe_code)]

mod diagnostic;
pub mod frontmatter;
mod fsutil;

pub use diagnostic::{Diagnostic, Scope, Severity};
