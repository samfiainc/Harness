//! `harness config` and `harness init`.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use harness_provider::ProviderRegistry;
use harness_tools::Workspace;
use serde_json::{Value, json};

use crate::{app, cli::AgentArgs, config, provider};

/// The effective configuration for `workspace`, as a JSON document.
///
/// Nothing is started and no provider is contacted: this reports what a run
/// *would* use and which file or flag each part came from.
pub fn effective_config(workspace: &Path, data_dir: &Path, args: &AgentArgs) -> Result<Value> {
    let workspace = Workspace::new(workspace)
        .map_err(|error| anyhow!("invalid workspace {}: {error}", workspace.display()))?
        .root()
        .to_path_buf();
    let user_file = config::user_path(data_dir);
    let project_file = config::project_path(&workspace);
    let resolved = config::apply(args.clone(), &workspace, data_dir)?;
    let effective = &resolved.args;

    let registry = ProviderRegistry::from_process_env();
    let model =
        provider::spec_for(effective.provider.as_deref(), effective.model.as_deref(), &registry);
    let permissions = app::permissions(effective)?;
    Ok(json!({
        "workspace": workspace,
        "data_dir": data_dir,
        "files": {
            "user": { "path": user_file, "exists": user_file.is_file() },
            "project": { "path": project_file, "exists": project_file.is_file() },
        },
        "project_trusted": resolved.project_trusted,
        "notes": resolved.notes,
        "model": match &model {
            Ok(spec) => json!({ "spec": spec }),
            Err(error) => json!({ "error": error.to_string() }),
        },
        "mode": permissions.mode().as_str(),
        "permissions": {
            "allow": effective.allow,
            "ask": effective.ask,
            "deny": effective.deny,
        },
        "sandbox": {
            "level": effective.sandbox.map_or("off".to_owned(), |level| {
                format!("{level:?}").to_ascii_lowercase()
            }),
            "writable": effective.sandbox_writable,
        },
        "features": {
            "subagents": !effective.no_subagents,
            "mcp": !effective.no_mcp,
            "lsp": effective.lsp,
            "checkpoints": !effective.no_checkpoint,
            "compaction": !effective.no_compaction,
        },
        "limits": {
            "max_steps": effective.max_steps,
            "max_output_tokens": effective.max_output_tokens,
            "context_window": effective.context_window,
        },
    }))
}

pub fn show_config(
    workspace: &Path,
    data_dir: &Path,
    args: &AgentArgs,
    as_json: bool,
) -> Result<()> {
    let report = effective_config(workspace, data_dir, args)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let list = |value: &Value| {
        let items: Vec<String> = value.as_array().into_iter().flatten().map(&text).collect();
        if items.is_empty() { "(none)".to_owned() } else { items.join(", ") }
    };
    println!("workspace     {}", text(&report["workspace"]));
    for scope in ["user", "project"] {
        let file = &report["files"][scope];
        println!(
            "{scope:<13} {}{}",
            text(&file["path"]),
            if file["exists"] == true { "" } else { " (not present)" }
        );
    }
    println!(
        "trust         {}",
        if report["project_trusted"] == true {
            "this project is trusted"
        } else {
            "this project is not trusted: it can restrict the agent but not widen what runs"
        }
    );
    match report["model"].get("spec") {
        Some(spec) => println!("model         {}", text(spec)),
        None => println!("model         unresolved: {}", text(&report["model"]["error"])),
    }
    println!("mode          {}", text(&report["mode"]));
    println!("allow         {}", list(&report["permissions"]["allow"]));
    println!("ask           {}", list(&report["permissions"]["ask"]));
    println!("deny          {}", list(&report["permissions"]["deny"]));
    println!("sandbox       {}", text(&report["sandbox"]["level"]));
    let enabled: Vec<&str> = report["features"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, on)| **on == true)
        .map(|(name, _)| name.as_str())
        .collect();
    println!("features      {}", enabled.join(", "));
    for note in report["notes"].as_array().into_iter().flatten() {
        println!("note          {}", text(note));
    }
    Ok(())
}

