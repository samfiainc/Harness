use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    FilePosition, PositionEncoding, Severity,
    test_support::{FakeLauncher, FakeServer, Installed, Reply, test_options},
};

const ALL: &[&str] =
    &["rust-analyzer", "typescript-language-server", "pyright-langserver", "ruff", "gopls"];

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    manager: LspManager,
    launcher: Arc<FakeLauncher>,
}

impl Fixture {
    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn uri(&self, relative: &str) -> String {
        Url::from_file_path(self.root.join(relative)).unwrap().to_string()
    }
}

use lsp_types::Url;

fn fast() -> ManagerOptions {
    ManagerOptions {
        client: test_options(),
        diagnostics_debounce: Duration::from_millis(10),
        diagnostics_timeout: Duration::from_secs(5),
        restart: RestartPolicy {
            max_attempts: 2,
            initial_backoff: Duration::from_millis(60),
            max_backoff: Duration::from_millis(200),
            stable_after: Duration::from_secs(3600),
        },
        ..Default::default()
    }
}

fn fixture_with(
    installed: &[&'static str],
    options: ManagerOptions,
    factory: impl Fn(&str, usize) -> Result<FakeServer, LspError> + Send + Sync + 'static,
) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let launcher = FakeLauncher::new(factory);
    let manager = LspManager::with_parts(
        &root,
        ServerRegistry::builtin(),
        Arc::new(Installed(installed.to_vec())),
        launcher.clone(),
        options,
    )
    .unwrap();
    Fixture { _temp: temp, root, manager, launcher }
}

fn fixture() -> Fixture {
    fixture_with(ALL, fast(), |_, _| Ok(linting()))
}

/// A server that reports `ERR_x` tokens as errors and `WARN_x` tokens as
/// warnings, with UTF-16 columns like a real default-encoding server.
fn linting() -> FakeServer {
    FakeServer::new().diagnose(lint)
}

fn lint(text: &str) -> Value {
    let mut diagnostics = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        for (marker, severity) in [("ERR_", 1), ("WARN_", 2)] {
            let Some(byte) = line.find(marker) else { continue };
            let token: String =
                line[byte..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let start = line[..byte].encode_utf16().count();
            let end = start + token.encode_utf16().count();
            diagnostics.push(json!({
                "range": {
                    "start": { "line": line_index, "character": start },
                    "end": { "line": line_index, "character": end },
                },
                "severity": severity,
                "source": "fake",
                "code": "E1",
                "message": format!("problem {token}"),
            }));
        }
    }
    json!(diagnostics)
}

fn messages(diagnostics: &[crate::FileDiagnostic]) -> Vec<&str> {
    diagnostics.iter().map(|diagnostic| diagnostic.message.as_str()).collect()
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 },
    })
}

// ------------------------------------------------------- spawning & roots

#[tokio::test]
async fn servers_start_lazily_once_per_server_and_project_root() {
    let f = fixture();
    f.write("web/package.json", "{}");
    f.write("api/package.json", "{}");
    let web_a = f.write("web/src/a.ts", "export const a = 1;");
    let web_b = f.write("web/src/b.ts", "export const b = 2;");
    let api = f.write("api/index.ts", "export {};");
    assert!(f.launcher.launches().is_empty(), "nothing may start before a file is touched");
    assert!(f.manager.server_status().is_empty());

    f.manager.touch_file(&web_a).await.unwrap();
    f.manager.touch_file(&web_b).await.unwrap();
    f.manager.touch_file(&api).await.unwrap();

    let launches = f.launcher.launches();
    assert_eq!(launches.len(), 2, "one server per package root");
    assert_eq!(launches[0].root, f.root.join("web"));
    assert_eq!(launches[1].root, f.root.join("api"));
    assert_eq!(launches[0].program, Path::new("/fake/bin/typescript-language-server"));

    let initialize = launches[0].peer.wait_for("initialize").await;
    assert_eq!(
        initialize["params"]["rootUri"],
        Url::from_directory_path(f.root.join("web")).unwrap().as_str()
    );
    let opened = launches[0].peer.all("textDocument/didOpen");
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[0]["params"]["textDocument"]["languageId"], "typescript");

    let status = f.manager.server_status();
    assert_eq!(status.len(), 2);
    assert!(status.iter().all(|server| server.state == ServerState::Running));
    assert_eq!(status[0].root, f.root.join("api"));
}

#[tokio::test]
async fn cargo_workspaces_share_one_server_and_pass_configuration() {
    let f = fixture_with(ALL, fast(), |_, _| Ok(linting()));
    f.write("Cargo.toml", "[workspace]");
    f.write("crates/a/Cargo.toml", "[package]");
    f.write("go/go.mod", "module x");
    let a = f.write("crates/a/src/lib.rs", "");
    let b = f.write("src/main.rs", "");
    let go = f.write("go/main.go", "package main");
    f.manager.touch_file(&a).await.unwrap();
    f.manager.touch_file(&b).await.unwrap();
    f.manager.touch_file(&go).await.unwrap();

    assert_eq!(f.launcher.count("rust-analyzer"), 1);
    assert_eq!(f.launcher.launches()[0].root, f.root);
    // Definition settings reach the server and answer its configuration pulls.
    let gopls = f.launcher.peer("gopls");
    let pushed = gopls.wait_for("workspace/didChangeConfiguration").await;
    assert_eq!(pushed["params"]["settings"]["gopls"]["staticcheck"], false);
    let pulled = gopls
        .request("workspace/configuration", json!({ "items": [{ "section": "gopls" }] }))
        .await;
    assert_eq!(pulled["result"], json!([{ "staticcheck": false }]));
}

#[tokio::test]
async fn concurrent_touches_start_a_server_only_once() {
    let f = fixture();
    let path = f.write("src/lib.rs", "fn main() {}");
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (manager, path) = (f.manager.clone(), path.clone());
        tasks.spawn(async move { manager.touch_file(&path).await.unwrap() });
    }
    while let Some(report) = tasks.join_next().await {
        assert_eq!(report.unwrap().servers, ["rust-analyzer"]);
    }
    assert_eq!(f.launcher.count("rust-analyzer"), 1);
    assert_eq!(f.launcher.peer("rust-analyzer").all("textDocument/didOpen").len(), 1);
}

#[tokio::test]
async fn missing_and_unconfigured_servers_are_explained_not_fatal() {
    let f = fixture_with(&["ruff"], fast(), |_, _| Ok(linting()));
    let readme = f.write("README.md", "# hi");
    let report = f.manager.touch_file(&readme).await.unwrap();
    assert!(report.servers.is_empty() && report.diagnostics.is_empty());
    assert_eq!(report.notes, ["no language server is configured for .md files"]);
    assert!(!f.manager.handles(&readme));

    let makefile = f.write("Makefile", "all:");
    let report = f.manager.touch_file(&makefile).await.unwrap();
    assert!(report.notes[0].contains("without an extension"));

    // Python has two servers; only ruff is installed.
    let script = f.write("app.py", "x = ERR_undefined");
    let report = f.manager.touch_file(&script).await.unwrap();
    assert_eq!(report.servers, ["ruff"]);
    assert_eq!(messages(&report.diagnostics), ["problem ERR_undefined"]);
    assert_eq!(
        report.notes,
        ["pyright is not installed (looked for `basedpyright-langserver` or \
          `pyright-langserver` on PATH)"]
    );
    let status = f.manager.server_status();
    assert_eq!(status[0].id, "pyright");
    assert_eq!(status[0].state, ServerState::Failed);
    assert!(status[0].detail.as_ref().unwrap().contains("not installed"));
    assert_eq!(status[1].state, ServerState::Running);

    // The missing server is not probed again on every touch.
    f.manager.touch_file(&script).await.unwrap();
    assert_eq!(f.launcher.launches().len(), 1);
}

