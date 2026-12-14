//! Commands that inspect saved state without running the agent.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use harness_core::{RunId, SessionId};
use harness_provider::ProviderRegistry;
use harness_runtime::{FileSessionStore, SessionStore};
use harness_tools::{Checkpoint, Workspace};
use serde_json::json;

async fn open_store(data_dir: &Path) -> Result<FileSessionStore> {
    FileSessionStore::new(data_dir.join("sessions"))
        .await
        .with_context(|| format!("open session store at {}", data_dir.display()))
}

pub async fn sessions(data_dir: &Path, all: bool, as_json: bool) -> Result<()> {
    let mut sessions = open_store(data_dir).await?.list().await?;
    if !all {
        sessions.retain(|session| session.parent_id.is_none());
    }
    if as_json {
        let sessions = sessions
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "title": session.title,
                    "status": session.status,
                    "updated_at": session.updated_at,
                    "message_count": session.message_count,
                    "parent_id": session.parent_id,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No sessions yet. Start one with `harness` or `harness run \"your task\"`.");
        return Ok(());
    }
    for session in sessions {
        println!(
            "{}\t{:?}\t{} messages\t{}\t{}",
            session.id.short(),
            session.status,
            session.message_count,
            session.updated_at.format("%Y-%m-%d %H:%M:%S"),
            session.title,
        );
    }
    Ok(())
}

pub async fn show(data_dir: &Path, id: SessionId, as_json: bool) -> Result<()> {
    let session = open_store(data_dir).await?.load(id).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&session)?);
        return Ok(());
    }
    println!("{}\t{}\t{}", session.id, session.title, session.workspace.display());
    for message in session.messages {
        println!("\n[{:?}] {}", message.role, message.text());
        for call in message.tool_calls {
            println!("  tool {} {}", call.name, call.arguments);
        }
    }
    Ok(())
}

pub async fn checkpoints(workspace: &Path, data_dir: &Path, as_json: bool) -> Result<()> {
    let workspace = Workspace::new(workspace).map_err(|error| anyhow!(error))?;
    let checkpoints = Checkpoint::list(data_dir.join("checkpoints"), &workspace)
        .await
        .map_err(|error| anyhow!(error))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&checkpoints)?);
        return Ok(());
    }
    if checkpoints.is_empty() {
        println!("No checkpoints for {}.", workspace.root().display());
        return Ok(());
    }
    for checkpoint in checkpoints {
        println!(
            "{}\t{} files\t{}",
            checkpoint.id,
            checkpoint.file_count,
            checkpoint.updated_at.format("%Y-%m-%d %H:%M:%S"),
        );
    }
    Ok(())
}

pub async fn rollback(
    workspace: &Path,
    data_dir: &Path,
    id: RunId,
    force: bool,
    as_json: bool,
) -> Result<()> {
    let workspace = Workspace::new(workspace).map_err(|error| anyhow!(error))?;
    let report = Checkpoint::restore(data_dir.join("checkpoints"), &workspace, id, force)
        .await
        .map_err(|error| anyhow!(error))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.restored.is_empty() {
        println!("Checkpoint {id} contains no file changes.");
    } else {
        println!("Restored {} file(s) from {id}:", report.restored.len());
        for path in report.restored {
            println!("  {path}");
        }
    }
    Ok(())
}

pub async fn doctor(workspace: &Path, data_dir: &Path, as_json: bool) -> Result<()> {
    let workspace = std::fs::canonicalize(workspace)
        .with_context(|| format!("canonicalize workspace {}", workspace.display()))?;
    let data_dir_ready =
        tokio::fs::metadata(data_dir).await.is_ok_and(|metadata| metadata.is_dir());
    let registry = ProviderRegistry::from_process_env();
    let descriptions = registry.describe();
    if as_json {
        let providers: Vec<_> = descriptions
            .iter()
            .map(|provider| {
                json!({
                    "name": provider.name,
                    "aliases": provider.aliases,
                    "configured": provider.configured,
                    "key_required": provider.key_required,
                    "api_key_vars": provider.api_key_vars,
                    "api_key_source": provider.api_key_source,
                    "base_url": provider.base_url,
                    "problem": provider.problem,
                })
            })
            .collect();
        let report = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": workspace,
            "workspace_is_directory": workspace.is_dir(),
            "data_dir": data_dir,
            "data_dir_is_directory": data_dir_ready,
            "providers": providers,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("harness {}", env!("CARGO_PKG_VERSION"));
    println!("workspace       {}", workspace.display());
    println!(
        "data directory  {}{}",
        data_dir.display(),
        if data_dir_ready { "" } else { " (will be created)" }
    );
    println!("providers");
    for provider in &descriptions {
        let status = match (&provider.api_key_source, provider.configured, &provider.problem) {
            (Some(variable), true, _) => format!("ready ({variable} is set)"),
            (None, true, _) => "ready (no key needed)".to_owned(),
            (_, false, Some(problem)) => problem.clone(),
            (_, false, None) => "not configured".to_owned(),
        };
        println!("  {:<18} {status}", provider.name);
    }
    println!("  {:<18} ready (offline scripted provider)", crate::provider::MOCK);
    Ok(())
}

/// List the models the built-in catalog knows, grouped by provider.
pub fn models(as_json: bool) -> Result<()> {
    let registry = ProviderRegistry::from_process_env();
    let mut rows = Vec::new();
    for provider in registry.describe() {
        let Some(catalog_provider) = provider.catalog_provider else { continue };
        for model in registry.catalog().for_provider(catalog_provider) {
            rows.push(json!({
                "spec": format!("{}/{}", provider.name, model.id.as_str()),
                "provider": provider.name,
                "configured": provider.configured,
                "context_tokens": model.limits.context_tokens,
                "max_output_tokens": model.limits.max_output_tokens,
            }));
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for row in &rows {
        println!(
            "{:<44} {:>9} ctx {:>8} out{}",
            row["spec"].as_str().unwrap_or_default(),
            row["context_tokens"],
            row["max_output_tokens"],
            if row["configured"] == true { "" } else { "  (provider not configured)" },
        );
    }
    println!("\nAny other model works as `<provider>/<model-id>`; see `harness doctor`.");
    Ok(())
}
