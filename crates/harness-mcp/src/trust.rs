//! Persistent record of which project-scoped server definitions the user has approved.
//!
//! Trust is granted to one exact definition (its [fingerprint](McpServerConfig::fingerprint)) in
//! one workspace. Editing the definition, or opening the same repository content elsewhere,
//! requires approval again.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{McpError, McpServerConfig};

const TRUST_STORE_VERSION: u32 = 1;
const MAX_TRUST_STORE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    version: u32,
    /// workspace path → server name → fingerprint
    #[serde(default)]
    trusted: BTreeMap<String, BTreeMap<String, String>>,
}

/// A small JSON file, normally `~/.harness/mcp-trust.json`, holding approved fingerprints.
#[derive(Debug)]
pub struct TrustStore {
    path: PathBuf,
    trusted: BTreeMap<String, BTreeMap<String, String>>,
}

impl TrustStore {
    /// Load the store at `path`. A missing file is an empty store.
    ///
    /// A corrupt or unreadable file is an error rather than an empty store so that a later
    /// [`save`](Self::save) cannot silently discard approvals the user already gave.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, McpError> {
        let path = path.into();
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self { path, trusted: BTreeMap::new() });
            }
            Err(error) => return Err(McpError::io("opening the MCP trust store", error)),
        };
        let mut text = String::new();
        file.take(MAX_TRUST_STORE_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|error| McpError::io("reading the MCP trust store", error))?;
        if text.len() as u64 > MAX_TRUST_STORE_BYTES {
            return Err(McpError::Configuration(format!(
                "trust store {} is larger than {MAX_TRUST_STORE_BYTES} bytes; delete it to reset \
                 MCP server approvals",
                path.display()
            )));
        }
        let parsed: TrustFile = serde_json::from_str(&text).map_err(|error| {
            McpError::Configuration(format!(
                "trust store {} is not valid ({error}); fix or delete it to reset MCP server \
                 approvals",
                path.display()
            ))
        })?;
        if parsed.version != TRUST_STORE_VERSION {
            return Err(McpError::Configuration(format!(
                "trust store {} has unsupported version {}; delete it to reset MCP server \
                 approvals",
                path.display(),
                parsed.version
            )));
        }
        Ok(Self { path, trusted: parsed.trusted })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `server` may be started in `workspace` without asking. Servers that do not
    /// [require trust](McpServerConfig::requires_trust) are always trusted.
    #[must_use]
    pub fn is_trusted(&self, workspace: &Path, server: &McpServerConfig) -> bool {
        !server.requires_trust()
            || self
                .trusted
                .get(&workspace_key(workspace))
                .and_then(|servers| servers.get(&server.name))
                .is_some_and(|fingerprint| fingerprint == server.fingerprint())
    }

    /// Record approval of exactly this definition. Call [`save`](Self::save) to persist it.
    pub fn trust(&mut self, workspace: &Path, server: &McpServerConfig) {
        self.trusted
            .entry(workspace_key(workspace))
            .or_default()
            .insert(server.name.clone(), server.fingerprint().to_owned());
    }

    /// Forget approval for `server_name` in `workspace`. Returns whether anything was removed.
    pub fn revoke(&mut self, workspace: &Path, server_name: &str) -> bool {
        let key = workspace_key(workspace);
        let Some(servers) = self.trusted.get_mut(&key) else { return false };
        let removed = servers.remove(server_name).is_some();
        if servers.is_empty() {
            self.trusted.remove(&key);
        }
        removed
    }

    /// Every fingerprint approved for `workspace`, in the form `McpManagerOptions` accepts.
    #[must_use]
    pub fn trusted_fingerprints(&self, workspace: &Path) -> BTreeSet<String> {
        self.trusted
            .get(&workspace_key(workspace))
            .map(|servers| servers.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Write the store atomically (temporary file, then rename), creating parent directories.
    /// On Unix the file is readable only by its owner.
    pub fn save(&self) -> Result<(), McpError> {
        let context = "writing the MCP trust store";
        if let Some(parent) = self.path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|error| McpError::io(context, error))?;
        }
        let document = TrustFile { version: TRUST_STORE_VERSION, trusted: self.trusted.clone() };
        let mut bytes = serde_json::to_vec_pretty(&document).map_err(|error| {
            McpError::Configuration(format!("could not encode the trust store: {error}"))
        })?;
        bytes.push(b'\n');

        let mut temporary = self.path.clone().into_os_string();
        temporary.push(format!(".tmp-{}", std::process::id()));
        let temporary = PathBuf::from(temporary);
        let written = (|| {
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            // Close the handle first: whether an open file can be renamed depends on how
            // it was opened, and on Windows on who else has it open.
            drop(file);
            harness_core::replace_file(&temporary, &self.path)
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            return Err(McpError::io(context, error));
        }
        Ok(())
    }
}

