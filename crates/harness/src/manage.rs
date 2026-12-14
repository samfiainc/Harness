//! Commands that inspect saved state without running the agent.

use std::{path::Path, process::ExitCode};

use anyhow::{Context, Result, anyhow};
use harness_core::{RunId, SessionId};
use harness_provider::ProviderRegistry;
use harness_runtime::{
    ExportOptions, FileSessionStore, SessionStore, export_json, export_markdown, fork_session,
    verify_session,
};
use harness_tools::{Checkpoint, SecretRedactor, Workspace};
use serde_json::json;

use crate::{
    cli::{ExportFormat, McpCommand, SessionRef},
    integrations,
};

/// Find the session a command-line reference names.
pub async fn resolve(data_dir: &Path, reference: &SessionRef) -> Result<SessionId> {
    let known = open_store(data_dir).await?.list().await?;
    reference
        .resolve(known.into_iter().map(|summary| summary.id))
        .map_err(|message| anyhow!(message))
}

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
    let now = chrono::Utc::now();
    println!("{:<10} {:<8} {:>5}  {:<9} TITLE", "ID", "STATUS", "MSGS", "UPDATED");
    for session in sessions {
        println!(
            "{:<10} {:<8} {:>5}  {:<9} {}",
            session.id.short(),
            status_label(session.status),
            session.message_count,
            relative_age(now.signed_duration_since(session.updated_at).num_seconds()),
            session.title,
        );
    }
    Ok(())
}

fn status_label(status: harness_core::SessionStatus) -> &'static str {
    match status {
        harness_core::SessionStatus::Idle => "idle",
        harness_core::SessionStatus::Running => "running",
        harness_core::SessionStatus::WaitingForApproval => "waiting",
        harness_core::SessionStatus::Failed => "failed",
    }
}

/// How long ago something happened, in the largest sensible unit.
fn relative_age(seconds: i64) -> String {
    match seconds {
        i64::MIN..=59 => "just now".to_owned(),
        60..=3_599 => format!("{}m ago", seconds / 60),
        3_600..=86_399 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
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

/// Environment variables whose values are scrubbed from exported transcripts,
/// in addition to the redactor's built-in credential patterns.
fn secret_values() -> Vec<String> {
    std::env::vars()
        .filter(|(name, value)| {
            let name = name.to_ascii_uppercase();
            value.len() >= 8
                && ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"]
                    .iter()
                    .any(|marker| name.contains(marker))
        })
        .map(|(_, value)| value)
        .collect()
}

pub async fn export(
    data_dir: &Path,
    id: SessionId,
    format: ExportFormat,
    include_events: bool,
    output: Option<&Path>,
) -> Result<()> {
    let store = open_store(data_dir).await?;
    let session = store.load(id).await?;
    let events = store.events(id).await?;
    let options = ExportOptions { include_events, ..ExportOptions::default() };
    let redactor = SecretRedactor::new(secret_values());
    let redact = |text: &str| redactor.redact(text);
    let transcript = match format {
        ExportFormat::Markdown => export_markdown(&session, &events, options, &redact),
        ExportFormat::Json => export_json(&session, &events, options, &redact),
    }
    .map_err(|error| anyhow!(error))?;
    match output {
        Some(path) => {
            tokio::fs::write(path, &transcript.content)
                .await
                .with_context(|| format!("write {}", path.display()))?;
            eprintln!("wrote {} ({} bytes)", path.display(), transcript.content.len());
        }
        None => print!("{}", transcript.content),
    }
    Ok(())
}

pub async fn delete(data_dir: &Path, id: SessionId) -> Result<()> {
    let store = open_store(data_dir).await?;
    let session = store.load(id).await?;
    store.delete(id).await?;
    println!("deleted {} ({})", id.short(), session.title);
    Ok(())
}

pub async fn fork(data_dir: &Path, id: SessionId, as_json: bool) -> Result<()> {
    let store = open_store(data_dir).await?;
    let forked = fork_session(&store, id).await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session_id": forked.session.id,
                "source_session_id": forked.source_session_id,
            }))?
        );
    } else {
        println!("forked {} into {}", id.short(), forked.session.id);
        println!("continue it with: harness chat --resume {}", forked.session.id);
    }
    Ok(())
}

