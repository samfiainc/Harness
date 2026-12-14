//! The sandbox policy: what a command may read, write and connect to.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::env::{EnvInherit, EnvPolicy};
use crate::error::PolicyError;
use crate::network::NetworkPolicy;

/// Overall strictness of a [`SandboxPolicy`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// No writes outside the temporary directory selected by [`TmpDirPolicy`].
    ReadOnly,
    /// Writes only below [`SandboxPolicy::writable_roots`] and the temporary directory.
    #[default]
    WorkspaceWrite,
    /// No sandbox at all. Every other field except [`SandboxPolicy::env`] is ignored.
    DangerFullAccess,
}

/// How temporary directories are exposed to the command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TmpDirPolicy {
    /// A fresh, private, writable directory exported as `TMPDIR` and removed afterwards. The
    /// host's shared temporary directories stay read-only (Seatbelt) or hidden (bubblewrap).
    #[default]
    Private,
    /// The host's shared temporary directories (`/tmp`, `/var/tmp`, `$TMPDIR`) are writable.
    Shared,
    /// No writable temporary directory.
    None,
}

/// What a sandboxed command may do.
///
/// Construct one with [`SandboxPolicy::builder`] or one of the shortcuts, then hand it to a
/// [`SandboxBackend`](crate::SandboxBackend). Backends call [`canonicalize`](Self::canonicalize)
/// themselves, so a deserialized policy is validated before it is enforced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxPolicy {
    /// Overall strictness.
    pub mode: SandboxMode,
    /// Directories the command may write below (only with [`SandboxMode::WorkspaceWrite`]).
    pub writable_roots: Vec<PathBuf>,
    /// `None` lets the command read the whole filesystem. `Some` denies reads by default and
    /// allows only these roots, the writable roots, the temporary directory and the platform's
    /// system directories needed to start programs.
    pub readable_roots: Option<Vec<PathBuf>>,
    /// Paths that stay read-only even when they are inside a writable root.
    pub read_only_paths: Vec<PathBuf>,
    /// Paths that can be neither read nor written, whatever the other fields say.
    pub denied_paths: Vec<PathBuf>,
    /// Network access.
    pub network: NetworkPolicy,
    /// When `false` (the default) the top-level `.git` of every writable root stays read-only, so
    /// a command cannot rewrite history, hooks or repository configuration.
    pub allow_git_dir_write: bool,
    /// Environment passthrough rules.
    pub env: EnvPolicy,
    /// Temporary directory handling.
    pub tmp: TmpDirPolicy,
}

impl Default for SandboxPolicy {
    /// The most restrictive policy: read-only, no network.
    fn default() -> Self {
        Self::read_only()
    }
}

impl SandboxPolicy {
    /// Read-only filesystem, no network, private temporary directory.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            mode: SandboxMode::ReadOnly,
            writable_roots: Vec::new(),
            readable_roots: None,
            read_only_paths: Vec::new(),
            denied_paths: Vec::new(),
            network: NetworkPolicy::Denied,
            allow_git_dir_write: false,
            env: EnvPolicy::default(),
            tmp: TmpDirPolicy::Private,
        }
    }

    /// Writes below `root` only, no network, private temporary directory.
    #[must_use]
    pub fn workspace_write(root: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::WorkspaceWrite,
            writable_roots: vec![root.into()],
            ..Self::read_only()
        }
    }

    /// No sandbox. Only use after explicit user approval.
    #[must_use]
    pub fn danger_full_access() -> Self {
        Self {
            mode: SandboxMode::DangerFullAccess,
            network: NetworkPolicy::Allowed,
            tmp: TmpDirPolicy::Shared,
            ..Self::read_only()
        }
    }

    /// Start building a policy with the given mode.
    #[must_use]
    pub fn builder(mode: SandboxMode) -> SandboxPolicyBuilder {
        let policy = match mode {
            SandboxMode::ReadOnly => Self::read_only(),
            SandboxMode::WorkspaceWrite => {
                Self { mode: SandboxMode::WorkspaceWrite, ..Self::read_only() }
            }
            SandboxMode::DangerFullAccess => Self::danger_full_access(),
        };
        SandboxPolicyBuilder { policy }
    }

    /// Whether this policy asks for any confinement.
    #[must_use]
    pub fn is_sandboxed(&self) -> bool {
        self.mode != SandboxMode::DangerFullAccess
    }

    /// Writable roots that apply in the current mode.
    #[must_use]
    pub fn effective_writable_roots(&self) -> &[PathBuf] {
        match self.mode {
            SandboxMode::WorkspaceWrite => &self.writable_roots,
            SandboxMode::ReadOnly | SandboxMode::DangerFullAccess => &[],
        }
    }

    /// Paths that must stay read-only inside writable locations: [`Self::read_only_paths`] plus,
    /// unless [`Self::allow_git_dir_write`] is set, `<root>/.git` for every writable root.
    #[must_use]
    pub fn protected_paths(&self) -> Vec<PathBuf> {
        let mut protected = self.read_only_paths.clone();
        if !self.allow_git_dir_write {
            protected.extend(self.effective_writable_roots().iter().map(|root| root.join(".git")));
        }
        protected.sort();
        protected.dedup();
        protected
    }
}