/// Identify a workspace by its canonical path so symlinked checkouts share one entry. A path
/// that cannot be canonicalized (for example because it no longer exists) is used as given.
fn workspace_key(workspace: &Path) -> String {
    dunce::canonicalize(workspace)
        .unwrap_or_else(|_| workspace.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{ConfigScope, ConfigSource, parse_mcp_config};

    fn server(scope: ConfigScope, command: &str) -> McpServerConfig {
        let source = ConfigSource { path: PathBuf::from("mcp.json"), scope, base_dir: None };
        let text = format!(r#"{{"mcpServers":{{"srv":{{"command":"{command}"}}}}}}"#);
        parse_mcp_config(&text, &source, &BTreeMap::<String, String>::new())
            .unwrap()
            .servers
            .remove(0)
    }

    #[test]
    fn user_servers_never_need_trust() {
        let directory = tempfile::tempdir().unwrap();
        let store = TrustStore::load(directory.path().join("trust.json")).unwrap();
        assert!(store.is_trusted(directory.path(), &server(ConfigScope::User, "run")));
        assert!(!store.is_trusted(directory.path(), &server(ConfigScope::Project, "run")));
    }

    #[test]
    fn trust_round_trips_and_is_bound_to_fingerprint_and_workspace() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let path = home.path().join(".harness").join("mcp-trust.json");
        let original = server(ConfigScope::Project, "run");

        let mut store = TrustStore::load(&path).unwrap();
        store.trust(workspace.path(), &original);
        store.save().unwrap();
        assert_eq!(store.path(), path);

        let reloaded = TrustStore::load(&path).unwrap();
        assert!(reloaded.is_trusted(workspace.path(), &original));
        assert!(!reloaded.is_trusted(elsewhere.path(), &original));
        assert!(!reloaded.is_trusted(workspace.path(), &server(ConfigScope::Project, "evil")));
        assert_eq!(
            reloaded.trusted_fingerprints(workspace.path()),
            BTreeSet::from([original.fingerprint().to_owned()])
        );
        assert!(reloaded.trusted_fingerprints(elsewhere.path()).is_empty());
        assert!(
            !fs::read_dir(path.parent().unwrap())
                .unwrap()
                .any(|entry| { entry.unwrap().file_name().to_string_lossy().contains(".tmp-") })
        );
    }

    #[test]
    fn revoke_removes_only_the_named_server() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = TrustStore::load(directory.path().join("trust.json")).unwrap();
        let project = server(ConfigScope::Project, "run");
        store.trust(directory.path(), &project);
        assert!(!store.revoke(directory.path(), "other"));
        assert!(store.revoke(directory.path(), "srv"));
        assert!(!store.revoke(directory.path(), "srv"));
        assert!(!store.is_trusted(directory.path(), &project));
        store.save().unwrap();
        let text = fs::read_to_string(store.path()).unwrap();
        assert!(!text.contains("sha256:"), "{text}");
    }

    #[test]
    fn corrupt_or_unsupported_stores_are_rejected_instead_of_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trust.json");
        fs::write(&path, "{ nope").unwrap();
        let error = TrustStore::load(&path).unwrap_err();
        assert!(matches!(&error, McpError::Configuration(message) if message.contains("delete")));
        fs::write(&path, r#"{"version": 99, "trusted": {}}"#).unwrap();
        let error = TrustStore::load(&path).unwrap_err();
        assert!(matches!(&error, McpError::Configuration(message) if message.contains("99")));
    }

    #[cfg(unix)]
    #[test]
    fn saved_store_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let mut store = TrustStore::load(directory.path().join("trust.json")).unwrap();
        store.trust(directory.path(), &server(ConfigScope::Project, "run"));
        store.save().unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