/// Returns a failing exit status when the session does not verify.
pub async fn verify(data_dir: &Path, id: SessionId, as_json: bool) -> Result<ExitCode> {
    let store = open_store(data_dir).await?;
    let session = store.load(id).await?;
    let events = store.events(id).await?;
    let report = verify_session(&session, &events).map_err(|error| anyhow!(error))?;
    if as_json {
        let issues: Vec<_> = report
            .issues
            .iter()
            .map(|issue| {
                json!({
                    "code": format!("{:?}", issue.code),
                    "sequence": issue.sequence,
                    "message": issue.message,
                })
            })
            .collect();
        let divergences: Vec<_> = report
            .snapshot_divergences
            .iter()
            .map(|divergence| {
                json!({
                    "field": format!("{:?}", divergence.field),
                    "replayed": divergence.replayed,
                    "snapshot": divergence.snapshot,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session_id": id,
                "valid": report.is_valid(),
                "events": events.len(),
                "transcript_hash": report.transcript_hash,
                "issues": issues,
                "snapshot_divergences": divergences,
            }))?
        );
    } else {
        println!("session   {id}");
        println!("events    {}", events.len());
        println!("hash      {}", report.transcript_hash);
        for issue in &report.issues {
            match issue.sequence {
                Some(sequence) => {
                    println!("issue     #{sequence} {:?}: {}", issue.code, issue.message)
                }
                None => println!("issue     {:?}: {}", issue.code, issue.message),
            }
        }
        for divergence in &report.snapshot_divergences {
            println!(
                "snapshot  {:?}: log says {}, snapshot says {}",
                divergence.field, divergence.replayed, divergence.snapshot
            );
        }
        println!("result    {}", if report.is_valid() { "valid" } else { "INVALID" });
    }
    Ok(if report.is_valid() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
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
    let workspace = dunce::canonicalize(workspace)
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

pub async fn mcp(
    workspace: &Path,
    data_dir: &Path,
    command: McpCommand,
    as_json: bool,
) -> Result<()> {
    let workspace = Workspace::new(workspace).map_err(|error| anyhow!(error))?;
    let workspace = workspace.root();
    match command {
        McpCommand::Trust { name } => {
            println!("{}", integrations::set_mcp_trust(workspace, data_dir, &name, true)?);
        }
        McpCommand::Untrust { name } => {
            println!("{}", integrations::set_mcp_trust(workspace, data_dir, &name, false)?);
        }
        McpCommand::List => {
            // Honour whole-project trust the same way a run does.
            let trusted = crate::config::apply(Default::default(), workspace, data_dir)
                .is_ok_and(|resolved| resolved.project_trusted);
            let setup = integrations::load_mcp(workspace, data_dir, trusted);
            let issues: Vec<String> =
                setup.servers.issues.iter().map(ToString::to_string).collect();
            let Some(manager) = integrations::start_mcp(setup).await else {
                if as_json {
                    println!("{}", json!({ "servers": [], "issues": issues }));
                } else {
                    for issue in &issues {
                        println!("issue: {issue}");
                    }
                    println!(
                        "No MCP servers are configured. Add them to {} or to .mcp.json in the \
                         workspace.",
                        data_dir.join("mcp.json").display()
                    );
                }
                return Ok(());
            };
            let statuses = manager.statuses();
            let tools: Vec<String> = manager.tools().iter().map(|tool| tool.spec().name).collect();
            manager.shutdown().await;
            if as_json {
                let servers: Vec<_> = statuses
                    .iter()
                    .map(|status| {
                        json!({
                            "name": status.name,
                            "transport": status.transport,
                            "state": integrations::describe_status(status),
                            "tool_count": status.tool_count,
                            "summary": status.summary,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "servers": servers, "tools": tools, "issues": issues })
                    )?
                );
            } else {
                for issue in &issues {
                    println!("issue: {issue}");
                }
                for status in &statuses {
                    println!("{}", integrations::describe_status(status));
                }
                for tool in &tools {
                    println!("  {tool}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_use_the_largest_sensible_unit() {
        let cases = [
            (-5, "just now"),
            (0, "just now"),
            (59, "just now"),
            (60, "1m ago"),
            (3_599, "59m ago"),
            (3_600, "1h ago"),
            (86_399, "23h ago"),
            (86_400, "1d ago"),
            (86_400 * 400, "400d ago"),
        ];
        for (seconds, expected) in cases {
            assert_eq!(relative_age(seconds), expected, "{seconds}");
        }
    }
}