impl SandboxPolicy {
    /// Check the policy without touching the filesystem.
    ///
    /// Every path must be absolute, valid UTF-8, free of `..` components and control characters;
    /// `/` may not be writable; a read-only policy may not list writable roots; host rules and
    /// environment names must be well formed.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.env.validate()?;
        if !self.is_sandboxed() {
            return Ok(());
        }
        for (field, paths) in self.path_fields() {
            for path in paths {
                check_path(field, path)?;
            }
        }
        if self.mode == SandboxMode::ReadOnly && !self.writable_roots.is_empty() {
            return Err(PolicyError::WritableRootsInReadOnly);
        }
        if self.writable_roots.iter().any(|root| is_filesystem_root(root)) {
            return Err(PolicyError::RootWritable);
        }
        self.network.host_rules()?;
        Ok(())
    }

    fn path_fields(&self) -> [(&'static str, &[PathBuf]); 4] {
        [
            ("writable_roots", self.writable_roots.as_slice()),
            ("readable_roots", self.readable_roots.as_deref().unwrap_or_default()),
            ("read_only_paths", self.read_only_paths.as_slice()),
            ("denied_paths", self.denied_paths.as_slice()),
        ]
    }
}

impl SandboxPolicy {
    /// Validate the policy and resolve every path against the filesystem.
    ///
    /// OS sandboxes match on fully resolved paths, so a rule written against a symlink (for
    /// example `/tmp` on macOS) would silently not apply. The returned policy has:
    ///
    /// * writable and readable roots canonicalized (they must exist);
    /// * read-only and denied paths resolved as far as they exist, keeping any missing tail;
    /// * the resolved target of a symlinked `<root>/.git` added to the read-only paths;
    /// * every list sorted and de-duplicated.
    ///
    /// A policy in [`SandboxMode::DangerFullAccess`] is returned unchanged.
    pub fn canonicalize(&self) -> Result<Self, PolicyError> {
        self.validate()?;
        if !self.is_sandboxed() {
            return Ok(self.clone());
        }
        let mut resolved = self.clone();
        resolved.writable_roots = resolve_all("writable_roots", &self.writable_roots, true)?;
        if resolved.writable_roots.iter().any(|root| is_filesystem_root(root)) {
            return Err(PolicyError::RootWritable);
        }
        resolved.readable_roots = match &self.readable_roots {
            Some(roots) => Some(resolve_all("readable_roots", roots, true)?),
            None => None,
        };
        resolved.read_only_paths = resolve_all("read_only_paths", &self.read_only_paths, false)?;
        if !self.allow_git_dir_write {
            let git_dirs = resolved
                .effective_writable_roots()
                .iter()
                .map(|root| resolve("writable_roots", &root.join(".git"), false))
                .collect::<Result<Vec<_>, _>>()?;
            resolved.read_only_paths.extend(git_dirs);
            sort_dedup(&mut resolved.read_only_paths);
        }
        resolved.denied_paths = resolve_all("denied_paths", &self.denied_paths, false)?;
        Ok(resolved)
    }
}