#[tokio::test]
async fn disabled_configuration_reports_why_nothing_ran() {
    let temp = tempfile::tempdir().unwrap();
    let mut registry = ServerRegistry::builtin();
    registry.apply_config(crate::LspConfig::from_json(r#"{ "disabled": true }"#).unwrap()).unwrap();
    let manager = LspManager::with_parts(
        temp.path(),
        registry,
        Arc::new(Installed(ALL.to_vec())),
        FakeLauncher::new(|_, _| Ok(linting())),
        fast(),
    )
    .unwrap();
    fs::write(temp.path().join("a.rs"), "").unwrap();
    let report = manager.touch_file(Path::new("a.rs")).await.unwrap();
    assert_eq!(report.notes, ["language servers are disabled by configuration"]);
}

#[tokio::test]
async fn construction_validates_the_root_and_options() {
    let temp = tempfile::tempdir().unwrap();
    let build = |root: &Path, options: ManagerOptions| {
        LspManager::with_parts(
            root,
            ServerRegistry::builtin(),
            Arc::new(Installed(Vec::new())),
            FakeLauncher::new(|_, _| Ok(linting())),
            options,
        )
    };
    assert!(matches!(
        build(&temp.path().join("missing"), fast()),
        Err(LspError::InvalidWorkspaceRoot(_))
    ));
    let file = temp.path().join("file");
    fs::write(&file, "").unwrap();
    assert!(matches!(build(&file, fast()), Err(LspError::InvalidWorkspaceRoot(_))));
    assert!(matches!(
        build(temp.path(), ManagerOptions { max_servers: 0, ..fast() }),
        Err(LspError::InvalidOptions(_))
    ));
    let manager = LspManager::new(temp.path(), ServerRegistry::empty(), fast()).unwrap();
    assert_eq!(manager.workspace_root(), dunce::canonicalize(temp.path()).unwrap());
    assert!(manager.registry().definitions().is_empty());
    assert_eq!(manager.options().max_servers, 6);
}

// ------------------------------------------------------ touch & diagnostics

#[tokio::test]
async fn touching_syncs_from_disk_and_returns_settled_diagnostics() {
    let f = fixture();
    let path = f.write("src/lib.rs", "fn a() {}\nlet s = \"😀\"; ERR_first\n  WARN_second\n");

    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(report.path, path);
    assert_eq!(report.servers, ["rust-analyzer"]);
    assert!(report.notes.is_empty(), "{:?}", report.notes);
    assert_eq!(report.diagnostics.len(), 2);
    let error = &report.diagnostics[0];
    assert_eq!(error.severity, Severity::Error);
    // The emoji is two UTF-16 units but one character: column 14, not 15.
    assert_eq!(error.start, FilePosition::new(2, 14));
    assert_eq!(error.end, FilePosition::new(2, 23));
    assert_eq!((error.source.as_deref(), error.code.as_deref()), (Some("fake"), Some("E1")));
    assert_eq!(error.server, "rust-analyzer");
    assert_eq!(error.render(&f.root), "src/lib.rs:2:14 error [fake E1] problem ERR_first");
    assert_eq!(report.diagnostics[1].severity, Severity::Warning);
    assert_eq!(report.diagnostics[1].start, FilePosition::new(3, 3));

    // An edit on disk becomes a versioned change followed by a save.
    f.write("src/lib.rs", "fn a() {}\n");
    let report = f.manager.touch_file(&path).await.unwrap();
    assert!(report.diagnostics.is_empty());
    // Touching again without a change sends nothing.
    f.manager.touch_file(&path).await.unwrap();

    let peer = f.launcher.peer("rust-analyzer");
    let change = peer.wait_for("textDocument/didChange").await;
    assert_eq!(change["params"]["textDocument"]["version"], 2);
    assert_eq!(change["params"]["contentChanges"][0]["text"], "fn a() {}\n");
    let sync: Vec<String> = peer
        .methods()
        .into_iter()
        .filter(|method| method.starts_with("textDocument/did"))
        .collect();
    assert_eq!(
        sync,
        [
            "textDocument/didOpen",
            "textDocument/didSave",
            "textDocument/didChange",
            "textDocument/didSave"
        ]
    );
    // The same file is addressable relative to the workspace root.
    assert_eq!(f.manager.diagnostics(Path::new("src/lib.rs")).await.unwrap(), report.diagnostics);
}

#[tokio::test]
async fn columns_follow_the_negotiated_encoding() {
    let f = fixture_with(ALL, fast(), |_, _| {
        // A UTF-8 server counts bytes: 名前 is six of them.
        Ok(FakeServer::new().capability("positionEncoding", json!("utf-8")).on(
            "textDocument/didOpen",
            |params, peer| {
                peer.publish(
                    params["textDocument"]["uri"].as_str().unwrap(),
                    Some(1),
                    json!([{ "range": { "start": { "line": 0, "character": 13 }, "end": { "line": 0, "character": 16 } }, "message": "bytes" }]),
                );
                Reply::Deferred
            },
        ))
    });
    let path = f.write("a.rs", "let 名前 = bad;");
    let report = f.manager.touch_file(&path).await.unwrap();
    // "let " (4 bytes) + 名前 (6 bytes, 2 chars) + " = " (3) → byte 13 is char 9.
    assert_eq!(report.diagnostics[0].start, FilePosition::new(1, 10));
    assert_eq!(report.diagnostics[0].end, FilePosition::new(1, 13));
    // A diagnostic without a severity is treated as an error.
    assert_eq!(report.diagnostics[0].severity, Severity::Error);
}

#[tokio::test]
async fn diagnostics_from_every_server_for_a_file_are_merged() {
    let f = fixture_with(ALL, fast(), |id, _| {
        let id = id.to_owned();
        Ok(FakeServer::new().on("textDocument/didOpen", move |params, peer| {
            let line = if id == "ruff" { 1 } else { 0 };
            peer.publish(
                params["textDocument"]["uri"].as_str().unwrap(),
                Some(1),
                json!([
                    { "range": range((line, 0), (line, 1)), "severity": 1, "source": id, "message": format!("from {id}") },
                    // Both servers report this one identically.
                    { "range": range((5, 0), (5, 1)), "severity": 2, "source": "shared", "message": "duplicate" },
                ]),
            );
            Reply::Deferred
        }))
    });
    let path = f.write("app.py", "import os\nimport sys\n");
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(report.servers, ["pyright", "ruff"]);
    assert_eq!(messages(&report.diagnostics), ["from pyright", "from ruff", "duplicate"]);
}

#[tokio::test]
async fn slow_diagnostics_time_out_softly_and_show_up_later() {
    let options = ManagerOptions { diagnostics_timeout: Duration::from_millis(80), ..fast() };
    let f = fixture_with(ALL, options, |_, _| Ok(FakeServer::new()));
    let path = f.write("slow.rs", "ERR_late");

    let report = f.manager.touch_file(&path).await.unwrap();
    assert!(report.diagnostics.is_empty());
    assert_eq!(report.servers, ["rust-analyzer"]);
    assert_eq!(report.notes.len(), 1);
    assert!(report.notes[0].contains("not ready within 80ms"), "{:?}", report.notes);

    // The server finishes its analysis after we stopped waiting.
    f.launcher.peer("rust-analyzer").publish(&f.uri("slow.rs"), Some(1), lint("ERR_late"));
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(messages(&report.diagnostics), ["problem ERR_late"]);
    assert!(report.notes.is_empty());
}

#[tokio::test]
async fn pull_diagnostics_are_used_when_the_server_supports_them() {
    let f = fixture_with(ALL, fast(), |_, _| {
        Ok(FakeServer::new()
            .capability("diagnosticProvider", json!({ "interFileDependencies": false }))
            .reply(
                "textDocument/diagnostic",
                json!({ "kind": "full", "items": [{ "range": range((0, 0), (0, 3)), "severity": 1, "message": "pulled" }] }),
            ))
    });
    let path = f.write("a.rs", "bad");
    let started = std::time::Instant::now();
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(messages(&report.diagnostics), ["pulled"]);
    assert!(started.elapsed() < Duration::from_secs(2), "pull must not wait for pushes");
    // An unchanged file is pulled again rather than assumed current.
    f.manager.touch_file(&path).await.unwrap();
    assert_eq!(f.launcher.peer("rust-analyzer").all("textDocument/diagnostic").len(), 2);
}

#[tokio::test]
async fn pushed_results_of_a_background_check_are_awaited_after_a_pull() {
    // rust-analyzer's shape: native diagnostics are pulled (and come back
    // clean), while `cargo check` runs on save and pushes its findings later.
    let f = fixture_with(ALL, fast(), |_, _| {
        Ok(FakeServer::new()
            .capability("diagnosticProvider", json!({ "interFileDependencies": true }))
            .reply("textDocument/diagnostic", json!({ "kind": "full", "items": [] }))
            .on("textDocument/didSave", |params, peer| {
                let uri = params["textDocument"]["uri"].as_str().unwrap().to_owned();
                let peer = peer.clone();
                peer.notify("$/progress", json!({ "token": "flycheck", "value": { "kind": "begin" } }));
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    peer.publish(
                        &uri,
                        None,
                        json!([{ "range": range((0, 0), (0, 1)), "severity": 1, "source": "rustc", "message": "mismatched types" }]),
                    );
                    peer.notify("$/progress", json!({ "token": "flycheck", "value": { "kind": "end" } }));
                });
                Reply::Deferred
            }))
    });
    let path = f.write("a.rs", "let x: u32 = \"\";");
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(messages(&report.diagnostics), ["mismatched types"]);
    assert!(report.notes.is_empty(), "{:?}", report.notes);
}