const STARTER_SETTINGS: &str = r#"{
  "mode": "ask",
  "permissions": {
    "ask": ["bash(git push*)"],
    "deny": ["write_file(*.env)", "edit_file(*.env)"]
  }
}
"#;

const STARTER_INSTRUCTIONS: &str = "\
# Project instructions

Notes for coding agents working in this repository. Keep this short and specific.

## Commands

- Build:
- Test:
- Lint / format:

## Conventions

-

## Do not

-
";

/// Write starter files. Existing files are left alone unless `force` is set.
pub fn init(workspace: &Path, force: bool) -> Result<()> {
    let workspace = Workspace::new(workspace)
        .map_err(|error| anyhow!("invalid workspace {}: {error}", workspace.display()))?
        .root()
        .to_path_buf();
    let files = [
        (config::project_path(&workspace), STARTER_SETTINGS),
        (workspace.join("AGENTS.md"), STARTER_INSTRUCTIONS),
    ];
    let mut wrote = 0;
    for (path, contents) in files {
        if path.exists() && !force {
            println!("kept     {} (already exists; use --force to overwrite)", path.display());
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        println!("created  {}", path.display());
        wrote += 1;
    }
    if wrote == 0 && !force {
        bail!("nothing to do: every starter file already exists");
    }
    println!(
        "\nProject settings can restrict the agent for everyone who uses this repository. \
         Settings that widen what runs without asking (allow rules, `mode: auto`) take effect \
         only for people who list the project under `trusted_projects` in their own settings."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_settings_are_valid_and_only_restrict() {
        let settings: config::FileSettings = serde_json::from_str(STARTER_SETTINGS).unwrap();
        assert!(settings.permissions.allow.is_empty(), "a starter file must not widen anything");
        assert!(!settings.permissions.deny.is_empty());
        let resolved =
            config::resolve(AgentArgs::default(), None, Some(settings), Path::new("/work"));
        assert!(resolved.notes.is_empty(), "nothing in it is ignored for untrusted projects");
        assert!(app::permissions(&resolved.args).is_ok());
    }

    #[test]
    fn init_creates_files_once_and_respects_existing_ones() {
        let workspace = tempfile::tempdir().unwrap();
        init(workspace.path(), false).unwrap();
        let settings = config::project_path(&workspace.path().canonicalize().unwrap());
        assert!(settings.is_file());
        assert!(workspace.path().join("AGENTS.md").is_file());

        std::fs::write(workspace.path().join("AGENTS.md"), "mine").unwrap();
        assert!(init(workspace.path(), false).is_err(), "nothing left to create");
        assert_eq!(std::fs::read_to_string(workspace.path().join("AGENTS.md")).unwrap(), "mine");
        init(workspace.path(), true).unwrap();
        assert_ne!(std::fs::read_to_string(workspace.path().join("AGENTS.md")).unwrap(), "mine");
    }

    #[test]
    fn effective_config_reports_layers_trust_and_ignored_settings() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".harness")).unwrap();
        std::fs::write(
            workspace.path().join(".harness/settings.json"),
            r#"{"mode": "auto", "permissions": {"deny": ["bash(sudo*)"]}}"#,
        )
        .unwrap();
        std::fs::write(data.path().join("settings.json"), r#"{"provider": "mock", "lsp": true}"#)
            .unwrap();
        let args = AgentArgs { allow: vec!["bash(ls*)".into()], ..AgentArgs::default() };

        let report = effective_config(workspace.path(), data.path(), &args).unwrap();
        assert_eq!(report["mode"], "ask", "an untrusted project cannot select auto mode");
        assert_eq!(report["project_trusted"], false);
        assert_eq!(report["notes"].as_array().unwrap().len(), 1);
        assert_eq!(report["model"]["spec"], "mock");
        assert_eq!(report["permissions"]["allow"], json!(["bash(ls*)"]));
        assert_eq!(report["permissions"]["deny"], json!(["bash(sudo*)"]));
        assert_eq!(report["features"]["lsp"], true);
        assert_eq!(report["files"]["project"]["exists"], true);
        assert_eq!(report["sandbox"]["level"], "off");
    }
}
