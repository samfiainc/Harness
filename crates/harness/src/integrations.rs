//! External integrations: MCP servers and language servers.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use harness_core::{SessionId, ToolCall, ToolResult};
use harness_lsp::{LspManager, ManagerOptions, ServerRegistry};
use harness_mcp::{
    ConfigScope, McpConfigLocations, McpManager, McpManagerOptions, McpServerState,
    McpServerStatus, McpServers, ProcessEnv, TrustStore, load_mcp_config,
};
use harness_runtime::RunHooks;
use harness_tools::EDIT_TOOLS;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// How long startup waits for MCP servers before carrying on without the
/// slow ones.
const MCP_STARTUP_BUDGET: Duration = Duration::from_secs(15);
/// How long an edit waits for the language server's verdict.
const DIAGNOSTICS_BUDGET: Duration = Duration::from_secs(3);
/// Most files checked after one multi-file patch.
const MAX_DIAGNOSED_FILES: usize = 8;

/// Where MCP configuration lives for this workspace and data directory.
#[must_use]
pub fn mcp_locations(workspace: &Path, data_dir: &Path) -> McpConfigLocations {
    McpConfigLocations::in_user_dir(data_dir, Some(workspace.to_path_buf()))
}

/// The configured servers plus the fingerprints the user has approved.
pub struct McpSetup {
    pub servers: McpServers,
    pub trusted: BTreeSet<String>,
}

/// Read MCP configuration. A project the user trusts as a whole has all of
/// its servers approved; otherwise only individually trusted ones are.
#[must_use]
pub fn load_mcp(workspace: &Path, data_dir: &Path, project_trusted: bool) -> McpSetup {
    let locations = mcp_locations(workspace, data_dir);
    let servers = load_mcp_config(&locations, &ProcessEnv);
    let mut trusted = locations
        .trust_store_path()
        .and_then(|path| TrustStore::load(path).ok())
        .map(|store| store.trusted_fingerprints(workspace))
        .unwrap_or_default();
    if project_trusted {
        trusted.extend(
            servers
                .servers
                .iter()
                .filter(|server| server.scope == ConfigScope::Project)
                .map(|server| server.fingerprint().to_owned()),
        );
    }
    McpSetup { servers, trusted }
}

/// Start every configured server and wait, within a budget, for them to
/// settle. Returns `None` when nothing is configured.
pub async fn start_mcp(setup: McpSetup) -> Option<McpManager> {
    if setup.servers.servers.is_empty() {
        return None;
    }
    let options =
        McpManagerOptions { trusted_fingerprints: setup.trusted, ..McpManagerOptions::default() };
    let manager = McpManager::start(setup.servers, options);
    let _ = tokio::time::timeout(MCP_STARTUP_BUDGET, manager.wait_until_settled()).await;
    Some(manager)
}

/// One line describing a server's state, for startup notes and `mcp list`.
#[must_use]
pub fn describe_status(status: &McpServerStatus) -> String {
    let state = match &status.state {
        McpServerState::Ready => format!("ready, {} tool(s)", status.tool_count),
        McpServerState::Starting => "still starting".to_owned(),
        McpServerState::Failed { error } => format!("failed: {error}"),
        McpServerState::Disabled => "disabled".to_owned(),
        McpServerState::NeedsTrust => {
            format!("needs trust (run `harness mcp trust {}`)", status.name)
        }
    };
    format!("{} [{}] {state}", status.name, status.transport)
}

/// Guidance servers supplied at initialization, as one prompt section.
#[must_use]
pub fn mcp_instructions(statuses: &[McpServerStatus]) -> String {
    statuses
        .iter()
        .filter(|status| status.state == McpServerState::Ready)
        .filter_map(|status| {
            let instructions = status.instructions.as_deref()?.trim();
            (!instructions.is_empty()).then(|| format!("## {}\n{instructions}", status.name))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Approve or revoke a project server by name in the trust store.
pub fn set_mcp_trust(
    workspace: &Path,
    data_dir: &Path,
    name: &str,
    trusted: bool,
) -> Result<String> {
    let locations = mcp_locations(workspace, data_dir);
    let servers = load_mcp_config(&locations, &ProcessEnv);
    let path = locations
        .trust_store_path()
        .ok_or_else(|| anyhow!("no location for the MCP trust store is known"))?;
    let mut store = TrustStore::load(path).map_err(|error| anyhow!(error))?;
    if trusted {
        let server = servers.get(name).ok_or_else(|| {
            let known: Vec<&str> =
                servers.servers.iter().map(|server| server.name.as_str()).collect();
            anyhow!("no MCP server named `{name}` is configured (known: {})", known.join(", "))
        })?;
        if !server.requires_trust() {
            return Ok(format!("`{name}` comes from your own configuration and needs no trust"));
        }
        store.trust(workspace, server);
        store.save().map_err(|error| anyhow!(error))?;
        Ok(format!("trusted `{name}`: {}", server.summary()))
    } else if store.revoke(workspace, name) {
        store.save().map_err(|error| anyhow!(error))?;
        Ok(format!("`{name}` is no longer trusted for this workspace"))
    } else {
        Ok(format!("`{name}` was not trusted for this workspace"))
    }
}

/// A language-server manager for `workspace`. Project-defined servers
/// (`.harness/lsp.json`) name commands to run, so they are honoured only for
/// trusted projects.
pub fn start_lsp(workspace: &Path, project_trusted: bool) -> Result<Arc<LspManager>> {
    let registry = if project_trusted {
        ServerRegistry::for_workspace(workspace).map_err(|error| anyhow!(error))?
    } else {
        ServerRegistry::builtin()
    };
    let manager = LspManager::new(workspace, registry, ManagerOptions::default())
        .map_err(|error| anyhow!(error))?;
    Ok(Arc::new(manager))
}

/// Appends new compiler errors to the result of every successful file edit.
pub struct LspDiagnostics {
    manager: Arc<LspManager>,
    workspace: PathBuf,
}

impl LspDiagnostics {
    #[must_use]
    pub fn new(manager: Arc<LspManager>, workspace: &Path) -> Arc<Self> {
        Arc::new(Self { manager, workspace: workspace.to_path_buf() })
    }
}

/// The workspace-relative paths an edit call writes to.
#[must_use]
pub fn edited_paths(call: &ToolCall) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(arguments) = call.arguments.as_object() else { return paths };
    for key in ["path", "file_path", "destination", "to"] {
        if let Some(Value::String(path)) = arguments.get(key) {
            paths.push(path.clone());
        }
    }
    // Patches name their files in `*** Add/Update File:` and `*** Move to:` headers.
    for key in ["patch", "input"] {
        let Some(Value::String(patch)) = arguments.get(key) else { continue };
        for line in patch.lines() {
            let target = ["*** Add File: ", "*** Update File: ", "*** Move to: "]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix));
            if let Some(path) = target {
                paths.push(path.trim().to_owned());
            }
        }
    }
    let mut seen = BTreeSet::new();
    paths.retain(|path| !path.is_empty() && seen.insert(path.clone()));
    paths.truncate(MAX_DIAGNOSED_FILES);
    paths
}