#[tokio::test]
async fn a_slow_start_outlives_the_caller_instead_of_restarting() {
    let f =
        fixture_with(ALL, fast(), |_, _| Ok(linting().on("initialize", |_, _| Reply::Deferred)));
    let path = f.write("a.rs", "ERR_x");

    // The caller's budget runs out while the server is still initializing.
    let started = std::time::Instant::now();
    let report =
        f.manager.touch_file_with_timeout(&path, Duration::from_millis(100)).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert!(report.servers.is_empty());
    assert_eq!(report.notes, ["rust-analyzer is still starting"]);
    // The edit hook gives up just as quietly.
    assert_eq!(f.manager.diagnostics_after_edit(&path, Duration::from_millis(100)).await, None);

    // Start-up was not abandoned: once the server answers, it is simply there.
    let peer = f.launcher.peer("rust-analyzer");
    let initialize = peer.wait_for("initialize").await;
    peer.respond(
        &initialize["id"],
        json!({ "capabilities": crate::test_support::full_capabilities() }),
    );
    peer.wait_for("initialized").await;
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(report.servers, ["rust-analyzer"]);
    assert_eq!(messages(&report.diagnostics), ["problem ERR_x"]);
    assert_eq!(f.launcher.count("rust-analyzer"), 1, "the slow server must not be relaunched");
}

#[tokio::test]
async fn all_diagnostics_cover_unopened_workspace_files_only() {
    let f = fixture();
    let path = f.write("src/lib.rs", "ERR_here");
    f.write("src/other.rs", "x 😀 y");
    f.manager.touch_file(&path).await.unwrap();

    let peer = f.launcher.peer("rust-analyzer");
    // Project-wide results: a file we never opened, one outside the
    // workspace, a non-file URI, and a file that has since been fixed.
    peer.publish(
        &f.uri("src/other.rs"),
        None,
        json!([{ "range": range((0, 5), (0, 6)), "severity": 2, "message": "elsewhere" }]),
    );
    peer.publish(
        "file:///outside/dep.rs",
        None,
        json!([{ "range": range((0, 0), (0, 1)), "message": "dependency" }]),
    );
    peer.publish(
        "untitled:Untitled-1",
        None,
        json!([{ "range": range((0, 0), (0, 1)), "message": "virtual" }]),
    );
    peer.publish(&f.uri("src/clean.rs"), None, json!([]));
    peer.publish(
        &f.uri("src/sentinel.rs"),
        None,
        json!([{ "range": range((0, 0), (0, 0)), "message": "last" }]),
    );
    let other = f.root.join("src/other.rs");
    let sentinel = f.root.join("src/sentinel.rs");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !f.manager.all_diagnostics().await.contains_key(&sentinel) {
        assert!(std::time::Instant::now() < deadline, "publications never arrived");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let all = f.manager.all_diagnostics().await;
    let files: Vec<&PathBuf> = all.keys().collect();
    assert_eq!(files, [&path, &other, &sentinel]);
    // Columns of unopened files are converted using the text on disk.
    assert_eq!(all[&other][0].start, FilePosition::new(1, 5));
    assert_eq!(messages(&all[&path]), ["problem ERR_here"]);
}

#[tokio::test]
async fn deleted_files_are_closed_and_their_diagnostics_dropped() {
    let f = fixture();
    let path = f.write("gone.rs", "ERR_x");
    assert_eq!(f.manager.touch_file(&path).await.unwrap().diagnostics.len(), 1);

    fs::remove_file(&path).unwrap();
    let report = f.manager.touch_file(&path).await.unwrap();
    assert!(report.diagnostics.is_empty());
    assert_eq!(report.notes, ["the file does not exist"]);
    let close = f.launcher.peer("rust-analyzer").wait_for("textDocument/didClose").await;
    assert_eq!(close["params"]["textDocument"]["uri"], f.uri("gone.rs"));
    assert!(f.manager.all_diagnostics().await.is_empty());
}

#[tokio::test]
async fn unsuitable_paths_are_rejected_with_reasons() {
    let options = ManagerOptions { max_file_bytes: 16, ..fast() };
    let f = fixture_with(ALL, options, |_, _| Ok(linting()));

    let outside = tempfile::tempdir().unwrap();
    let foreign = outside.path().join("x.rs");
    fs::write(&foreign, "").unwrap();
    for path in [foreign.as_path(), Path::new("../x.rs"), Path::new("/etc/passwd.rs")] {
        assert!(
            matches!(f.manager.touch_file(path).await, Err(LspError::OutsideWorkspace(_))),
            "{}",
            path.display()
        );
        assert!(f.manager.diagnostics(path).await.is_err());
    }

    let big = f.write("big.rs", &"x".repeat(17));
    let error = f.manager.touch_file(&big).await.unwrap_err().to_string();
    assert!(error.contains("17 bytes is over the 16-byte limit"), "{error}");

    let binary = f.root.join("bin.rs");
    fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
    let error = f.manager.touch_file(&binary).await.unwrap_err().to_string();
    assert!(error.contains("not valid UTF-8"), "{error}");

    fs::create_dir(f.root.join("dir.rs")).unwrap();
    let error = f.manager.touch_file(Path::new("dir.rs")).await.unwrap_err().to_string();
    assert!(error.contains("not a regular file"), "{error}");
    assert!(f.launcher.launches().is_empty(), "rejected files must not start servers");
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_leaving_the_workspace_are_rejected() {
    let f = fixture();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.rs"), "ERR_secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), f.root.join("link")).unwrap();
    assert!(matches!(
        f.manager.touch_file(Path::new("link/secret.rs")).await,
        Err(LspError::OutsideWorkspace(_))
    ));
    assert!(f.launcher.launches().is_empty());
}