fn resolve_all(
    field: &'static str,
    paths: &[PathBuf],
    must_exist: bool,
) -> Result<Vec<PathBuf>, PolicyError> {
    let mut resolved =
        paths.iter().map(|path| resolve(field, path, must_exist)).collect::<Result<Vec<_>, _>>()?;
    sort_dedup(&mut resolved);
    Ok(resolved)
}

fn sort_dedup(paths: &mut Vec<PathBuf>) {
    paths.sort();
    paths.dedup();
}

/// Canonicalize `path`. Unless `must_exist`, a missing tail is kept verbatim below the deepest
/// ancestor that does exist.
pub(crate) fn resolve(
    field: &'static str,
    path: &Path,
    must_exist: bool,
) -> Result<PathBuf, PolicyError> {
    let unresolvable = |error: std::io::Error| PolicyError::Unresolvable {
        field,
        path: path.to_path_buf(),
        reason: error.to_string(),
    };
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match dunce::canonicalize(&existing) {
            Ok(mut resolved) => {
                resolved.extend(missing.iter().rev());
                return Ok(resolved);
            }
            Err(error) if !must_exist && error.kind() == std::io::ErrorKind::NotFound => {
                let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                    return Err(unresolvable(error));
                };
                missing.push(name.to_owned());
                existing = parent.to_path_buf();
            }
            Err(error) => return Err(unresolvable(error)),
        }
    }
}

impl SandboxPolicy {
    /// A stable identifier for what this policy permits, for keying remembered approvals.
    ///
    /// The value is the lowercase hex SHA-256 of a versioned, length-prefixed encoding of every
    /// field. It does not depend on the order or duplication of list entries, on the process, or
    /// on the platform's hasher, so it can be persisted. Two policies that differ in any
    /// enforceable way have different fingerprints.
    ///
    /// The fingerprint covers the policy as written. Fingerprint the result of
    /// [`canonicalize`](Self::canonicalize) to treat symlinked spellings of a path as equal.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut encoder = Encoder(Sha256::new());
        encoder.field(b"harness-sandbox-policy", b"v1");
        encoder.field(
            b"mode",
            match self.mode {
                SandboxMode::ReadOnly => b"read-only",
                SandboxMode::WorkspaceWrite => b"workspace-write",
                SandboxMode::DangerFullAccess => b"danger-full-access",
            },
        );
        encoder.paths(b"writable_roots", &self.writable_roots);
        match &self.readable_roots {
            Some(roots) => encoder.paths(b"readable_roots", roots),
            None => encoder.field(b"readable_roots", b"all"),
        }
        encoder.paths(b"read_only_paths", &self.read_only_paths);
        encoder.paths(b"denied_paths", &self.denied_paths);
        match &self.network {
            NetworkPolicy::Denied => encoder.field(b"network", b"denied"),
            NetworkPolicy::Allowed => encoder.field(b"network", b"allowed"),
            NetworkPolicy::AllowHosts(hosts) => {
                let hosts = hosts.iter().map(|host| host.trim().to_ascii_lowercase());
                encoder.set(b"network_hosts", hosts.map(String::into_bytes).collect());
            }
        }
        encoder.field(b"allow_git_dir_write", &[u8::from(self.allow_git_dir_write)]);
        encoder.field(
            b"tmp",
            match self.tmp {
                TmpDirPolicy::Private => b"private",
                TmpDirPolicy::Shared => b"shared",
                TmpDirPolicy::None => b"none",
            },
        );
        encoder.field(
            b"env_inherit",
            match self.env.inherit {
                EnvInherit::All => b"all",
                EnvInherit::Core => b"core",
                EnvInherit::None => b"none",
            },
        );
        let patterns = |patterns: &[String]| {
            patterns.iter().map(|pattern| pattern.to_uppercase().into_bytes()).collect()
        };
        encoder.set(b"env_include", patterns(&self.env.include));
        encoder.set(b"env_exclude", patterns(&self.env.exclude));
        encoder.field(b"env_scrub_secrets", &[u8::from(self.env.scrub_secrets)]);
        encoder.count(b"env_set", self.env.set.len());
        for (name, value) in &self.env.set {
            encoder.field(name.as_bytes(), value.as_bytes());
        }
        encoder.0.finalize().iter().fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }
}

