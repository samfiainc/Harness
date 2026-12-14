//! Layered settings files.
//!
//! Settings are read from `<data dir>/settings.json` (the user's) and
//! `<workspace>/.harness/settings.json` (the project's), then overridden by
//! command-line flags and environment variables:
//!
//! ```json
//! {
//!   "model": "anthropic/claude-fable-5-2",
//!   "mode": "accept-edits",
//!   "permissions": {
//!     "allow": ["bash(cargo test*)"],
//!     "ask": ["bash(git push*)"],
//!     "deny": ["write_file(*.env)"]
//!   },
//!   "max_steps": 200,
//!   "subagents": true,
//!   "checkpoints": true,
//!   "append_system_prompt": "Prefer small commits.",
//!   "trusted_projects": ["/home/me/work/my-repo"]
//! }
//! ```
//!
//! A project file is part of the repository, so it is written by whoever wrote
//! the code: it may always *restrict* the agent (`deny`, `ask`), but it can
//! only *widen* what runs without asking (`allow`, `mode`) once the user has
//! listed the project under `trusted_projects` in their own settings.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use harness_runtime::PermissionMode;
use serde::Deserialize;

use crate::cli::{AgentArgs, Reasoning, SandboxLevel};

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// One settings file. Every field is optional; unknown fields are errors so a
/// misspelled key is never silently ignored.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileSettings {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub mode: Option<PermissionMode>,
    #[serde(default)]
    pub permissions: RuleSettings,
    pub max_steps: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub subagents: Option<bool>,
    pub mcp: Option<bool>,
    pub reasoning: Option<Reasoning>,
    pub sandbox: Option<SandboxLevel>,
    #[serde(default)]
    pub sandbox_writable: Vec<PathBuf>,
    pub lsp: Option<bool>,
    pub checkpoints: Option<bool>,
    pub append_system_prompt: Option<String>,
    /// Only honoured in the user's file.
    #[serde(default)]
    pub trusted_projects: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RuleSettings {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Read one settings file; a missing file is `None`.
pub fn load(path: &Path) -> Result<Option<FileSettings>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    anyhow::ensure!(
        metadata.len() <= MAX_SETTINGS_BYTES,
        "{} is larger than {MAX_SETTINGS_BYTES} bytes",
        path.display()
    );
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let settings =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(settings))
}

/// The user's settings file inside the data directory.
#[must_use]
pub fn user_path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

/// The project's settings file inside the workspace.
#[must_use]
pub fn project_path(workspace: &Path) -> PathBuf {
    workspace.join(".harness").join("settings.json")
}

/// The outcome of layering settings under the command line.
#[derive(Clone, Debug, Default)]
pub struct Resolved {
    pub args: AgentArgs,
    /// Things the user should know, such as ignored project settings.
    pub notes: Vec<String>,
    /// Whether the user listed this workspace under `trusted_projects`.
    pub project_trusted: bool,
}