// --------------------------------------------------- capacity & restarts

#[tokio::test]
async fn the_least_recently_used_server_is_stopped_at_the_cap() {
    let options = ManagerOptions { max_servers: 1, ..fast() };
    let f = fixture_with(ALL, options, |_, _| Ok(linting()));
    let rust = f.write("a.rs", "ERR_rust");
    let go = f.write("b.go", "ERR_go");

    f.manager.touch_file(&rust).await.unwrap();
    let rust_peer = f.launcher.peer("rust-analyzer");
    f.manager.touch_file(&go).await.unwrap();

    // The rust server is shut down gracefully, not killed.
    rust_peer.stopped().await;
    assert_eq!(rust_peer.methods().last().map(String::as_str), Some("exit"));
    let state = |id: &str| {
        f.manager.server_status().into_iter().find(|server| server.id == id).unwrap().state
    };
    assert_eq!(state("rust-analyzer"), ServerState::Idle);
    assert_eq!(state("gopls"), ServerState::Running);
    assert!(f.manager.diagnostics(&rust).await.unwrap().is_empty());

    // Needing it again simply starts it again.
    let report = f.manager.touch_file(&rust).await.unwrap();
    assert_eq!(messages(&report.diagnostics), ["problem ERR_rust"]);
    assert_eq!(f.launcher.count("rust-analyzer"), 2);
    f.launcher.peer("gopls").stopped().await;
}

#[tokio::test]
async fn a_crashed_server_restarts_after_its_backoff() {
    let f = fixture();
    let path = f.write("a.rs", "ERR_x");
    f.manager.touch_file(&path).await.unwrap();
    let first = f.launcher.peer("rust-analyzer");
    first.crash();
    first.stopped().await;

    // Inside the backoff window the server is reported, not respawned.
    let report = f.manager.touch_file(&path).await.unwrap();
    assert!(report.servers.is_empty());
    assert!(report.diagnostics.is_empty(), "diagnostics of a dead server are stale");
    assert!(
        report.notes[0].contains("rust-analyzer crashed")
            && report.notes[0].contains("restarting in"),
        "{:?}",
        report.notes
    );
    assert_eq!(f.launcher.count("rust-analyzer"), 1);
    let status = &f.manager.server_status()[0];
    assert_eq!(status.state, ServerState::Backoff);
    assert!(status.detail.as_ref().unwrap().contains("closed stdout"));

    tokio::time::sleep(Duration::from_millis(100)).await;
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(report.servers, ["rust-analyzer"]);
    assert_eq!(messages(&report.diagnostics), ["problem ERR_x"]);
    assert_eq!(f.launcher.count("rust-analyzer"), 2);
    // The new instance got the document from scratch.
    let reopened = f.launcher.peer("rust-analyzer").wait_for("textDocument/didOpen").await;
    assert_eq!(reopened["params"]["textDocument"]["version"], 1);
}

#[tokio::test]
async fn restarts_are_bounded_and_back_off_exponentially() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let f = fixture_with(ALL, fast(), move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(FakeServer::new().on("initialize", |_, _| Reply::Crash))
    });
    let path = f.write("a.rs", "");
    let note = |report: FileReport| report.notes.into_iter().next().unwrap();

    let first = note(f.manager.touch_file(&path).await.unwrap());
    assert!(first.contains("rust-analyzer failed to initialize"), "{first}");
    assert!(first.contains("restarting in 0.1s"), "{first}");
    // Hammering the manager during backoff does not launch anything.
    for _ in 0..5 {
        f.manager.touch_file(&path).await.unwrap();
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let second = note(f.manager.touch_file(&path).await.unwrap());
    assert!(second.contains("restarting in 0.1s"), "backoff doubles: {second}");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    tokio::time::sleep(Duration::from_millis(150)).await;
    let last = note(f.manager.touch_file(&path).await.unwrap());
    assert!(last.contains("disabled after 3 consecutive failures"), "{last}");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // Given up for good: no further launches, however long we wait.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let still = note(f.manager.touch_file(&path).await.unwrap());
    assert!(still.contains("disabled after 3"), "{still}");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(f.manager.server_status()[0].state, ServerState::Failed);
}