/// Length-prefixed encoding so that no two distinct policies share a byte stream.
struct Encoder(Sha256);

impl Encoder {
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn field(&mut self, name: &[u8], value: &[u8]) {
        self.bytes(name);
        self.bytes(value);
    }

    fn count(&mut self, name: &[u8], count: usize) {
        self.field(name, &(count as u64).to_le_bytes());
    }

    fn set(&mut self, name: &[u8], mut values: Vec<Vec<u8>>) {
        values.sort();
        values.dedup();
        self.count(name, values.len());
        for value in &values {
            self.bytes(value);
        }
    }

    fn paths(&mut self, name: &[u8], paths: &[PathBuf]) {
        // `components()` drops redundant separators and `.` so equivalent spellings agree.
        let normalized = |path: &PathBuf| {
            path.components().collect::<PathBuf>().into_os_string().into_encoded_bytes()
        };
        self.set(name, paths.iter().map(normalized).collect());
    }
}

/// Lexical checks shared by every path in a policy and by command working directories.
pub(crate) fn check_path(field: &'static str, path: &Path) -> Result<(), PolicyError> {
    let owned = || path.to_path_buf();
    let Some(text) = path.to_str() else {
        return Err(PolicyError::NotUtf8 { field, path: owned() });
    };
    if text.chars().any(char::is_control) {
        return Err(PolicyError::ControlCharacter { field, path: owned() });
    }
    if !path.is_absolute() {
        return Err(PolicyError::NotAbsolute { field, path: owned() });
    }
    if path.components().any(|component| component == Component::ParentDir) {
        return Err(PolicyError::ParentTraversal { field, path: owned() });
    }
    Ok(())
}

fn is_filesystem_root(path: &Path) -> bool {
    path.components().all(|component| matches!(component, Component::RootDir | Component::CurDir))
}

/// Builder for [`SandboxPolicy`].
#[derive(Clone, Debug)]
pub struct SandboxPolicyBuilder {
    policy: SandboxPolicy,
}

impl SandboxPolicyBuilder {
    /// Add a directory the command may write below.
    #[must_use]
    pub fn writable_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.policy.writable_roots.push(root.into());
        self
    }

    /// Add several writable roots.
    #[must_use]
    pub fn writable_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.policy.writable_roots.extend(roots.into_iter().map(Into::into));
        self
    }

    /// Deny reads by default and allow `root`. May be called repeatedly.
    #[must_use]
    pub fn readable_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.policy.readable_roots.get_or_insert_with(Vec::new).push(root.into());
        self
    }

    /// Deny reads by default without adding a root (system directories and writable roots stay
    /// readable).
    #[must_use]
    pub fn restrict_reads(mut self) -> Self {
        self.policy.readable_roots.get_or_insert_with(Vec::new);
        self
    }

    /// Keep `path` read-only even inside a writable root.
    #[must_use]
    pub fn read_only_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.policy.read_only_paths.push(path.into());
        self
    }

    /// Make `path` unreadable and unwritable.
    #[must_use]
    pub fn deny_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.policy.denied_paths.push(path.into());
        self
    }

    /// Set the network policy.
    #[must_use]
    pub fn network(mut self, network: NetworkPolicy) -> Self {
        self.policy.network = network;
        self
    }

    /// Allow outbound connections only to a filtering proxy listening on loopback `port`, and
    /// point the conventional proxy variables at it.
    ///
    /// This is the supported way to get host-name filtering: the kernel confines the command to
    /// the proxy and the proxy decides which hosts are reachable. Running the proxy is the
    /// caller's job.
    #[must_use]
    pub fn loopback_proxy(mut self, port: u16) -> Self {
        self.policy.network = NetworkPolicy::AllowHosts(vec![format!("127.0.0.1:{port}")]);
        let url = format!("http://127.0.0.1:{port}");
        for name in
            ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]
        {
            self.policy.env.set.insert(name.to_owned(), url.clone());
        }
        self.policy.env.exclude.extend(["NO_PROXY".to_owned(), "no_proxy".to_owned()]);
        self
    }

    /// Allow or forbid writes to the top-level `.git` of writable roots.
    #[must_use]
    pub fn allow_git_dir_write(mut self, allow: bool) -> Self {
        self.policy.allow_git_dir_write = allow;
        self
    }

    /// Set the environment passthrough rules.
    #[must_use]
    pub fn env(mut self, env: EnvPolicy) -> Self {
        self.policy.env = env;
        self
    }

    /// Set the temporary directory handling.
    #[must_use]
    pub fn tmp(mut self, tmp: TmpDirPolicy) -> Self {
        self.policy.tmp = tmp;
        self
    }

    /// Validate the policy and resolve its paths; see [`SandboxPolicy::canonicalize`].
    pub fn build(self) -> Result<SandboxPolicy, PolicyError> {
        self.policy.canonicalize()
    }

    /// Return the policy exactly as written, without validation.
    #[must_use]
    pub fn build_unchecked(self) -> SandboxPolicy {
        self.policy
    }
}