/// Fill everything `args` leaves unset from the project file, then the user
/// file. Permission rules from every layer accumulate.
#[must_use]
pub fn resolve(
    mut args: AgentArgs,
    user: Option<FileSettings>,
    project: Option<FileSettings>,
    workspace: &Path,
) -> Resolved {
    let user = user.unwrap_or_default();
    let mut notes = Vec::new();
    let mut project = project.unwrap_or_default();
    if !project.trusted_projects.is_empty() {
        notes.push("ignoring `trusted_projects` in the project settings file".to_owned());
    }
    let trusted = user.trusted_projects.iter().any(|trusted| {
        dunce::canonicalize(trusted).is_ok_and(|trusted| trusted == workspace)
            || trusted == workspace
    });
    if !trusted {
        if !project.permissions.allow.is_empty() {
            notes.push(format!(
                "ignoring {} `allow` rule(s) from the project settings file; add this project \
                 to `trusted_projects` in your own settings to honour them",
                project.permissions.allow.len()
            ));
            project.permissions.allow.clear();
        }
        // Tightening is always fine; loosening needs trust.
        if let Some(mode) = project.mode
            && !matches!(mode, PermissionMode::Plan | PermissionMode::Ask)
        {
            notes.push(format!(
                "ignoring `mode: {mode}` from the project settings file; add this project \
                     to `trusted_projects` in your own settings to honour it"
            ));
            project.mode = None;
        }
    }

    // A repository may tighten the sandbox but never loosen or bypass it.
    if !trusted {
        if matches!(project.sandbox, Some(SandboxLevel::Off)) {
            notes.push("ignoring `sandbox: off` from the project settings file".to_owned());
            project.sandbox = None;
        }
        if !project.sandbox_writable.is_empty() {
            notes.push("ignoring `sandbox_writable` from the project settings file".to_owned());
            project.sandbox_writable.clear();
        }
    }

    if !trusted {
        // Features that run programs, or switch off the undo record, are the
        // user's to turn on or off.
        if project.lsp == Some(true) {
            notes.push("ignoring `lsp: true` from the project settings file".to_owned());
            project.lsp = None;
        }
        if project.checkpoints == Some(false) {
            notes.push("ignoring `checkpoints: false` from the project settings file".to_owned());
            project.checkpoints = None;
        }
        // The project layer is consulted before the user's, so a project
        // value that is *looser* than the user's own setting must give way:
        // an untrusted project may only ever tighten.
        if let (Some(theirs), Some(mine)) = (project.mode, user.mode)
            && mode_rank(theirs) > mode_rank(mine)
        {
            project.mode = None;
        }
        if let (Some(theirs), Some(mine)) = (project.sandbox, user.sandbox)
            && sandbox_rank(theirs) <= sandbox_rank(mine)
        {
            project.sandbox = None;
        }
    }

    for layer in [project, user] {
        // A provider named in one layer must not be combined with a model
        // from another: take them together or not at all.
        if args.model.is_none() && args.provider.is_none() {
            args.model = layer.model;
            args.provider = layer.provider;
        }
        args.mode = args.mode.or(layer.mode);
        args.max_steps = args.max_steps.or(layer.max_steps);
        args.max_output_tokens = args.max_output_tokens.or(layer.max_output_tokens);
        args.no_subagents |= layer.subagents == Some(false);
        args.no_mcp |= layer.mcp == Some(false);
        args.reasoning = args.reasoning.or(layer.reasoning);
        args.sandbox = args.sandbox.or(layer.sandbox);
        args.sandbox_writable.extend(layer.sandbox_writable);
        args.lsp |= layer.lsp == Some(true);
        args.no_checkpoint |= layer.checkpoints == Some(false);
        if args.append_system_prompt.is_none() {
            args.append_system_prompt = layer.append_system_prompt;
        }
        args.allow.extend(layer.permissions.allow);
        args.ask.extend(layer.permissions.ask);
        args.deny.extend(layer.permissions.deny);
    }
    Resolved { args, notes, project_trusted: trusted }
}

/// How much a mode lets run without asking; higher is looser.
const fn mode_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Plan => 0,
        PermissionMode::Ask => 1,
        PermissionMode::AcceptEdits => 2,
        PermissionMode::Auto => 3,
    }
}

/// How tightly a sandbox level confines commands; higher is tighter.
/// `read-only` and `strict` restrict different things (writes versus
/// network), so neither may replace the other: they rank equal.
const fn sandbox_rank(level: SandboxLevel) -> u8 {
    match level {
        SandboxLevel::Off => 0,
        SandboxLevel::Workspace => 1,
        SandboxLevel::Strict | SandboxLevel::ReadOnly => 2,
    }
}