#[tokio::test]
async fn a_server_that_was_stable_gets_a_fresh_restart_budget() {
    let mut options = fast();
    options.restart.max_attempts = 1;
    options.restart.initial_backoff = Duration::from_millis(1);
    options.restart.stable_after = Duration::ZERO; // every run counts as stable
    let f = fixture_with(ALL, options, |_, _| Ok(linting()));
    let path = f.write("a.rs", "ERR_x");

    for round in 1..=4 {
        let report = f.manager.touch_file(&path).await.unwrap();
        assert_eq!(report.servers, ["rust-analyzer"], "round {round}: {:?}", report.notes);
        let peer = f.launcher.peer("rust-analyzer");
        peer.crash();
        peer.stopped().await;
        // Let the crash watcher record the failure and the backoff pass.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(f.launcher.count("rust-analyzer"), 4);
}

#[tokio::test]
async fn launch_failures_are_reported_and_retried() {
    let f = fixture_with(ALL, fast(), |_, launched| {
        if launched == 0 {
            // `launched` counts successful launches, so fail until one works.
            static FAILED: AtomicUsize = AtomicUsize::new(0);
            if FAILED.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(LspError::Transport("exec format error".to_owned()));
            }
        }
        Ok(linting())
    });
    let path = f.write("a.rs", "ERR_x");
    let report = f.manager.touch_file(&path).await.unwrap();
    assert!(
        report.notes[0].contains("rust-analyzer could not be started")
            && report.notes[0].contains("exec format error"),
        "{:?}",
        report.notes
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    let report = f.manager.touch_file(&path).await.unwrap();
    assert_eq!(messages(&report.diagnostics), ["problem ERR_x"]);
}

#[tokio::test]
async fn shutdown_stops_every_server_and_refuses_further_work() {
    let f = fixture();
    let rust = f.write("a.rs", "");
    let go = f.write("b.go", "");
    f.manager.touch_file(&rust).await.unwrap();
    f.manager.touch_file(&go).await.unwrap();
    let peers = [f.launcher.peer("rust-analyzer"), f.launcher.peer("gopls")];

    f.manager.shutdown().await;
    for peer in &peers {
        peer.stopped().await;
        let methods = peer.methods();
        assert_eq!(methods[methods.len() - 2..], ["shutdown", "exit"]);
    }
    assert!(f.manager.server_status().iter().all(|server| server.state == ServerState::Idle));

    let report = f.manager.touch_file(&rust).await.unwrap();
    assert_eq!(report.notes, ["the LSP manager has been shut down"]);
    assert_eq!(f.launcher.launches().len(), 2);
    f.manager.shutdown().await; // idempotent
}

#[tokio::test]
async fn dropping_the_manager_disconnects_its_servers() {
    let f = fixture();
    let path = f.write("a.rs", "");
    f.manager.touch_file(&path).await.unwrap();
    let peer = f.launcher.peer("rust-analyzer");
    let Fixture { manager, launcher, .. } = f;
    drop(manager);
    peer.stopped().await;
    drop(launcher);
}

#[test]
fn backoff_doubles_up_to_the_cap() {
    let policy = RestartPolicy {
        initial_backoff: Duration::from_millis(500),
        max_backoff: Duration::from_secs(3),
        ..Default::default()
    };
    let delays: Vec<u64> = (0..6).map(|n| policy.backoff(n).as_millis() as u64).collect();
    assert_eq!(delays, [500, 500, 1000, 2000, 3000, 3000]);
    assert_eq!(policy.backoff(u32::MAX), Duration::from_secs(3));
}

#[test]
fn failure_descriptions_keep_only_the_end_of_stderr() {
    assert_eq!(describe_failure("zls", "crashed", "eof", "  \n"), "zls crashed: eof");
    let stderr = format!("{}\nfatal: é boom\n", "noise ".repeat(500));
    let described = describe_failure("zls", "crashed", "eof", &stderr);
    assert!(described.starts_with("zls crashed: eof; stderr: "));
    assert!(described.ends_with("fatal: é boom"));
    assert!(described.chars().count() < STDERR_REPORT_CHARS + 40);
}

// ------------------------------------------------------------ navigation

/// A server with canned navigation answers pointing into `target.rs`.
fn navigator(root: &Path) -> FakeServer {
    let target = Url::from_file_path(root.join("src/target.rs")).unwrap();
    let main = Url::from_file_path(root.join("src/main.rs")).unwrap();
    // In target.rs line 1, `目标` is preceded by 7 UTF-16 units ("// 😀 " = 2+1+2+1 … see test).
    let location = json!({ "uri": target, "range": range((1, 9), (1, 15)) });
    let reference = json!({ "uri": main, "range": range((0, 3), (0, 7)) });
    FakeServer::new()
        .reply("textDocument/definition", location.clone())
        .reply("textDocument/typeDefinition", json!([location]))
        .reply(
            "textDocument/implementation",
            json!([{ "targetUri": target, "targetRange": range((0, 0), (3, 0)), "targetSelectionRange": range((1, 9), (1, 15)) }]),
        )
        .reply(
            "textDocument/references",
            // Unsorted, duplicated, and with a non-file URI to drop.
            json!([location, reference, reference, { "uri": "untitled:x", "range": range((0, 0), (0, 1)) }]),
        )
        .reply("textDocument/hover", json!({ "contents": { "kind": "markdown", "value": "```rust\nfn target()\n```" } }))
}

fn navigation_fixture() -> Fixture {
    let f = fixture_with(ALL, fast(), |_, _| unreachable!());
    let root = f.root.clone();
    let launcher = FakeLauncher::new(move |_, _| Ok(navigator(&root)));
    let manager = LspManager::with_parts(
        &f.root,
        ServerRegistry::builtin(),
        Arc::new(Installed(ALL.to_vec())),
        launcher.clone(),
        fast(),
    )
    .unwrap();
    let f = Fixture { manager, launcher, ..f };
    f.write("src/main.rs", "fn main() { let 名 = \"😀\"; target(); }\n");
    f.write("src/target.rs", "// header\n/* 😀 */ target() {}\n");
    f
}

#[tokio::test]
async fn positions_are_converted_in_both_directions() {
    let f = navigation_fixture();
    let main = f.root.join("src/main.rs");
    let line = "fn main() { let 名 = \"😀\"; target(); }";
    let column = line.chars().position(|c| c == 't').map(|_| line.find("target").unwrap());
    // Character index of `target` (bytes ≠ chars ≠ UTF-16 units on this line).
    let char_index = line[..column.unwrap()].chars().count();
    let position = FilePosition::new(1, char_index as u32 + 1);

    let found = f.manager.definition(&main, position).await.unwrap();
    assert_eq!(found.total, 1);
    let location = &found.items[0];
    assert_eq!(location.path, f.root.join("src/target.rs"));
    // Wire (1, 9) on `/* 😀 */ target() {}`: the emoji is 2 units, so char 8.
    assert_eq!(location.start, FilePosition::new(2, 9));
    assert_eq!(location.end, FilePosition::new(2, 15));
    assert_eq!(location.text.as_deref(), Some("/* 😀 */ target() {}"));
    assert_eq!(location.render(&f.root), "src/target.rs:2:9  /* 😀 */ target() {}");

    // Outbound: the request carries UTF-16 units, one more than characters
    // because of the emoji before `target`.
    let peer = f.launcher.peer("rust-analyzer");
    let request = peer.wait_for("textDocument/definition").await;
    let expected = PositionEncoding::Utf16.to_wire(line, char_index);
    assert_eq!(expected as usize, char_index + 1);
    assert_eq!(request["params"]["position"], json!({ "line": 0, "character": expected }));
    // The document was synced before the request was sent.
    let methods = peer.methods();
    let index = |method: &str| methods.iter().position(|m| m == method).unwrap();
    assert!(index("textDocument/didOpen") < index("textDocument/definition"));

    let types = f.manager.type_definition(&main, position).await.unwrap();
    assert_eq!(types.items, found.items);
    let implementations = f.manager.implementation(&main, position).await.unwrap();
    assert_eq!(implementations.items, found.items);
}

#[tokio::test]
async fn references_are_sorted_deduplicated_and_bounded() {
    let f = navigation_fixture();
    let main = f.root.join("src/main.rs");
    let references = f.manager.references(&main, FilePosition::new(1, 4), true).await.unwrap();
    let rendered: Vec<String> = references.items.iter().map(|l| l.render(&f.root)).collect();
    assert_eq!(
        rendered,
        [
            "src/main.rs:1:4  fn main() { let 名 = \"😀\"; target(); }",
            "src/target.rs:2:9  /* 😀 */ target() {}"
        ]
    );
    assert_eq!(references.total, 4);
    let request = f.launcher.peer("rust-analyzer").wait_for("textDocument/references").await;
    assert_eq!(request["params"]["context"]["includeDeclaration"], true);

    let hover = f.manager.hover(&main, FilePosition::new(1, 4)).await.unwrap();
    assert_eq!(hover.as_deref(), Some("```rust\nfn target()\n```"));
}

#[tokio::test]
async fn invalid_positions_and_missing_files_are_actionable_errors() {
    let f = navigation_fixture();
    let main = f.root.join("src/main.rs");
    let message = |error: LspError| error.to_string();

    let past = f.manager.definition(&main, FilePosition::new(99, 1)).await.unwrap_err();
    assert_eq!(message(past), "invalid position: line 99 is past the end of the file (2 lines)");
    let zero = f.manager.hover(&main, FilePosition::new(0, 1)).await.unwrap_err();
    assert!(message(zero).contains("1-based"));
    // A column past the end of the line clamps instead of failing.
    f.manager.definition(&main, FilePosition::new(1, 9_999)).await.unwrap();

    let missing = f.manager.definition(Path::new("src/nope.rs"), FilePosition::new(1, 1)).await;
    assert!(message(missing.unwrap_err()).contains("does not exist"));
    let unknown = f.manager.definition(&f.write("x.txt", ""), FilePosition::new(1, 1)).await;
    assert_eq!(
        message(unknown.unwrap_err()),
        "language server unavailable: no language server is configured for .txt files"
    );
    let empty = f.manager.rename(&main, FilePosition::new(1, 4), "  ").await.unwrap_err();
    assert!(message(empty).contains("must not be empty"));

    let position = f.manager.locate(&main, "target", Some(1)).await.unwrap();
    assert_eq!(position, FilePosition::new(1, 26));
    let absent = f.manager.locate(&main, "nowhere", None).await.unwrap_err();
    assert!(message(absent).contains("`nowhere` does not occur"));
}

#[tokio::test]
async fn requests_go_to_the_first_server_with_the_capability() {
    let f = fixture_with(ALL, fast(), |id, _| {
        Ok(if id == "pyright" {
            // A type checker without hover support.
            FakeServer::new().capabilities(json!({ "textDocumentSync": 1 }))
        } else {
            FakeServer::new().reply("textDocument/hover", json!({ "contents": "from ruff" }))
        })
    });
    let path = f.write("app.py", "import os\n");
    let hover = f.manager.hover(&path, FilePosition::new(1, 1)).await.unwrap();
    assert_eq!(hover.as_deref(), Some("from ruff"));
    assert!(f.launcher.peer("pyright").all("textDocument/hover").is_empty());

    // Nobody supports call hierarchies^W renames here except… nobody.
    let f = fixture_with(&["ruff"], fast(), |_, _| {
        Ok(FakeServer::new().capabilities(json!({ "textDocumentSync": 1 })))
    });
    let path = f.write("app.py", "import os\n");
    let error = f.manager.rename(&path, FilePosition::new(1, 1), "x").await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "language server unavailable: pyright is not installed (looked for \
         `basedpyright-langserver` or `pyright-langserver` on PATH); ruff does not support rename"
    );
}