// These cases spell paths the POSIX way (`/w`, `/tmp`), which Windows does not consider
// absolute. No backend confines anything there, so the module is Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn default_is_the_most_restrictive_policy() {
        let policy = SandboxPolicy::default();
        assert_eq!(policy.mode, SandboxMode::ReadOnly);
        assert_eq!(policy.network, NetworkPolicy::Denied);
        assert_eq!(policy.tmp, TmpDirPolicy::Private);
        assert!(!policy.allow_git_dir_write);
        assert!(policy.is_sandboxed());
        assert!(!SandboxPolicy::danger_full_access().is_sandboxed());
    }

    #[test]
    fn writable_roots_only_apply_in_workspace_write() {
        let mut policy = SandboxPolicy::workspace_write("/work");
        assert_eq!(policy.effective_writable_roots(), [PathBuf::from("/work")]);
        policy.mode = SandboxMode::ReadOnly;
        assert!(policy.effective_writable_roots().is_empty());
        policy.mode = SandboxMode::DangerFullAccess;
        assert!(policy.effective_writable_roots().is_empty());
    }

    #[test]
    fn git_directories_are_protected_by_default() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/b", "/a"])
            .read_only_path("/a/secrets")
            .read_only_path("/a/.git")
            .build_unchecked();
        assert_eq!(
            policy.protected_paths(),
            ["/a/.git", "/a/secrets", "/b/.git"].map(PathBuf::from)
        );
        let open = SandboxPolicy { allow_git_dir_write: true, ..policy };
        assert_eq!(open.protected_paths(), ["/a/.git", "/a/secrets"].map(PathBuf::from));
    }

    #[test]
    fn builder_sets_every_field() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/w")
            .restrict_reads()
            .readable_root("/r")
            .deny_path("/home/u/.ssh")
            .network(NetworkPolicy::Allowed)
            .allow_git_dir_write(true)
            .env(EnvPolicy::inherit_all())
            .tmp(TmpDirPolicy::Shared)
            .build_unchecked();
        assert_eq!(policy.writable_roots, [PathBuf::from("/w")]);
        assert_eq!(policy.readable_roots, Some(vec![PathBuf::from("/r")]));
        assert_eq!(policy.denied_paths, [PathBuf::from("/home/u/.ssh")]);
        assert_eq!(policy.network, NetworkPolicy::Allowed);
        assert!(policy.allow_git_dir_write);
        assert_eq!(policy.env, EnvPolicy::inherit_all());
        assert_eq!(policy.tmp, TmpDirPolicy::Shared);
    }

    #[test]
    fn loopback_proxy_confines_network_and_exports_proxy_variables() {
        let policy =
            SandboxPolicy::builder(SandboxMode::ReadOnly).loopback_proxy(3128).build_unchecked();
        assert_eq!(policy.network, NetworkPolicy::AllowHosts(vec!["127.0.0.1:3128".into()]));
        assert_eq!(policy.env.set["HTTPS_PROXY"], "http://127.0.0.1:3128");
        assert_eq!(policy.env.set["all_proxy"], "http://127.0.0.1:3128");
        assert!(policy.env.exclude.contains(&"NO_PROXY".to_owned()));
    }

    #[test]
    fn serde_round_trips_and_uses_kebab_case() {
        let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root("/w")
            .readable_root("/r")
            .network(NetworkPolicy::AllowHosts(vec!["localhost:1".into()]))
            .build_unchecked();
        let json = serde_json::to_value(&policy).unwrap();
        assert_eq!(json["mode"], "workspace-write");
        assert_eq!(json["tmp"], "private");
        assert_eq!(json["network"]["allow-hosts"][0], "localhost:1");
        assert_eq!(serde_json::from_value::<SandboxPolicy>(json).unwrap(), policy);
    }

    #[test]
    fn deserialization_defaults_to_restrictive_and_rejects_unknown_fields() {
        let policy: SandboxPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, SandboxPolicy::read_only());
        let partial: SandboxPolicy =
            serde_json::from_str(r#"{"mode":"workspace-write","network":"allowed"}"#).unwrap();
        assert_eq!(partial.mode, SandboxMode::WorkspaceWrite);
        assert_eq!(partial.network, NetworkPolicy::Allowed);
        assert!(serde_json::from_str::<SandboxPolicy>(r#"{"writeable_roots":[]}"#).is_err());
    }

    fn workspace(root: &str) -> SandboxPolicy {
        SandboxPolicy::workspace_write(root)
    }

    #[test]
    fn validation_accepts_well_formed_policies() {
        assert_eq!(SandboxPolicy::read_only().validate(), Ok(()));
        assert_eq!(workspace("/work/space dir/üñí").validate(), Ok(()));
        assert_eq!(SandboxPolicy::danger_full_access().validate(), Ok(()));
    }

    #[test]
    fn validation_rejects_relative_and_traversing_paths() {
        assert_eq!(
            workspace("work").validate(),
            Err(PolicyError::NotAbsolute { field: "writable_roots", path: "work".into() })
        );
        assert_eq!(
            workspace("/work/../etc").validate(),
            Err(PolicyError::ParentTraversal {
                field: "writable_roots",
                path: "/work/../etc".into()
            })
        );
        let denied = SandboxPolicy { denied_paths: vec!["~/.ssh".into()], ..workspace("/w") };
        assert!(matches!(
            denied.validate(),
            Err(PolicyError::NotAbsolute { field: "denied_paths", .. })
        ));
        let readable =
            SandboxPolicy { readable_roots: Some(vec!["rel".into()]), ..workspace("/w") };
        assert!(matches!(
            readable.validate(),
            Err(PolicyError::NotAbsolute { field: "readable_roots", .. })
        ));
        let read_only =
            SandboxPolicy { read_only_paths: vec!["/w/../x".into()], ..workspace("/w") };
        assert!(matches!(
            read_only.validate(),
            Err(PolicyError::ParentTraversal { field: "read_only_paths", .. })
        ));
    }

    #[test]
    fn validation_rejects_control_characters() {
        for bad in ["/work/a\nb", "/work/a\0b", "/work/\u{1b}[0m"] {
            assert!(
                matches!(workspace(bad).validate(), Err(PolicyError::ControlCharacter { .. })),
                "{bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn validation_rejects_non_utf8_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let policy = workspace("/w");
        let policy = SandboxPolicy {
            writable_roots: vec![PathBuf::from(OsStr::from_bytes(b"/w/\xff"))],
            ..policy
        };
        assert!(matches!(policy.validate(), Err(PolicyError::NotUtf8 { .. })));
    }

    #[test]
    fn validation_rejects_a_writable_filesystem_root() {
        for root in ["/", "//", "/."] {
            assert_eq!(workspace(root).validate(), Err(PolicyError::RootWritable), "{root}");
        }
    }

    #[test]
    fn validation_rejects_writable_roots_in_read_only_mode() {
        let policy = SandboxPolicy { mode: SandboxMode::ReadOnly, ..workspace("/w") };
        assert_eq!(policy.validate(), Err(PolicyError::WritableRootsInReadOnly));
    }

    #[test]
    fn validation_checks_hosts_and_environment() {
        let hosts = SandboxPolicy {
            network: NetworkPolicy::AllowHosts(vec!["bad host".into()]),
            ..workspace("/w")
        };
        assert!(matches!(hosts.validate(), Err(PolicyError::InvalidHost { .. })));
        let mut env = workspace("/w");
        env.env.include.push("A=B".into());
        assert!(matches!(env.validate(), Err(PolicyError::InvalidEnvName(_))));
    }

    #[test]
    fn full_access_skips_path_checks_but_not_environment_checks() {
        let mut policy = SandboxPolicy::danger_full_access();
        policy.writable_roots.push("relative".into());
        assert_eq!(policy.validate(), Ok(()));
        policy.env.exclude.push(String::new());
        assert!(policy.validate().is_err());
    }

    #[test]
    fn fingerprint_is_stable_across_releases() {
        // Persisted approvals are keyed on these values: changing them invalidates every stored
        // approval, so a change here must be deliberate (bump the `v1` tag).
        assert_eq!(
            SandboxPolicy::read_only().fingerprint(),
            "35f099a7f6dc15448c3e491f45c5a2307baad860b918947689a44d97c7a26891"
        );
        assert_eq!(
            SandboxPolicy::workspace_write("/work").fingerprint(),
            "06509078a93cc089cff1c6adb86943704e6f3400015cba034a879f078a25c69a"
        );
    }

    #[test]
    fn fingerprint_ignores_order_duplicates_and_spelling() {
        let a = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/a", "/b"])
            .network(NetworkPolicy::AllowHosts(vec!["Localhost:1".into(), "b.test".into()]))
            .build_unchecked();
        let b = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_roots(["/b/", "/a/.", "/a"])
            .network(NetworkPolicy::AllowHosts(vec!["b.test".into(), " localhost:1".into()]))
            .build_unchecked();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint().len(), 64);
        assert!(a.fingerprint().chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn fingerprint_changes_with_every_enforceable_field() {
        let base = SandboxPolicy::workspace_write("/a");
        let mut variants = vec![
            SandboxPolicy { mode: SandboxMode::DangerFullAccess, ..base.clone() },
            SandboxPolicy { writable_roots: vec!["/b".into()], ..base.clone() },
            SandboxPolicy { writable_roots: vec!["/a".into(), "/b".into()], ..base.clone() },
            SandboxPolicy { readable_roots: Some(vec![]), ..base.clone() },
            SandboxPolicy { readable_roots: Some(vec!["/a".into()]), ..base.clone() },
            SandboxPolicy { read_only_paths: vec!["/a/x".into()], ..base.clone() },
            SandboxPolicy { denied_paths: vec!["/a/x".into()], ..base.clone() },
            SandboxPolicy { network: NetworkPolicy::Allowed, ..base.clone() },
            SandboxPolicy { network: NetworkPolicy::AllowHosts(vec![]), ..base.clone() },
            SandboxPolicy { network: NetworkPolicy::AllowHosts(vec!["a".into()]), ..base.clone() },
            SandboxPolicy { allow_git_dir_write: true, ..base.clone() },
            SandboxPolicy { tmp: TmpDirPolicy::Shared, ..base.clone() },
            SandboxPolicy { tmp: TmpDirPolicy::None, ..base.clone() },
            SandboxPolicy { env: EnvPolicy::inherit_all(), ..base.clone() },
            SandboxPolicy { env: EnvPolicy::empty(), ..base.clone() },
        ];
        for edit in [
            |env: &mut EnvPolicy| env.include.push("A".into()),
            |env: &mut EnvPolicy| env.exclude.push("A".into()),
            |env: &mut EnvPolicy| env.scrub_secrets = false,
            |env: &mut EnvPolicy| drop(env.set.insert("A".into(), "1".into())),
            |env: &mut EnvPolicy| drop(env.set.insert("A".into(), "2".into())),
            |env: &mut EnvPolicy| drop(env.set.insert("A1".into(), String::new())),
        ] {
            let mut policy = base.clone();
            edit(&mut policy.env);
            variants.push(policy);
        }
        let mut seen = std::collections::BTreeSet::from([base.fingerprint()]);
        for variant in &variants {
            assert!(seen.insert(variant.fingerprint()), "collision for {variant:?}");
        }
    }

    #[test]
    fn fingerprint_encoding_is_not_ambiguous_across_fields() {
        // The same path moved between lists, or split differently, must not collide.
        let a = SandboxPolicy { read_only_paths: vec!["/x".into()], ..SandboxPolicy::read_only() };
        let b = SandboxPolicy { denied_paths: vec!["/x".into()], ..SandboxPolicy::read_only() };
        assert_ne!(a.fingerprint(), b.fingerprint());
        let c = SandboxPolicy {
            read_only_paths: vec!["/x".into(), "/y".into()],
            ..SandboxPolicy::read_only()
        };
        let d = SandboxPolicy {
            read_only_paths: vec!["/x".into()],
            denied_paths: vec!["/y".into()],
            ..SandboxPolicy::read_only()
        };
        assert_ne!(c.fingerprint(), d.fingerprint());
    }

    #[cfg(unix)]
    mod canonicalization {
        use std::os::unix::fs::symlink;

        use super::*;

        fn real(dir: &tempfile::TempDir) -> PathBuf {
            dunce::canonicalize(dir.path()).unwrap()
        }

        #[test]
        fn resolves_symlinked_roots_and_deduplicates() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(&dir).join("root");
            std::fs::create_dir(&root).unwrap();
            let link = real(&dir).join("link");
            symlink(&root, &link).unwrap();
            let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
                .writable_roots([link.clone(), root.clone()])
                .readable_root(link)
                .build_unchecked()
                .canonicalize()
                .unwrap();
            assert_eq!(policy.writable_roots, std::slice::from_ref(&root));
            assert_eq!(policy.readable_roots, Some(vec![root.clone()]));
            assert_eq!(policy.read_only_paths, [root.join(".git")]);
        }

        #[test]
        fn missing_roots_are_rejected() {
            let dir = tempfile::tempdir().unwrap();
            let missing = real(&dir).join("missing");
            let error = SandboxPolicy::workspace_write(&missing).canonicalize().unwrap_err();
            assert!(matches!(
                error,
                PolicyError::Unresolvable { field: "writable_roots", ref path, .. } if *path == missing
            ));
            let readable = SandboxPolicy::builder(SandboxMode::ReadOnly)
                .readable_root(&missing)
                .build_unchecked();
            assert!(matches!(
                readable.canonicalize(),
                Err(PolicyError::Unresolvable { field: "readable_roots", .. })
            ));
        }

        #[test]
        fn a_symlink_to_the_filesystem_root_is_not_writable() {
            let dir = tempfile::tempdir().unwrap();
            let link = real(&dir).join("slash");
            symlink("/", &link).unwrap();
            assert_eq!(
                SandboxPolicy::workspace_write(link).canonicalize(),
                Err(PolicyError::RootWritable)
            );
        }

        #[test]
        fn missing_protected_paths_keep_their_tail() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(&dir);
            let link = root.join("link");
            symlink(&root, &link).unwrap();
            let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
                .writable_root(&root)
                .read_only_path(link.join("a/b"))
                .deny_path(link.join("secret"))
                .build_unchecked()
                .canonicalize()
                .unwrap();
            assert_eq!(policy.read_only_paths, [root.join(".git"), root.join("a/b")]);
            assert_eq!(policy.denied_paths, [root.join("secret")]);
        }

        #[test]
        fn a_symlinked_git_directory_protects_its_target() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(&dir);
            std::fs::create_dir(root.join("gitdir")).unwrap();
            symlink(root.join("gitdir"), root.join(".git")).unwrap();
            let policy = SandboxPolicy::workspace_write(&root).canonicalize().unwrap();
            assert_eq!(policy.read_only_paths, [root.join("gitdir")]);
            assert_eq!(policy.protected_paths(), [root.join(".git"), root.join("gitdir")]);
            let open = SandboxPolicy {
                allow_git_dir_write: true,
                ..SandboxPolicy::workspace_write(&root)
            };
            assert!(open.canonicalize().unwrap().protected_paths().is_empty());
        }

        #[test]
        fn canonicalization_is_idempotent_and_validates_first() {
            let dir = tempfile::tempdir().unwrap();
            let once = SandboxPolicy::workspace_write(real(&dir)).canonicalize().unwrap();
            assert_eq!(once.canonicalize().unwrap(), once);
            assert!(matches!(
                SandboxPolicy::workspace_write("relative").canonicalize(),
                Err(PolicyError::NotAbsolute { .. })
            ));
            let full = SandboxPolicy::danger_full_access();
            assert_eq!(full.canonicalize().unwrap(), full);
        }
    }
}