#[async_trait]
impl RunHooks for LspDiagnostics {
    fn observes_tool(&self, tool: &str) -> bool {
        EDIT_TOOLS.contains(&tool) && tool != "delete_file"
    }

    async fn after_tool(
        &self,
        _: SessionId,
        call: &ToolCall,
        result: &ToolResult,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        if result.is_error {
            return None;
        }
        let mut reports = Vec::new();
        for path in edited_paths(call) {
            let absolute = self.workspace.join(&path);
            let report = tokio::select! {
                biased;
                () = cancellation.cancelled() => return None,
                report = self.manager.diagnostics_after_edit(&absolute, DIAGNOSTICS_BUDGET) => report,
            };
            reports.extend(report);
        }
        (!reports.is_empty()).then(|| reports.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn edited_paths_cover_single_file_tools_and_patches() {
        let edit = ToolCall::new("edit_file", json!({"path": "src/a.rs", "old_string": "x"}));
        assert_eq!(edited_paths(&edit), ["src/a.rs"]);

        let moved = ToolCall::new("move_file", json!({"path": "a.rs", "destination": "b.rs"}));
        assert_eq!(edited_paths(&moved), ["a.rs", "b.rs"]);

        let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** Add File: src/new.rs\n+x\n*** Update File: src/lib.rs\n*** Move to: src/moved.rs\n*** End Patch";
        let call = ToolCall::new("apply_patch", json!({ "patch": patch }));
        assert_eq!(edited_paths(&call), ["src/lib.rs", "src/new.rs", "src/moved.rs"]);

        assert!(edited_paths(&ToolCall::new("edit_file", json!("nonsense"))).is_empty());
        let many: String = (0..50).map(|index| format!("*** Add File: f{index}.rs\n")).collect();
        let call = ToolCall::new("apply_patch", json!({ "patch": many }));
        assert_eq!(edited_paths(&call).len(), MAX_DIAGNOSED_FILES);
    }

    #[test]
    fn only_content_edits_are_diagnosed() {
        let workspace = tempfile::tempdir().unwrap();
        let hook =
            LspDiagnostics::new(start_lsp(workspace.path(), false).unwrap(), workspace.path());
        assert!(hook.observes_tool("edit_file"));
        assert!(hook.observes_tool("apply_patch"));
        assert!(!hook.observes_tool("delete_file"));
        assert!(!hook.observes_tool("read_file"));
        assert!(!hook.observes_tool("bash"));
    }

    #[tokio::test]
    async fn no_configuration_means_no_mcp_manager() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let setup = load_mcp(workspace.path(), data.path(), false);
        assert!(setup.servers.servers.is_empty());
        assert!(start_mcp(setup).await.is_none());
    }

    #[test]
    fn whole_project_trust_approves_project_servers_and_explicit_trust_persists() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(
            workspace.path().join(".mcp.json"),
            json!({"mcpServers": {"docs": {"command": "docs-server", "args": ["--stdio"]}}})
                .to_string(),
        )
        .unwrap();

        let untrusted = load_mcp(workspace.path(), data.path(), false);
        assert_eq!(untrusted.servers.servers.len(), 1);
        assert!(untrusted.trusted.is_empty());
        assert_eq!(load_mcp(workspace.path(), data.path(), true).trusted.len(), 1);

        let message = set_mcp_trust(workspace.path(), data.path(), "docs", true).unwrap();
        assert!(message.starts_with("trusted `docs`"), "{message}");
        assert_eq!(load_mcp(workspace.path(), data.path(), false).trusted.len(), 1);
        assert!(set_mcp_trust(workspace.path(), data.path(), "missing", true).is_err());

        set_mcp_trust(workspace.path(), data.path(), "docs", false).unwrap();
        assert!(load_mcp(workspace.path(), data.path(), false).trusted.is_empty());
        let again = set_mcp_trust(workspace.path(), data.path(), "docs", false).unwrap();
        assert!(again.contains("was not trusted"), "{again}");
    }
}