#[tokio::test]
async fn document_outlines_flatten_with_depth() {
    let f = fixture_with(ALL, fast(), |_, _| {
        Ok(FakeServer::new().reply(
            "textDocument/documentSymbol",
            json!([{
                "name": "Config", "kind": 23, "detail": "struct",
                "range": range((0, 0), (3, 1)), "selectionRange": range((0, 11), (0, 17)),
                "children": [{
                    "name": "port", "kind": 8, "detail": "",
                    "range": range((1, 4), (1, 13)), "selectionRange": range((1, 4), (1, 8)),
                }],
            }, {
                "name": "main", "kind": 12,
                "range": range((4, 0), (4, 12)), "selectionRange": range((4, 3), (4, 7)),
            }]),
        ))
    });
    let path = f.write("a.rs", "pub struct Config {\n    port: u16,\n}\n\nfn main() {}\n");
    let outline = f.manager.document_symbols(&path).await.unwrap();
    let summary: Vec<(usize, &str, &str, u32, u32)> = outline
        .items
        .iter()
        .map(|s| (s.depth, s.kind, s.name.as_str(), s.location.start.line, s.location.start.column))
        .collect();
    assert_eq!(
        summary,
        [(0, "struct", "Config", 1, 12), (1, "field", "port", 2, 5), (0, "function", "main", 5, 4)]
    );
    assert_eq!(outline.items[0].detail.as_deref(), Some("struct"));
    assert_eq!(outline.items[1].detail, None, "empty details are dropped");
    assert_eq!(outline.items[1].location.text.as_deref(), Some("port: u16,"));
}

#[tokio::test]
async fn flat_outlines_and_result_limits_are_supported() {
    let options = ManagerOptions { max_results: 2, ..fast() };
    let f = fixture_with(ALL, options, |_, _| {
        let symbol = |name: &str, line: u32| {
            json!({
                "name": name, "kind": 12, "containerName": "",
                "location": { "uri": "file:///ignored.rs", "range": range((line, 0), (line, 1)) },
            })
        };
        Ok(FakeServer::new().reply(
            "textDocument/documentSymbol",
            json!([symbol("a", 0), symbol("b", 1), symbol("c", 2)]),
        ))
    });
    let path = f.write("a.rs", "a\nb\nc\n");
    let outline = f.manager.document_symbols(&path).await.unwrap();
    assert_eq!(outline.items.len(), 2);
    assert_eq!(outline.total, 3);
    assert!(outline.is_truncated());
    assert_eq!(outline.items[1].location.path, path, "flat symbols belong to the queried file");
    assert_eq!(outline.items[0].container, None);
}