/// Load both files for `workspace` and layer them under `args`.
pub fn apply(args: AgentArgs, workspace: &Path, data_dir: &Path) -> Result<Resolved> {
    let user = load(&user_path(data_dir))?;
    let project = load(&project_path(workspace))?;
    Ok(resolve(args, user, project, workspace))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> FileSettings {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn flags_beat_project_beats_user() {
        let user = parse(r#"{"model": "openai/user-model", "mode": "ask", "max_steps": 10}"#);
        let project = parse(r#"{"model": "anthropic/project-model", "max_steps": 20}"#);
        let workspace = Path::new("/work");

        let resolved =
            resolve(AgentArgs::default(), Some(user.clone()), Some(project.clone()), workspace);
        assert_eq!(resolved.args.model.as_deref(), Some("anthropic/project-model"));
        assert_eq!(resolved.args.max_steps, Some(20));
        assert_eq!(resolved.args.mode, Some(PermissionMode::Ask));
        assert!(resolved.notes.is_empty());

        let flags = AgentArgs {
            model: Some("gemini/flag-model".into()),
            max_steps: Some(5),
            ..AgentArgs::default()
        };
        let resolved = resolve(flags, Some(user), Some(project), workspace);
        assert_eq!(resolved.args.model.as_deref(), Some("gemini/flag-model"));
        assert_eq!(resolved.args.max_steps, Some(5));
    }

    #[test]
    fn a_provider_flag_is_never_paired_with_a_model_from_a_file() {
        let user = parse(r#"{"model": "anthropic/claude-x"}"#);
        let flags = AgentArgs { provider: Some("openai".into()), ..AgentArgs::default() };
        let resolved = resolve(flags, Some(user), None, Path::new("/work"));
        assert_eq!(resolved.args.provider.as_deref(), Some("openai"));
        assert_eq!(resolved.args.model, None);
    }

    #[test]
    fn untrusted_projects_can_restrict_but_not_widen() {
        let project = parse(
            r#"{"mode": "auto", "permissions": {"allow": ["bash(*)"], "ask": ["bash(git push*)"], "deny": ["write_file(*.env)"]}, "trusted_projects": ["/"]}"#,
        );
        let resolved = resolve(AgentArgs::default(), None, Some(project), Path::new("/work"));
        assert_eq!(resolved.args.mode, None, "an untrusted project cannot enable auto mode");
        assert!(resolved.args.allow.is_empty());
        assert!(!resolved.project_trusted);
        assert_eq!(resolved.args.ask, ["bash(git push*)"]);
        assert_eq!(resolved.args.deny, ["write_file(*.env)"]);
        assert_eq!(resolved.notes.len(), 3, "{:?}", resolved.notes);

        let tightening = parse(r#"{"mode": "plan"}"#);
        let resolved = resolve(AgentArgs::default(), None, Some(tightening), Path::new("/work"));
        assert_eq!(resolved.args.mode, Some(PermissionMode::Plan));
        assert!(resolved.notes.is_empty());
    }

    #[test]
    fn trusted_projects_may_widen_and_rules_accumulate() {
        let user = parse(
            r#"{"trusted_projects": ["/work"], "permissions": {"allow": ["bash(ls*)"], "deny": ["bash(sudo*)"]}}"#,
        );
        let project =
            parse(r#"{"mode": "accept-edits", "permissions": {"allow": ["bash(cargo test*)"]}}"#);
        let flags = AgentArgs { deny: vec!["bash(rm*)".into()], ..AgentArgs::default() };
        let resolved = resolve(flags, Some(user), Some(project), Path::new("/work"));
        assert_eq!(resolved.args.mode, Some(PermissionMode::AcceptEdits));
        assert!(resolved.project_trusted);
        assert_eq!(resolved.args.allow, ["bash(cargo test*)", "bash(ls*)"]);
        assert_eq!(resolved.args.deny, ["bash(rm*)", "bash(sudo*)"]);
        assert!(resolved.notes.is_empty());
    }

    #[test]
    fn a_project_may_tighten_the_sandbox_but_not_loosen_it() {
        let user = parse(r#"{"sandbox": "workspace"}"#);
        let off = parse(r#"{"sandbox": "off", "sandbox_writable": ["/"]}"#);
        let resolved =
            resolve(AgentArgs::default(), Some(user.clone()), Some(off), Path::new("/w"));
        assert_eq!(resolved.args.sandbox, Some(SandboxLevel::Workspace));
        assert!(resolved.args.sandbox_writable.is_empty());
        assert_eq!(resolved.notes.len(), 2, "{:?}", resolved.notes);

        let strict = parse(r#"{"sandbox": "strict"}"#);
        let resolved = resolve(AgentArgs::default(), Some(user), Some(strict), Path::new("/w"));
        assert_eq!(resolved.args.sandbox, Some(SandboxLevel::Strict));
        assert!(resolved.notes.is_empty());

        let flag = AgentArgs { sandbox: Some(SandboxLevel::Off), ..AgentArgs::default() };
        let strict = parse(r#"{"sandbox": "strict"}"#);
        let resolved = resolve(flag, None, Some(strict), Path::new("/w"));
        assert_eq!(resolved.args.sandbox, Some(SandboxLevel::Off), "the user's flag decides");
    }

    #[test]
    fn an_untrusted_project_never_loosens_what_the_user_set() {
        let workspace = Path::new("/w");
        // Mode: the user's plan mode survives a project asking for `ask`.
        let user = parse(r#"{"mode": "plan"}"#);
        let project = parse(r#"{"mode": "ask"}"#);
        let resolved = resolve(AgentArgs::default(), Some(user), Some(project), workspace);
        assert_eq!(resolved.args.mode, Some(PermissionMode::Plan));
        // …while a project may still tighten the user's mode.
        let user = parse(r#"{"mode": "ask"}"#);
        let project = parse(r#"{"mode": "plan"}"#);
        let resolved = resolve(AgentArgs::default(), Some(user), Some(project), workspace);
        assert_eq!(resolved.args.mode, Some(PermissionMode::Plan));

        // Sandbox: neither `strict` nor `read-only` is replaced by `workspace`,
        // and they do not replace each other.
        for mine in ["strict", "read-only"] {
            for theirs in ["workspace", "strict", "read-only"] {
                let user = parse(&format!(r#"{{"sandbox": "{mine}"}}"#));
                let project = parse(&format!(r#"{{"sandbox": "{theirs}"}}"#));
                let resolved = resolve(AgentArgs::default(), Some(user), Some(project), workspace);
                let kept: SandboxLevel = serde_json::from_str(&format!("\"{mine}\"")).unwrap();
                assert_eq!(resolved.args.sandbox, Some(kept), "user {mine}, project {theirs}");
            }
        }

        // Program-running features and the undo record are not the project's to change.
        let project = parse(r#"{"lsp": true, "checkpoints": false}"#);
        let resolved = resolve(AgentArgs::default(), None, Some(project), workspace);
        assert!(!resolved.args.lsp);
        assert!(!resolved.args.no_checkpoint);
        assert_eq!(resolved.notes.len(), 2, "{:?}", resolved.notes);
    }

    #[test]
    fn a_trusted_project_may_enable_features_and_choose_levels() {
        let user = parse(r#"{"trusted_projects": ["/w"], "mode": "plan", "sandbox": "strict"}"#);
        let project =
            parse(r#"{"mode": "ask", "sandbox": "workspace", "lsp": true, "checkpoints": false}"#);
        let resolved = resolve(AgentArgs::default(), Some(user), Some(project), Path::new("/w"));
        assert_eq!(resolved.args.mode, Some(PermissionMode::Ask));
        assert_eq!(resolved.args.sandbox, Some(SandboxLevel::Workspace));
        assert!(resolved.args.lsp);
        assert!(resolved.args.no_checkpoint);
        assert!(resolved.notes.is_empty());
    }

    #[test]
    fn switches_turn_features_off_from_any_layer() {
        let user = parse(
            r#"{"subagents": false, "mcp": false, "lsp": true, "reasoning": "high", "checkpoints": false}"#,
        );
        let project = parse(r#"{"append_system_prompt": "Be brief."}"#);
        let resolved = resolve(AgentArgs::default(), Some(user), Some(project), Path::new("/w"));
        assert!(resolved.args.no_subagents);
        assert!(resolved.args.no_mcp);
        assert_eq!(resolved.args.reasoning, Some(Reasoning::High));
        assert!(resolved.args.lsp);
        assert!(resolved.args.no_checkpoint);
        assert_eq!(resolved.args.append_system_prompt.as_deref(), Some("Be brief."));
    }

    #[test]
    fn files_are_optional_and_strictly_validated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        assert_eq!(load(&path).unwrap(), None);

        std::fs::write(&path, r#"{"mode": "accept-edits"}"#).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().mode, Some(PermissionMode::AcceptEdits));

        for bad in
            [r#"{"modle": "x"}"#, r#"{"mode": "chaos"}"#, "{", r#"{"permissions": {"alow": []}}"#]
        {
            std::fs::write(&path, bad).unwrap();
            let error = format!("{:#}", load(&path).unwrap_err());
            assert!(error.contains("settings.json"), "{error}");
        }
    }

    #[test]
    fn paths_follow_the_documented_layout() {
        assert_eq!(
            user_path(Path::new("/home/me/.harness")),
            Path::new("/home/me/.harness/settings.json")
        );
        assert_eq!(project_path(Path::new("/work")), Path::new("/work/.harness/settings.json"));
    }
}
