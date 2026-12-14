//! Deterministic authorization for prepared tool effects.
//!
//! Policy evaluation is side-effect free: it does not access the filesystem,
//! resolve DNS names, or inspect the process environment. Preparation must
//! therefore resolve paths and destinations before constructing an
//! [`EffectRequest`]. Malformed policies and requests are rejected instead of
//! being treated as allowed.

use std::{ffi::OsString, path::PathBuf};

/// A side-effect descriptor authorized as a single unit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EffectRequest {
    /// Filesystem accesses, using canonical absolute paths.
    pub paths: Vec<PathEffect>,
    /// A directly invoked command, without shell interpretation.
    pub command: Option<CommandEffect>,
    /// Network destinations with resolved numeric ports.
    pub network: Vec<NetworkEffect>,
}

/// A filesystem access requested by a prepared effect.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathEffect {
    pub path: PathBuf,
    pub access: PathAccess,
}

/// The kind of filesystem access requested or authorized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathAccess {
    Read,
    Write,
}

/// A prepared direct process invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandEffect {
    /// The executable followed by its arguments. No shell parsing is applied.
    pub argv: Vec<OsString>,
}

/// A prepared network destination.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkEffect {
    /// An IP address or ASCII DNS name. IPv6 addresses are not bracketed.
    pub host: String,
    pub port: u16,
}

/// A rule's resource matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffectMatcher {
    Path(PathMatcher),
    Argv(ArgvMatcher),
    Network(NetworkMatcher),
}

/// Matches a path itself or one of its descendants for one access kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathMatcher {
    /// A canonical absolute file or directory path.
    pub path: PathBuf,
    pub access: PathAccess,
}

/// Matches an argv vector by whole-element prefix.
///
/// For example, `["git", "status"]` matches `["git", "status", "--short"]`,
/// but does not match `["git", "status-full"]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArgvMatcher {
    pub argv: Vec<OsString>,
}

/// Matches an exact host and, when specified, an exact port.
///
/// DNS names are matched case-insensitively and a single trailing root dot is
/// ignored. IP addresses are compared in their canonical representation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkMatcher {
    pub host: String,
    /// `None` matches any validated request port.
    pub port: Option<u16>,
}