#[tokio::test]
async fn workspace_symbols_query_running_servers() {
    let f = fixture_with(ALL, fast(), |id, _| {
        let id = id.to_owned();
        Ok(linting().on("workspace/symbol", move |params, _| {
            let name = format!("{}_{}", params["query"].as_str().unwrap(), id.replace('-', "_"));
            if id == "gopls" {
                // The lazy 3.17 shape: no range until resolved.
                return Reply::Result(json!([{ "name": name, "kind": 12, "location": { "uri": "file:///gopath/lazy.go" } }]));
            }
            Reply::Result(json!([{
                "name": name, "kind": 5, "containerName": "app",
                "location": { "uri": "file:///elsewhere/lib.rs", "range": range((2, 4), (2, 9)) },
            }]))
        }))
    });
    // Nothing is running yet and no hint was given.
    let error = f.manager.workspace_symbols("Thing", None).await.unwrap_err();
    assert!(error.to_string().contains("pass the path of a source file"), "{error}");

    let rust = f.write("a.rs", "");
    let go = f.write("b.go", "");
    let symbols = f.manager.workspace_symbols("Thing", Some(&rust)).await.unwrap();
    assert_eq!(symbols.items.len(), 1);
    assert_eq!(symbols.items[0].name, "Thing_rust_analyzer");
    assert_eq!(symbols.items[0].kind, "class");
    assert_eq!(symbols.items[0].container.as_deref(), Some("app"));
    assert_eq!(symbols.items[0].location.start, FilePosition::new(3, 5));

    // Once a second server runs, both answer.
    f.manager.touch_file(&go).await.unwrap();
    let symbols = f.manager.workspace_symbols("Thing", None).await.unwrap();
    let names: Vec<&str> = symbols.items.iter().map(|symbol| symbol.name.as_str()).collect();
    assert_eq!(names, ["Thing_gopls", "Thing_rust_analyzer"]);
    assert_eq!(symbols.items[0].location.start, FilePosition::new(1, 1));
    assert_eq!(symbols.items[0].location.path, Path::new("/gopath/lazy.go"));
}

#[tokio::test]
async fn rename_is_previewed_without_touching_disk() {
    let f = fixture_with(ALL, fast(), |_, _| Ok(FakeServer::new()));
    let main_text = "fn old() {}\nfn main() { old(); /* 😀 */ old(); }\n";
    let main = f.write("src/main.rs", main_text);
    let other = f.write("src/other.rs", "use crate::old;\n");
    let (main_uri, other_uri) = (f.uri("src/main.rs"), f.uri("src/other.rs"));
    let renamed_uri = f.uri("src/new_name.rs");

    // Re-create the manager with a server that knows the file URIs.
    let edit = json!({
        "changes": { main_uri.as_str(): [
            // Deliberately out of order; the emoji shifts the last edit by one unit.
            { "range": range((1, 28), (1, 31)), "newText": "new" },
            { "range": range((0, 3), (0, 6)), "newText": "new" },
            { "range": range((1, 12), (1, 15)), "newText": "new" },
        ] },
        "documentChanges": [
            { "textDocument": { "uri": other_uri, "version": null }, "edits": [
                { "range": range((0, 11), (0, 14)), "newText": "new", "annotationId": "a" },
            ] },
            { "kind": "rename", "oldUri": other_uri, "newUri": renamed_uri },
            { "kind": "create", "uri": renamed_uri },
            { "kind": "delete", "uri": "file:///outside/x.rs" },
        ],
    });
    let launcher = FakeLauncher::new(move |_, _| {
        Ok(FakeServer::new().reply("textDocument/rename", edit.clone()))
    });
    let manager = LspManager::with_parts(
        &f.root,
        ServerRegistry::builtin(),
        Arc::new(Installed(ALL.to_vec())),
        launcher,
        fast(),
    )
    .unwrap();

    let preview = manager.rename(&main, FilePosition::new(1, 4), "new").await.unwrap();
    assert_eq!(preview.edit_count(), 4);
    assert!(!preview.truncated);
    assert_eq!(preview.files[0].path, main);
    let spans: Vec<(u32, u32, u32, Option<&str>)> = preview.files[0]
        .edits
        .iter()
        .map(|e| (e.start.line, e.start.column, e.end.column, e.old_text.as_deref()))
        .collect();
    assert_eq!(spans, [(1, 4, 7, Some("old")), (2, 13, 16, Some("old")), (2, 28, 31, Some("old"))]);
    assert_eq!(preview.files[1].path, other);
    assert_eq!(preview.files[1].edits[0].new_text, "new");
    assert_eq!(
        preview.resource_operations,
        [
            "rename src/other.rs -> src/new_name.rs",
            "create src/new_name.rs",
            "delete /outside/x.rs"
        ]
    );
    // Previewing changed nothing.
    assert_eq!(fs::read_to_string(&main).unwrap(), main_text);
    assert!(other.exists());
    drop(f);
}

#[tokio::test]
async fn rename_previews_are_bounded_and_null_means_no_edits() {
    let options = ManagerOptions { max_results: 2, ..fast() };
    let f = fixture_with(ALL, options, |_, launched| {
        Ok(if launched == 0 {
            FakeServer::new().on("textDocument/rename", |params, _| {
                let uri = params["textDocument"]["uri"].as_str().unwrap().to_owned();
                let edits: Vec<Value> = (0..5)
                    .map(|line| json!({ "range": range((line, 0), (line, 1)), "newText": "y" }))
                    .collect();
                if params["newName"] == "nothing" {
                    return Reply::Result(Value::Null);
                }
                Reply::Result(json!({ "changes": { uri: edits } }))
            })
        } else {
            FakeServer::new()
        })
    });
    let path = f.write("a.rs", "x\nx\nx\nx\nx\n");
    let preview = f.manager.rename(&path, FilePosition::new(1, 1), "y").await.unwrap();
    assert_eq!(preview.edit_count(), 2);
    assert!(preview.truncated);

    let nothing = f.manager.rename(&path, FilePosition::new(1, 1), "nothing").await.unwrap();
    assert_eq!(nothing, crate::RenamePreview::default());
}

#[tokio::test]
async fn code_actions_carry_the_overlapping_diagnostics() {
    let f = fixture_with(ALL, fast(), |_, _| {
        Ok(linting().reply(
            "textDocument/codeAction",
            json!([
                { "title": "Remove unused", "kind": "quickfix", "isPreferred": true },
                { "title": "Extract function", "kind": "refactor.extract" },
                { "title": "Format", "command": "fmt" },
            ]),
        ))
    });
    let path = f.write("a.rs", "let a = ERR_one;\nlet b = 2;\nlet c = ERR_three;\n");
    f.manager.touch_file(&path).await.unwrap();

    let actions = f
        .manager
        .code_actions(&path, FilePosition::new(1, 1), FilePosition::new(1, 17))
        .await
        .unwrap();
    let titles: Vec<(&str, Option<&str>, bool)> =
        actions.iter().map(|a| (a.title.as_str(), a.kind.as_deref(), a.preferred)).collect();
    assert_eq!(
        titles,
        [
            ("Remove unused", Some("quickfix"), true),
            ("Extract function", Some("refactor.extract"), false),
            ("Format", None, false)
        ]
    );
    let request = f.launcher.peer("rust-analyzer").wait_for("textDocument/codeAction").await;
    assert_eq!(request["params"]["range"], range((0, 0), (0, 16)));
    let context = request["params"]["context"]["diagnostics"].as_array().unwrap();
    assert_eq!(context.len(), 1, "only the diagnostic on line 1 overlaps");
    assert_eq!(context[0]["message"], "problem ERR_one");
}

// ----------------------------------------------------------- edit hook

#[tokio::test]
async fn after_an_edit_only_new_errors_are_reported() {
    let f = fixture();
    let path = f.write("src/lib.rs", "let a = ERR_old;\nlet w = WARN_ignored;\n");
    // The runtime (or an earlier read) established a baseline.
    f.manager.touch_file(&path).await.unwrap();

    // The edit pushes the old error down a line and adds a new one.
    f.write("src/lib.rs", "// comment\nlet a = ERR_old;\nlet b = ERR_new;\nlet w = WARN_added;\n");
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        summary,
        "LSP diagnostics: 1 new error after editing src/lib.rs\n\
         src/lib.rs:3:9 error [fake E1] problem ERR_new"
    );

    // Nothing changed since: nothing to say.
    assert_eq!(f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await, None);
    // Fixing everything is silent too.
    f.write("src/lib.rs", "let fine = 1;\n");
    assert_eq!(f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await, None);
}

#[tokio::test]
async fn the_first_check_of_a_file_lists_its_errors_with_a_caveat() {
    let f = fixture();
    let path = f.write("src/lib.rs", "ERR_a\nERR_b\n");
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        summary,
        "LSP diagnostics: 2 errors after editing src/lib.rs (first check of this file; some may \
         predate the edit)\n\
         src/lib.rs:1:1 error [fake E1] problem ERR_a\n\
         src/lib.rs:2:1 error [fake E1] problem ERR_b"
    );
}

#[tokio::test]
async fn duplicate_errors_are_counted_not_collapsed() {
    let f = fixture();
    let path = f.write("a.rs", "ERR_same\n");
    f.manager.touch_file(&path).await.unwrap();
    // A second occurrence of an identical message is still a new error.
    f.write("a.rs", "ERR_same\nfn x() {}\nERR_same\n");
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await.unwrap();
    assert!(summary.starts_with("LSP diagnostics: 1 new error after editing a.rs\n"), "{summary}");
    assert_eq!(summary.lines().count(), 2);
}

#[tokio::test]
async fn new_errors_in_other_files_are_included_after_the_edited_file() {
    let f = fixture_with(ALL, fast(), |_, _| {
        Ok(FakeServer::new().on("textDocument/didOpen", |_, _| Reply::Deferred))
    });
    let lib = f.write("src/lib.rs", "pub fn api() {}\n");
    f.write("src/caller.rs", "api();\n");
    f.manager.touch_file_with_timeout(&lib, Duration::from_millis(50)).await.unwrap();
    let peer = f.launcher.peer("rust-analyzer");
    let pre_existing =
        json!([{ "range": range((9, 0), (9, 1)), "severity": 1, "message": "already broken" }]);
    peer.publish(&f.uri("src/legacy.rs"), None, pre_existing.clone());
    peer.publish(&f.uri("src/lib.rs"), Some(1), json!([]));
    f.manager.touch_file(&lib).await.unwrap();

    // Removing the function breaks its caller; the server reports both files.
    f.write("src/lib.rs", "\n");
    let hook = {
        let (manager, lib) = (f.manager.clone(), lib.clone());
        tokio::spawn(
            async move { manager.diagnostics_after_edit(&lib, Duration::from_secs(5)).await },
        )
    };
    peer.wait_for("textDocument/didChange").await;
    peer.publish(
        &f.uri("src/caller.rs"),
        None,
        json!([{ "range": range((0, 0), (0, 3)), "severity": 1, "source": "rustc", "code": "E0425", "message": "cannot find function `api`" }]),
    );
    peer.publish(&f.uri("src/legacy.rs"), None, pre_existing);
    peer.publish(
        &f.uri("src/lib.rs"),
        Some(2),
        json!([{ "range": range((0, 0), (0, 0)), "severity": 1, "message": "empty crate" }]),
    );

    let summary = hook.await.unwrap().unwrap();
    assert_eq!(
        summary,
        "LSP diagnostics: 2 new errors after editing src/lib.rs\n\
         src/lib.rs:1:1 error empty crate\n\
         src/caller.rs:1:1 error [rustc E0425] cannot find function `api`"
    );
}

#[tokio::test]
async fn the_summary_is_bounded_in_lines_and_bytes() {
    let source: String = (0..50).map(|n| format!("ERR_number_{n:02}\n")).collect();

    let options = ManagerOptions { max_summary_lines: 3, ..fast() };
    let f = fixture_with(ALL, options, |_, _| Ok(linting()));
    let path = f.write("a.rs", &source);
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await.unwrap();
    let lines: Vec<&str> = summary.lines().collect();
    assert_eq!(lines.len(), 5, "{summary}");
    assert!(lines[0].starts_with("LSP diagnostics: 50 errors"));
    assert_eq!(lines[3], "a.rs:3:1 error [fake E1] problem ERR_number_02");
    assert_eq!(lines[4], "… and 47 more");

    let options = ManagerOptions { max_summary_bytes: 400, ..fast() };
    let f = fixture_with(ALL, options, |_, _| Ok(linting()));
    let path = f.write("a.rs", &source);
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_secs(5)).await.unwrap();
    assert!(summary.len() <= 400, "{} bytes", summary.len());
    assert!(summary.lines().last().unwrap().starts_with("… and "));
    assert!(summary.lines().count() > 3);
}

#[tokio::test]
async fn the_hook_is_silent_whenever_it_cannot_help() {
    let options = ManagerOptions { max_file_bytes: 64, ..fast() };
    let f = fixture_with(&["ruff"], options, |_, _| {
        Ok(FakeServer::new().on("textDocument/didOpen", |_, _| Reply::Crash))
    });
    let wait = Duration::from_millis(200);
    // No server for the file type, outside the workspace, missing, too big,
    // not installed, and a server that dies on open.
    assert_eq!(f.manager.diagnostics_after_edit(&f.write("notes.md", "ERR_x"), wait).await, None);
    assert_eq!(f.manager.diagnostics_after_edit(Path::new("/etc/hosts.rs"), wait).await, None);
    assert_eq!(f.manager.diagnostics_after_edit(Path::new("missing.py"), wait).await, None);
    assert_eq!(
        f.manager.diagnostics_after_edit(&f.write("big.py", &"x".repeat(65)), wait).await,
        None
    );
    assert_eq!(f.manager.diagnostics_after_edit(&f.write("a.rs", "ERR_x"), wait).await, None);
    assert_eq!(f.manager.diagnostics_after_edit(&f.write("a.py", "ERR_x"), wait).await, None);
}

#[tokio::test]
async fn the_hook_respects_its_timeout() {
    let f = fixture_with(ALL, fast(), |_, _| Ok(FakeServer::new()));
    let path = f.write("a.rs", "ERR_never_reported");
    let started = std::time::Instant::now();
    let summary = f.manager.diagnostics_after_edit(&path, Duration::from_millis(60)).await;
    assert_eq!(summary, None);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(60) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
}
