use std::path::PathBuf;

use lsp_types::{HoverContents, SymbolKind};
use serde_json::{Value, json};
use tokio::io::duplex;

use super::*;
use crate::test_support::{FakeServer, Peer, Reply, full_capabilities, test_options};

fn workspace() -> PathBuf {
    std::env::temp_dir().join("harness-lsp-test-workspace")
}

fn document_uri() -> Url {
    Url::from_file_path(workspace().join("main.rs")).unwrap()
}

fn token() -> CancellationToken {
    CancellationToken::new()
}

async fn initialized(server: FakeServer) -> (LspClient, Peer) {
    initialized_with(server, test_options()).await
}

async fn initialized_with(server: FakeServer, options: ClientOptions) -> (LspClient, Peer) {
    let (client, peer) = server.connect(options);
    client.initialize(&workspace(), token()).await.unwrap();
    (client, peer)
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 },
    })
}

fn diagnostic(message: &str) -> Value {
    json!({ "range": range((0, 0), (0, 1)), "severity": 1, "message": message })
}

fn messages(diagnostics: &[Diagnostic]) -> Vec<&str> {
    diagnostics.iter().map(|diagnostic| diagnostic.message.as_str()).collect()
}

// ---------------------------------------------------------------- lifecycle

#[tokio::test]
async fn handshake_announces_workspace_capabilities_and_options() {
    let (client, peer) = FakeServer::new().connect(test_options());
    let result = client
        .initialize_with(
            &workspace(),
            InitializeConfig {
                initialization_options: Some(json!({ "check": { "command": "clippy" } })),
                settings: Some(json!({ "rust": { "lens": false } })),
            },
            token(),
        )
        .await
        .unwrap();
    assert!(result.capabilities.hover_provider.is_some());

    let initialize = peer.wait_for("initialize").await;
    let params = &initialize["params"];
    let root_uri = Url::from_directory_path(workspace()).unwrap();
    assert_eq!(params["rootUri"], root_uri.as_str());
    assert_eq!(
        params["workspaceFolders"],
        json!([{ "uri": root_uri, "name": "harness-lsp-test-workspace" }])
    );
    assert_eq!(params["processId"], std::process::id());
    assert_eq!(params["clientInfo"]["name"], "harness-lsp");
    assert_eq!(params["initializationOptions"], json!({ "check": { "command": "clippy" } }));
    let capabilities = &params["capabilities"];
    assert_eq!(capabilities["general"]["positionEncodings"], json!(["utf-8", "utf-32", "utf-16"]));
    assert_eq!(capabilities["textDocument"]["publishDiagnostics"]["versionSupport"], true);
    assert_eq!(capabilities["workspace"]["configuration"], true);
    assert_eq!(capabilities["workspace"]["applyEdit"], false);
    // The typed protocol structs must accept what we send.
    serde_json::from_value::<lsp_types::InitializeParams>(params.clone()).unwrap();

    let configuration = peer.wait_for("workspace/didChangeConfiguration").await;
    assert_eq!(configuration["params"]["settings"], json!({ "rust": { "lens": false } }));
    assert_eq!(peer.methods(), ["initialize", "initialized", "workspace/didChangeConfiguration"]);

    client.shutdown().await.unwrap();
    peer.stopped().await;
    assert_eq!(peer.methods()[3..], ["shutdown", "exit"]);
    assert!(client.is_closed());
    // Shutting down twice is harmless.
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn initialize_may_only_run_once_and_rejects_relative_roots() {
    let (client, _peer) = FakeServer::new().connect(test_options());
    assert!(matches!(
        client.initialize(Path::new("relative/root"), token()).await,
        Err(LspError::InvalidWorkspaceRoot(_))
    ));
    client.initialize(&workspace(), token()).await.unwrap();
    assert!(matches!(
        client.initialize(&workspace(), token()).await,
        Err(LspError::InvalidState(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn initialize_times_out_against_a_silent_server() {
    let mut options = test_options();
    options.initialize_timeout = Duration::from_millis(250);
    let (client, peer) =
        FakeServer::new().on("initialize", |_, _| Reply::Deferred).connect(options);

    let started = Instant::now();
    let error = client.initialize(&workspace(), token()).await.unwrap_err();
    assert!(matches!(error, LspError::Timeout { ref method, .. } if method == "initialize"));
    assert_eq!(started.elapsed(), Duration::from_millis(250));
    assert_eq!(peer.wait_for("$/cancelRequest").await["params"]["id"], 1);

    // A failed handshake leaves the client unusable rather than half-open.
    assert!(matches!(
        client.hover(&document_uri(), Position::new(0, 0), token()).await,
        Err(LspError::InvalidState(_))
    ));
    client.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_on_a_server_that_ignores_it() {
    let mut options = test_options();
    options.shutdown_timeout = Duration::from_millis(100);
    let (client, peer) =
        initialized_with(FakeServer::new().on("shutdown", |_, _| Reply::Deferred), options).await;

    let error = client.shutdown().await.unwrap_err();
    assert!(matches!(error, LspError::Timeout { ref method, .. } if method == "shutdown"));
    assert!(client.is_closed());
    assert!(!peer.methods().contains(&"exit".to_owned()));
}

#[tokio::test]
async fn requests_before_initialization_are_rejected() {
    let (client, peer) = FakeServer::new().connect(test_options());
    let uri = document_uri();
    assert!(matches!(
        client.definition(&uri, Position::new(0, 0), token()).await,
        Err(LspError::NotInitialized)
    ));
    assert!(matches!(client.did_open(&uri, "rust", "").await, Err(LspError::NotInitialized)));
    assert_eq!(client.position_encoding(), PositionEncoding::Utf16);
    assert!(!client.supports("hoverProvider"));
    assert!(peer.received().is_empty());
    // Shutting down a never-initialized client just tears it down.
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn negotiates_the_position_encoding_the_server_selects() {
    for (selected, expected) in [
        (Some("utf-8"), PositionEncoding::Utf8),
        (Some("utf-32"), PositionEncoding::Utf32),
        (Some("utf-16"), PositionEncoding::Utf16),
        (None, PositionEncoding::Utf16),
    ] {
        let mut server = FakeServer::new();
        if let Some(selected) = selected {
            server = server.capability("positionEncoding", json!(selected));
        }
        let (client, _peer) = initialized(server).await;
        assert_eq!(client.position_encoding(), expected, "{selected:?}");
    }
}

#[tokio::test]
async fn tolerates_capabilities_newer_than_the_protocol_types() {
    let server = FakeServer::new()
        .capability("hoverProvider", json!({ "futureOption": [1, 2, 3] }))
        .capability("textDocumentSync", json!({ "openClose": "yes-please" }))
        .capability("someFutureProvider", json!({ "nested": true }));
    let (client, _peer) = initialized(server).await;
    assert!(client.supports("hoverProvider"));
    assert!(client.supports("someFutureProvider"));
    assert!(!client.supports("callHierarchyProvider"));
}

// ---------------------------------------------------------- document sync

#[tokio::test]
async fn documents_are_versioned_across_open_change_save_and_close() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let uri = document_uri();

    assert!(matches!(client.did_change(&uri, "x").await, Err(LspError::DocumentNotOpen(_))));
    assert!(matches!(client.did_save(&uri).await, Err(LspError::DocumentNotOpen(_))));
    assert_eq!(client.document_version(&uri), None);

    let opened = client.did_open(&uri, "rust", "fn main() {}").await.unwrap();
    assert_eq!(opened, DocumentSync { version: 1, changed: true });
    let changed = client.did_change(&uri, "fn main() { }").await.unwrap();
    assert_eq!(changed, DocumentSync { version: 2, changed: true });
    // Identical text is not a change and sends nothing.
    let same = client.did_change(&uri, "fn main() { }").await.unwrap();
    assert_eq!(same, DocumentSync { version: 2, changed: false });
    // Re-opening an open document behaves as a change.
    let reopened = client.did_open(&uri, "rust", "fn main() {  }").await.unwrap();
    assert_eq!(reopened, DocumentSync { version: 3, changed: true });
    assert_eq!(client.document_version(&uri), Some(3));
    assert_eq!(client.document_text(&uri).as_deref(), Some("fn main() {  }"));

    client.did_save(&uri).await.unwrap();
    client.did_close(&uri).await.unwrap();
    client.did_close(&uri).await.unwrap(); // already closed: no-op
    assert_eq!(client.document_version(&uri), None);
    // A closed document starts again from version 1.
    assert_eq!(client.did_open(&uri, "rust", "").await.unwrap().version, 1);

    let close = peer.wait_for("textDocument/didClose").await;
    assert_eq!(close["params"]["textDocument"]["uri"], uri.as_str());
    peer.wait_for_nth("textDocument/didOpen", 1).await;

    let opens = peer.all("textDocument/didOpen");
    assert_eq!(
        opens[0]["params"]["textDocument"],
        json!({ "uri": uri, "languageId": "rust", "version": 1, "text": "fn main() {}" })
    );
    let changes = peer.all("textDocument/didChange");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["params"]["textDocument"], json!({ "uri": uri, "version": 2 }));
    assert_eq!(changes[0]["params"]["contentChanges"], json!([{ "text": "fn main() { }" }]));
    assert_eq!(changes[1]["params"]["textDocument"]["version"], 3);
    let saves = peer.all("textDocument/didSave");
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["params"], json!({ "textDocument": { "uri": uri } }));
    assert_eq!(peer.all("textDocument/didClose").len(), 1);
}

#[tokio::test]
async fn document_sync_honours_server_capabilities() {
    let uri = document_uri();

    // No sync capability at all: versions are tracked, nothing is sent.
    let silent = FakeServer::new().capabilities(json!({ "hoverProvider": true }));
    let (client, peer) = initialized(silent).await;
    assert_eq!(client.did_open(&uri, "rust", "a").await.unwrap().version, 1);
    assert_eq!(client.did_change(&uri, "b").await.unwrap().version, 2);
    client.did_save(&uri).await.unwrap();
    client.did_close(&uri).await.unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(peer.methods(), ["initialize", "initialized", "shutdown", "exit"]);

    // Open/close without change or save support.
    let open_only = FakeServer::new().capability("textDocumentSync", json!({ "openClose": true }));
    let (client, peer) = initialized(open_only).await;
    client.did_open(&uri, "rust", "a").await.unwrap();
    client.did_change(&uri, "b").await.unwrap();
    client.did_save(&uri).await.unwrap();
    client.did_close(&uri).await.unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(
        peer.methods()[2..],
        ["textDocument/didOpen", "textDocument/didClose", "shutdown", "exit"]
    );

    // The legacy numeric form (2 = incremental) implies open/close and save;
    // a full-document change is still valid for an incremental server.
    let legacy = FakeServer::new().capability("textDocumentSync", json!(2));
    let (client, peer) = initialized(legacy).await;
    client.did_open(&uri, "rust", "a").await.unwrap();
    client.did_change(&uri, "b").await.unwrap();
    client.did_save(&uri).await.unwrap();
    let save = peer.wait_for("textDocument/didSave").await;
    assert!(save["params"].get("text").is_none());
    let change = peer.wait_for("textDocument/didChange").await;
    assert_eq!(change["params"]["contentChanges"], json!([{ "text": "b" }]));

    // `save.includeText` puts the document text in didSave.
    let with_text = FakeServer::new().capability(
        "textDocumentSync",
        json!({ "openClose": true, "change": 1, "save": { "includeText": true } }),
    );
    let (client, peer) = initialized(with_text).await;
    client.did_open(&uri, "rust", "saved text").await.unwrap();
    client.did_save(&uri).await.unwrap();
    assert_eq!(peer.wait_for("textDocument/didSave").await["params"]["text"], "saved text");
}

#[tokio::test]
async fn least_recently_used_documents_are_closed_at_the_open_limit() {
    let mut options = test_options();
    options.max_open_documents = 2;
    let (client, peer) = initialized_with(FakeServer::new(), options).await;
    let uri = |name: &str| Url::from_file_path(workspace().join(name)).unwrap();

    client.did_open(&uri("a.rs"), "rust", "a").await.unwrap();
    client.did_open(&uri("b.rs"), "rust", "b").await.unwrap();
    // Touch `a` so that `b` becomes the eviction candidate.
    client.did_change(&uri("a.rs"), "a").await.unwrap();
    client.did_open(&uri("c.rs"), "rust", "c").await.unwrap();

    let close = peer.wait_for("textDocument/didClose").await;
    assert_eq!(close["params"]["textDocument"]["uri"], uri("b.rs").as_str());
    assert_eq!(client.document_version(&uri("a.rs")), Some(1));
    assert_eq!(client.document_version(&uri("b.rs")), None);
    assert_eq!(client.document_version(&uri("c.rs")), Some(1));
}

// ------------------------------------------------------------ diagnostics

#[tokio::test(start_paused = true)]
async fn diagnostics_settle_after_the_last_publication() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let client = Arc::new(client);
    let uri = document_uri();
    let version = client.did_open(&uri, "rust", "fn main() {}").await.unwrap().version;

    let waiter = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move {
            let started = Instant::now();
            let diagnostics = client
                .wait_for_diagnostics(
                    &uri,
                    version,
                    Duration::from_millis(100),
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
            (diagnostics, started.elapsed())
        })
    };

    // Syntax pass first (clean), semantic pass 60ms later (one error). The
    // second publication lands inside the debounce window and must win.
    tokio::time::sleep(Duration::from_millis(40)).await;
    peer.publish(uri.as_str(), Some(1), json!([]));
    tokio::time::sleep(Duration::from_millis(60)).await;
    peer.publish(uri.as_str(), Some(1), json!([diagnostic("mismatched types")]));

    let (diagnostics, elapsed) = waiter.await.unwrap();
    assert_eq!(messages(&diagnostics), ["mismatched types"]);
    assert!(elapsed >= Duration::from_millis(200), "returned before settling: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(400), "{elapsed:?}");
    assert_eq!(messages(&client.merged_diagnostics(&uri)), ["mismatched types"]);
    assert_eq!(client.diagnostic_uris(), [uri]);
}

#[tokio::test(start_paused = true)]
async fn diagnostics_for_an_older_version_do_not_satisfy_a_wait() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let client = Arc::new(client);
    let uri = document_uri();
    client.did_open(&uri, "rust", "v1").await.unwrap();
    let version = client.did_change(&uri, "v2").await.unwrap().version;
    assert_eq!(version, 2);

    let waiter = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move {
            client
                .wait_for_diagnostics(&uri, 2, Duration::from_millis(10), Duration::from_secs(5))
                .await
        })
    };
    peer.publish(uri.as_str(), Some(1), json!([diagnostic("stale")]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!waiter.is_finished(), "a version-1 publication satisfied a version-2 wait");

    // A newer version than requested is acceptable.
    peer.publish(uri.as_str(), Some(3), json!([diagnostic("fresh")]));
    assert_eq!(messages(&waiter.await.unwrap().unwrap()), ["fresh"]);
}

#[tokio::test(start_paused = true)]
async fn unversioned_diagnostics_count_only_when_published_after_the_sync() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let client = Arc::new(client);
    let uri = document_uri();
    client.did_open(&uri, "rust", "v1").await.unwrap();
    peer.publish(uri.as_str(), None, json!([diagnostic("about v1")]));
    let mut events = client.subscribe_diagnostics();
    assert_eq!(events.recv().await.unwrap().diagnostics[0].message, "about v1");

    // Already published for the current version: resolves from the cache.
    let cached =
        client.wait_for_diagnostics(&uri, 1, Duration::ZERO, Duration::from_secs(1)).await.unwrap();
    assert_eq!(messages(&cached), ["about v1"]);

    // After a change the cached, unversioned result is stale.
    client.did_change(&uri, "v2").await.unwrap();
    let error = client
        .wait_for_diagnostics(&uri, 2, Duration::ZERO, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LspError::Timeout { ref method, .. } if method == "textDocument/publishDiagnostics"
    ));

    peer.publish(uri.as_str(), None, json!([]));
    let fresh =
        client.wait_for_diagnostics(&uri, 2, Duration::ZERO, Duration::from_secs(1)).await.unwrap();
    assert!(fresh.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_wait_that_expires_while_debouncing_returns_what_arrived() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let uri = document_uri();
    client.did_open(&uri, "rust", "v1").await.unwrap();
    peer.publish(uri.as_str(), Some(1), json!([diagnostic("partial")]));

    let started = Instant::now();
    let diagnostics = client
        .wait_for_diagnostics(&uri, 1, Duration::from_secs(60), Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(messages(&diagnostics), ["partial"]);
    assert_eq!(started.elapsed(), Duration::from_millis(300));
}

#[tokio::test]
async fn each_synced_version_gets_its_own_diagnostics() {
    let server = FakeServer::new().diagnose(|text| {
        if text.contains("bug") { json!([diagnostic("found a bug")]) } else { json!([]) }
    });
    let (client, _peer) = initialized(server).await;
    let uri = document_uri();
    let wait = |version| {
        client.wait_for_diagnostics(&uri, version, Duration::from_millis(5), Duration::from_secs(5))
    };

    let opened = client.did_open(&uri, "rust", "let bug = 1;").await.unwrap();
    assert_eq!(messages(&wait(opened.version).await.unwrap()), ["found a bug"]);
    let fixed = client.did_change(&uri, "let fine = 1;").await.unwrap();
    assert!(wait(fixed.version).await.unwrap().is_empty());
    assert_eq!(client.diagnostics(&uri).unwrap().version, Some(2));
}

fn progress(token: Value, kind: &str) -> Value {
    json!({ "token": token, "value": { "kind": kind, "title": "cargo check" } })
}

#[tokio::test(start_paused = true)]
async fn a_busy_server_is_not_settled_until_its_work_ends() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let client = Arc::new(client);
    let uri = document_uri();
    client.did_open(&uri, "rust", "fn main() {}").await.unwrap();
    assert!(!client.is_busy());

    // Fast syntax pass says "clean", but a checker run has just begun.
    peer.publish(uri.as_str(), Some(1), json!([]));
    peer.notify("$/progress", progress(json!("flycheck"), "begin"));
    let waiter = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move {
            let started = Instant::now();
            let diagnostics = client
                .wait_for_diagnostics(&uri, 1, Duration::from_millis(50), Duration::from_secs(30))
                .await
                .unwrap();
            (diagnostics, started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!waiter.is_finished(), "returned while the server was still checking");
    assert!(client.is_busy());

    // Progress reports are not begin/end and change nothing.
    peer.notify("$/progress", progress(json!("flycheck"), "report"));
    peer.publish(uri.as_str(), Some(1), json!([diagnostic("mismatched types")]));
    peer.notify("$/progress", progress(json!("flycheck"), "end"));

    let (diagnostics, elapsed) = waiter.await.unwrap();
    assert_eq!(messages(&diagnostics), ["mismatched types"]);
    assert!(elapsed >= Duration::from_millis(2050), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    assert!(!client.is_busy());
}

#[tokio::test(start_paused = true)]
async fn a_server_that_stays_busy_cannot_hold_a_wait_past_its_timeout() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let uri = document_uri();
    client.did_open(&uri, "rust", "x").await.unwrap();
    peer.notify("$/progress", progress(json!(7), "begin"));
    peer.publish(uri.as_str(), Some(1), json!([diagnostic("so far")]));

    let started = Instant::now();
    let diagnostics = client
        .wait_for_diagnostics(&uri, 1, Duration::from_millis(10), Duration::from_millis(400))
        .await
        .unwrap();
    assert_eq!(messages(&diagnostics), ["so far"]);
    assert_eq!(started.elapsed(), Duration::from_millis(400));
}

#[tokio::test(start_paused = true)]
async fn waiting_for_idle_tracks_progress_tokens_and_quiet_time() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let client = Arc::new(client);
    let quiet = Duration::from_millis(100);

    // Nothing going on: returns after the quiet period, not the timeout.
    let started = Instant::now();
    client.wait_until_idle(quiet, Duration::from_secs(10)).await;
    assert_eq!(started.elapsed(), quiet);

    // Two overlapping tasks (string and numeric tokens); an end for a token
    // that never began is ignored.
    peer.notify("$/progress", progress(json!("index"), "begin"));
    peer.notify("$/progress", progress(json!(3), "begin"));
    peer.notify("$/progress", progress(json!("unknown"), "end"));
    let waiter = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            let started = Instant::now();
            client.wait_until_idle(quiet, Duration::from_secs(60)).await;
            started.elapsed()
        })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    peer.notify("$/progress", progress(json!("index"), "end"));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!waiter.is_finished(), "one task is still running");
    peer.notify("$/progress", progress(json!(3), "end"));
    let elapsed = waiter.await.unwrap();
    assert!(
        elapsed >= Duration::from_millis(2100) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );

    // A task that never ends is bounded by the timeout.
    peer.notify("$/progress", progress(json!("stuck"), "begin"));
    let started = Instant::now();
    client.wait_until_idle(quiet, Duration::from_millis(700)).await;
    assert_eq!(started.elapsed(), Duration::from_millis(700));
    assert!(client.is_busy());
}

#[tokio::test]
async fn a_wait_fails_promptly_when_the_server_dies() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let uri = document_uri();
    client.did_open(&uri, "rust", "v1").await.unwrap();
    peer.crash();
    let error = client
        .wait_for_diagnostics(&uri, 1, Duration::from_millis(10), Duration::from_secs(30))
        .await
        .unwrap_err();
    assert!(matches!(error, LspError::Transport(_)), "{error}");
}

#[tokio::test]
async fn malformed_diagnostics_are_ignored_without_killing_the_connection() {
    let (client, peer) = initialized(FakeServer::new()).await;
    let uri = document_uri();
    peer.notify("textDocument/publishDiagnostics", json!({ "uri": 42 }));
    peer.notify("window/logMessage", json!({ "type": 3, "message": "hello" }));
    peer.notify("$/progress", json!({ "value": { "kind": "begin" } }));
    peer.publish(uri.as_str(), None, json!([diagnostic("still works")]));
    let diagnostics =
        client.wait_for_diagnostics(&uri, 1, Duration::ZERO, Duration::from_secs(5)).await.unwrap();
    assert_eq!(messages(&diagnostics), ["still works"]);
    assert!(!client.is_closed());
}

#[tokio::test]
async fn pull_diagnostics_handles_full_unchanged_and_related_reports() {
    let uri = document_uri();
    let related = Url::from_file_path(workspace().join("other.rs")).unwrap();
    let related_for_server = related.clone();
    let server = FakeServer::new()
        .capability("diagnosticProvider", json!({ "identifier": "fake", "interFileDependencies": true }))
        .on("textDocument/diagnostic", move |params, _| {
            if params["previousResultId"] == "r1" {
                return Reply::Result(json!({ "kind": "unchanged", "resultId": "r1" }));
            }
            Reply::Result(json!({
                "kind": "full",
                "resultId": "r1",
                "items": [diagnostic("pulled")],
                "relatedDocuments": {
                    related_for_server.as_str(): { "kind": "full", "items": [diagnostic("related")] },
                },
            }))
        });
    let (client, peer) = initialized(server).await;
    assert!(client.supports_pull_diagnostics());

    let first = client.pull_diagnostics(&uri, token()).await.unwrap();
    assert_eq!(messages(&first), ["pulled"]);
    assert_eq!(messages(&client.merged_diagnostics(&related)), ["related"]);

    // The second pull sends the previous result id; "unchanged" keeps the items.
    let second = client.pull_diagnostics(&uri, token()).await.unwrap();
    assert_eq!(messages(&second), ["pulled"]);
    let requests = peer.all("textDocument/diagnostic");
    assert_eq!(
        requests[0]["params"],
        json!({ "textDocument": { "uri": uri }, "identifier": "fake" })
    );
    assert_eq!(requests[1]["params"]["previousResultId"], "r1");

    // Pushed and pulled results merge without duplicating identical entries.
    peer.publish(uri.as_str(), None, json!([diagnostic("pulled"), diagnostic("pushed")]));
    client.wait_for_diagnostics(&uri, 1, Duration::ZERO, Duration::from_secs(5)).await.unwrap();
    assert_eq!(messages(&client.merged_diagnostics(&uri)), ["pulled", "pushed"]);
    assert_eq!(client.diagnostic_uris().len(), 2);
}

#[tokio::test]
async fn pull_diagnostics_requires_the_capability_and_accepts_null() {
    let (client, peer) = initialized(FakeServer::new()).await;
    assert!(!client.supports_pull_diagnostics());
    assert!(matches!(
        client.pull_diagnostics(&document_uri(), token()).await,
        Err(LspError::Unsupported { ref method }) if method == "textDocument/diagnostic"
    ));
    assert!(peer.all("textDocument/diagnostic").is_empty());

    let server = FakeServer::new()
        .capability("diagnosticProvider", json!(true))
        .reply("textDocument/diagnostic", Value::Null);
    let (client, _peer) = initialized(server).await;
    assert!(client.pull_diagnostics(&document_uri(), token()).await.unwrap().is_empty());
}

#[test]
fn diagnostic_cache_is_bounded_per_document_and_overall() {
    let first = Url::parse("file:///first.rs").unwrap();
    let second = Url::parse("file:///second.rs").unwrap();
    let third = Url::parse("file:///third.rs").unwrap();
    let publish = |uri: &Url, count: usize, version| PublishDiagnosticsParams {
        uri: uri.clone(),
        diagnostics: vec![Diagnostic::default(); count],
        version,
    };
    let mut store = DiagnosticStore::new(2, 3);
    store.insert_pushed(publish(&first, 0, None), 1);
    store.insert_pushed(publish(&second, 0, None), 2);
    // Rewriting `first` refreshes it, so `second` is evicted by `third`.
    store.insert_pushed(publish(&first, 10, Some(2)), 3);
    store.insert_pushed(publish(&third, 0, None), 4);

    let kept = store.pushed(&first).unwrap();
    assert_eq!(kept.params.version, Some(2));
    assert_eq!(kept.params.diagnostics.len(), 3, "per-document cap not applied");
    assert_eq!(kept.seq, 3);
    assert!(store.pushed(&second).is_none());
    assert!(store.pushed(&third).is_some());

    store.insert_pulled(second.clone(), Some("id".to_owned()), vec![Diagnostic::default(); 9]);
    assert_eq!(store.pulled(&second).unwrap().items.len(), 3);
    assert_eq!(store.pulled(&second).unwrap().result_id.as_deref(), Some("id"));
    assert_eq!(store.uris(), [first, second, third]);
}

// --------------------------------------------------------------- requests

#[tokio::test]
async fn goto_requests_normalise_every_response_shape() {
    let uri = document_uri();
    let target = json!({ "uri": uri, "range": range((3, 4), (3, 9)) });
    let link = json!({
        "targetUri": uri,
        "targetRange": range((10, 0), (12, 1)),
        "targetSelectionRange": range((10, 3), (10, 8)),
    });
    let server = FakeServer::new()
        .reply("textDocument/definition", target.clone())
        .reply("textDocument/typeDefinition", json!([target, target]))
        .reply("textDocument/implementation", json!([link]));
    let (client, peer) = initialized(server).await;
    let position = Position::new(1, 2);

    let definition = client.definition(&uri, position, token()).await.unwrap();
    assert_eq!(definition.len(), 1);
    assert_eq!(definition[0].range.start, Position::new(3, 4));

    let types = client.type_definition(&uri, position, token()).await.unwrap();
    assert_eq!(types.len(), 2);

    // Location links resolve to the selection range (the name, not the body).
    let implementations = client.implementation(&uri, position, token()).await.unwrap();
    assert_eq!(implementations[0].range.start, Position::new(10, 3));

    for method in
        ["textDocument/definition", "textDocument/typeDefinition", "textDocument/implementation"]
    {
        assert_eq!(
            peer.wait_for(method).await["params"],
            json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 2 } })
        );
    }

    let empty = FakeServer::new().reply("textDocument/definition", Value::Null);
    let (client, _peer) = initialized(empty).await;
    assert!(client.definition(&uri, position, token()).await.unwrap().is_empty());
}

#[tokio::test]
async fn references_hover_and_symbols_round_trip() {
    let uri = document_uri();
    let location = json!({ "uri": uri, "range": range((0, 3), (0, 7)) });
    let server = FakeServer::new()
        .reply("textDocument/references", json!([location, location]))
        .reply(
            "textDocument/hover",
            json!({ "contents": { "kind": "markdown", "value": "```rust\nfn main()\n```" } }),
        )
        .reply(
            "textDocument/documentSymbol",
            json!([{
                "name": "Config",
                "kind": 23,
                "range": range((0, 0), (4, 1)),
                "selectionRange": range((0, 7), (0, 13)),
                "children": [{
                    "name": "port",
                    "kind": 8,
                    "range": range((1, 4), (1, 13)),
                    "selectionRange": range((1, 4), (1, 8)),
                }],
            }]),
        )
        .on("workspace/symbol", move |params, _| {
            if params["query"] == "flat" {
                Reply::Result(json!([{
                    "name": "main", "kind": 12, "location": location, "containerName": "app",
                }]))
            } else {
                // 3.17 form: a location without a range.
                Reply::Result(json!([{
                    "name": "lazy", "kind": 12, "location": { "uri": "file:///lazy.rs" },
                }]))
            }
        });
    let (client, peer) = initialized(server).await;
    let position = Position::new(0, 4);

    let references = client.references(&uri, position, true, token()).await.unwrap();
    assert_eq!(references.len(), 2);
    assert_eq!(
        peer.wait_for("textDocument/references").await["params"]["context"],
        json!({ "includeDeclaration": true })
    );
    client.references(&uri, position, false, token()).await.unwrap();
    assert_eq!(
        peer.wait_for_nth("textDocument/references", 1).await["params"]["context"],
        json!({ "includeDeclaration": false })
    );

    let hover = client.hover(&uri, position, token()).await.unwrap().unwrap();
    assert!(
        matches!(hover.contents, HoverContents::Markup(ref markup) if markup.value.contains("fn main()"))
    );

    match client.document_symbols(&uri, token()).await.unwrap().unwrap() {
        DocumentSymbolResponse::Nested(symbols) => {
            assert_eq!(symbols[0].name, "Config");
            assert_eq!(symbols[0].kind, SymbolKind::STRUCT);
            assert_eq!(symbols[0].children.as_ref().unwrap()[0].name, "port");
        }
        DocumentSymbolResponse::Flat(_) => panic!("expected a hierarchical outline"),
    }

    match client.workspace_symbols("flat", token()).await.unwrap().unwrap() {
        WorkspaceSymbolResponse::Flat(symbols) => {
            assert_eq!(symbols[0].name, "main");
            assert_eq!(symbols[0].container_name.as_deref(), Some("app"));
        }
        WorkspaceSymbolResponse::Nested(_) => panic!("expected SymbolInformation[]"),
    }
    match client.workspace_symbols("lazy", token()).await.unwrap().unwrap() {
        WorkspaceSymbolResponse::Nested(symbols) => assert_eq!(symbols[0].name, "lazy"),
        WorkspaceSymbolResponse::Flat(_) => panic!("expected WorkspaceSymbol[]"),
    }
    assert_eq!(peer.wait_for("workspace/symbol").await["params"], json!({ "query": "flat" }));
}

#[tokio::test]
async fn hover_and_symbols_accept_null_results() {
    let server = FakeServer::new()
        .reply("textDocument/hover", Value::Null)
        .reply("textDocument/documentSymbol", Value::Null)
        .reply("workspace/symbol", Value::Null)
        .reply("textDocument/references", Value::Null)
        .reply("textDocument/rename", Value::Null)
        .reply("textDocument/codeAction", Value::Null);
    let (client, _peer) = initialized(server).await;
    let uri = document_uri();
    let position = Position::new(0, 0);
    assert!(client.hover(&uri, position, token()).await.unwrap().is_none());
    assert!(client.document_symbols(&uri, token()).await.unwrap().is_none());
    assert!(client.workspace_symbols("x", token()).await.unwrap().is_none());
    assert!(client.references(&uri, position, true, token()).await.unwrap().is_empty());
    assert!(client.rename(&uri, position, "y", token()).await.unwrap().is_none());
    assert!(
        client
            .code_actions(&uri, Range::new(position, position), Vec::new(), token())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn rename_returns_an_edit_and_code_actions_are_listed() {
    let uri = document_uri();
    let server = FakeServer::new()
        .reply(
            "textDocument/rename",
            json!({ "changes": { uri.as_str(): [{ "range": range((0, 3), (0, 7)), "newText": "start" }] } }),
        )
        .reply(
            "textDocument/codeAction",
            json!([
                { "title": "Import `HashMap`", "kind": "quickfix", "isPreferred": true },
                { "title": "Run formatter", "command": "fmt.run" },
            ]),
        );
    let (client, peer) = initialized(server).await;

    let edit = client.rename(&uri, Position::new(0, 4), "start", token()).await.unwrap().unwrap();
    let edits = &edit.changes.unwrap()[&uri];
    assert_eq!(edits[0].new_text, "start");
    assert_eq!(
        peer.wait_for("textDocument/rename").await["params"],
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": 0, "character": 4 },
            "newName": "start",
        })
    );

    let selection = Range::new(Position::new(0, 0), Position::new(0, 7));
    let context: Diagnostic = serde_json::from_value(diagnostic("unresolved import")).unwrap();
    let actions = client.code_actions(&uri, selection, vec![context], token()).await.unwrap();
    let titles: Vec<&str> = actions
        .iter()
        .map(|action| match action {
            CodeActionOrCommand::CodeAction(action) => action.title.as_str(),
            CodeActionOrCommand::Command(command) => command.title.as_str(),
        })
        .collect();
    assert_eq!(titles, ["Import `HashMap`", "Run formatter"]);
    let request = peer.wait_for("textDocument/codeAction").await;
    assert_eq!(request["params"]["range"], range((0, 0), (0, 7)));
    assert_eq!(request["params"]["context"]["diagnostics"][0]["message"], "unresolved import");
}

#[tokio::test]
async fn unsupported_requests_fail_locally_without_reaching_the_server() {
    let server =
        FakeServer::new().capabilities(json!({ "textDocumentSync": 1, "hoverProvider": false }));
    let (client, peer) = initialized(server).await;
    let uri = document_uri();
    let position = Position::new(0, 0);
    let unsupported = |result: Result<(), LspError>, expected: &str| {
        assert!(
            matches!(&result, Err(LspError::Unsupported { method }) if method == expected),
            "{expected}: {result:?}"
        );
    };
    unsupported(
        client.definition(&uri, position, token()).await.map(drop),
        "textDocument/definition",
    );
    unsupported(
        client.type_definition(&uri, position, token()).await.map(drop),
        "textDocument/typeDefinition",
    );
    unsupported(
        client.implementation(&uri, position, token()).await.map(drop),
        "textDocument/implementation",
    );
    unsupported(
        client.references(&uri, position, true, token()).await.map(drop),
        "textDocument/references",
    );
    unsupported(client.hover(&uri, position, token()).await.map(drop), "textDocument/hover");
    unsupported(
        client.document_symbols(&uri, token()).await.map(drop),
        "textDocument/documentSymbol",
    );
    unsupported(client.workspace_symbols("q", token()).await.map(drop), "workspace/symbol");
    unsupported(client.rename(&uri, position, "n", token()).await.map(drop), "textDocument/rename");
    unsupported(
        client
            .code_actions(&uri, Range::new(position, position), Vec::new(), token())
            .await
            .map(drop),
        "textDocument/codeAction",
    );
    assert_eq!(peer.methods(), ["initialize", "initialized"]);
}

#[tokio::test]
async fn server_errors_and_malformed_results_are_reported() {
    let server = FakeServer::new()
        .on("textDocument/definition", |_, _| Reply::Error(-32803, "request failed"))
        .reply("textDocument/hover", json!({ "contents": 7 }));
    let (client, _peer) = initialized(server).await;
    let uri = document_uri();

    let error = client.definition(&uri, Position::new(0, 0), token()).await.unwrap_err();
    assert!(matches!(
        error,
        LspError::Server { code: -32803, ref message, .. } if message == "request failed"
    ));

    let error = client.hover(&uri, Position::new(0, 0), token()).await.unwrap_err();
    assert!(
        matches!(error, LspError::Protocol(ref message) if message.contains("textDocument/hover")),
        "{error}"
    );
    // Neither failure poisons the connection.
    assert!(!client.is_closed());
}

#[tokio::test]
async fn responses_may_arrive_in_any_order() {
    let uri = document_uri();
    let server = FakeServer::new()
        .on("textDocument/hover", |_, _| Reply::Deferred)
        .on("textDocument/definition", |_, _| Reply::Deferred);
    let (client, peer) = initialized(server).await;
    let client = Arc::new(client);

    let hover = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move { client.hover(&uri, Position::new(0, 0), token()).await })
    };
    let hover_request = peer.wait_for("textDocument/hover").await;
    let definition = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move { client.definition(&uri, Position::new(0, 0), token()).await })
    };
    let definition_request = peer.wait_for("textDocument/definition").await;

    // Answer the later request first, then a response nobody is waiting for.
    peer.respond(&definition_request["id"], json!({ "uri": uri, "range": range((7, 0), (7, 1)) }));
    let definition = definition.await.unwrap().unwrap();
    assert_eq!(definition[0].range.start.line, 7);
    assert!(!hover.is_finished());

    peer.respond(&json!(9_999), json!("unsolicited"));
    peer.respond(&hover_request["id"], json!({ "contents": "plain text" }));
    let hover = hover.await.unwrap().unwrap().unwrap();
    assert!(matches!(hover.contents, HoverContents::Scalar(_)));
    assert!(lock_unpoison(&client.shared.pending).is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancellation_timeout_and_drop_all_notify_the_server() {
    let uri = document_uri();
    let mut options = test_options();
    options.request_timeout = Duration::from_millis(30);
    let server = FakeServer::new()
        .on("textDocument/definition", |_, _| Reply::Deferred)
        .on("textDocument/references", |_, _| Reply::Deferred)
        .on("textDocument/hover", |_, _| Reply::Deferred);
    let (client, peer) = initialized_with(server, options).await;
    let client = Arc::new(client);

    // Explicit cancellation.
    let cancellation = token();
    let request = {
        let (client, uri, cancellation) = (Arc::clone(&client), uri.clone(), cancellation.clone());
        tokio::spawn(
            async move { client.definition(&uri, Position::new(0, 0), cancellation).await },
        )
    };
    let definition = peer.wait_for("textDocument/definition").await;
    cancellation.cancel();
    assert!(matches!(
        request.await.unwrap(),
        Err(LspError::Cancelled { method }) if method == "textDocument/definition"
    ));
    assert_eq!(peer.wait_for_nth("$/cancelRequest", 0).await["params"]["id"], definition["id"]);

    // An already-cancelled token never sends the request.
    let error = client.hover(&uri, Position::new(0, 0), cancellation).await.unwrap_err();
    assert!(matches!(error, LspError::Cancelled { .. }));
    assert!(peer.all("textDocument/hover").is_empty());

    // Timeout.
    let error = client.references(&uri, Position::new(0, 0), false, token()).await.unwrap_err();
    assert!(matches!(
        error,
        LspError::Timeout { method, .. } if method == "textDocument/references"
    ));
    let references = peer.wait_for("textDocument/references").await;
    assert_eq!(peer.wait_for_nth("$/cancelRequest", 1).await["params"]["id"], references["id"]);

    // The caller dropping the future (for example a tool timeout).
    let request = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move { client.hover(&uri, Position::new(0, 0), token()).await })
    };
    let hover = peer.wait_for("textDocument/hover").await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(peer.wait_for_nth("$/cancelRequest", 2).await["params"]["id"], hover["id"]);

    assert!(lock_unpoison(&client.shared.pending).is_empty());
    // A late response to an abandoned request is ignored.
    peer.respond(&hover["id"], Value::Null);
    client.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn in_flight_requests_are_bounded() {
    let mut options = test_options();
    options.max_in_flight_requests = 1;
    options.request_timeout = Duration::from_millis(100);
    let server = FakeServer::new().on("textDocument/hover", |_, _| Reply::Deferred);
    let (client, peer) = initialized_with(server, options).await;
    let client = Arc::new(client);
    let uri = document_uri();

    let first = {
        let (client, uri) = (Arc::clone(&client), uri.clone());
        tokio::spawn(async move { client.hover(&uri, Position::new(0, 0), token()).await })
    };
    peer.wait_for("textDocument/hover").await;
    // The second request cannot get a permit and times out without being sent.
    let second = client.hover(&uri, Position::new(0, 0), token()).await.unwrap_err();
    assert!(matches!(second, LspError::Timeout { .. }));
    assert!(first.await.unwrap().is_err());
    assert_eq!(peer.all("textDocument/hover").len(), 1);
}

// ------------------------------------------------ server → client requests

#[tokio::test]
async fn answers_server_requests_so_servers_do_not_stall() {
    let (client, peer) = FakeServer::new().connect(test_options());
    client
        .initialize_with(
            &workspace(),
            InitializeConfig {
                initialization_options: None,
                settings: Some(json!({
                    "python": { "analysis": { "diagnosticMode": "openFilesOnly" } },
                })),
            },
            token(),
        )
        .await
        .unwrap();

    let configuration = peer
        .request(
            "workspace/configuration",
            json!({ "items": [
                { "section": "python.analysis" },
                { "section": "python.missing" },
                { "scopeUri": "file:///x" },
                { "section": "" },
            ] }),
        )
        .await;
    assert_eq!(
        configuration["result"],
        json!([
            { "diagnosticMode": "openFilesOnly" },
            null,
            { "python": { "analysis": { "diagnosticMode": "openFilesOnly" } } },
            { "python": { "analysis": { "diagnosticMode": "openFilesOnly" } } },
        ])
    );

    for method in [
        "client/registerCapability",
        "client/unregisterCapability",
        "window/workDoneProgress/create",
        "window/showMessageRequest",
        "workspace/diagnostic/refresh",
        "workspace/semanticTokens/refresh",
    ] {
        let response = peer.request(method, json!({})).await;
        assert_eq!(response.get("result"), Some(&Value::Null), "{method}: {response}");
        assert!(response.get("error").is_none(), "{method}");
    }

    let edit = peer.request("workspace/applyEdit", json!({ "edit": { "changes": {} } })).await;
    assert_eq!(edit["result"]["applied"], false);
    assert!(edit["result"]["failureReason"].is_string());

    let folders = peer.request("workspace/workspaceFolders", Value::Null).await;
    assert_eq!(folders["result"][0]["name"], "harness-lsp-test-workspace");

    let shown = peer.request("window/showDocument", json!({ "uri": "file:///x" })).await;
    assert_eq!(shown["result"], json!({ "success": false }));

    let unknown = peer.request("custom/unknown", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert!(unknown["error"]["message"].as_str().unwrap().contains("custom/unknown"));

    // Numeric ids are echoed as numbers, string ids as strings.
    let numeric = peer.request_with_id(json!(7), "window/workDoneProgress/create", json!({})).await;
    assert_eq!(numeric["id"], 7);
    assert!(configuration["id"].is_string());
}

#[tokio::test]
async fn configuration_requests_without_settings_get_nulls() {
    let (_client, peer) = initialized(FakeServer::new()).await;
    let response =
        peer.request("workspace/configuration", json!({ "items": [{ "section": "a" }, {}] })).await;
    assert_eq!(response["result"], json!([null, null]));
    let empty = peer.request("workspace/configuration", json!({})).await;
    assert_eq!(empty["result"], json!([]));
}

// ------------------------------------------------------------- transport

#[tokio::test]
async fn a_crash_fails_in_flight_and_later_requests() {
    let server = FakeServer::new().on("textDocument/hover", |_, _| Reply::Crash);
    let (client, peer) = initialized(server).await;
    let uri = document_uri();

    let error = client.hover(&uri, Position::new(0, 0), token()).await.unwrap_err();
    assert!(matches!(error, LspError::Transport(_)), "{error}");
    peer.stopped().await;
    client.closed().await;
    assert!(client.is_closed());
    assert_eq!(client.terminal_error().as_deref(), Some("LSP server closed stdout"));

    let error = client.definition(&uri, Position::new(0, 0), token()).await.unwrap_err();
    assert!(
        matches!(error, LspError::Transport(ref reason) if reason.contains("closed stdout")),
        "{error}"
    );
    assert!(client.did_open(&uri, "rust", "").await.is_err());
    // Shutting down a dead client succeeds: there is nothing left to stop.
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_json_from_the_server_stops_the_transport() {
    let (reader, writer, _peer) = FakeServer::new().start();
    drop((reader, writer));

    let (client_io, mut server_io) = duplex(1024);
    let (reader, writer) = tokio::io::split(client_io);
    let client = LspClient::connect(reader, writer, test_options()).unwrap();
    write_frame(&mut server_io, b"{ not json", test_options().framing).await.unwrap();
    client.closed().await;
    assert!(client.terminal_error().unwrap().contains("invalid JSON-RPC message"));
}

#[test]
fn rejects_zero_capacity_options() {
    let cases: [fn(&mut ClientOptions); 4] = [
        |options| options.max_in_flight_requests = 0,
        |options| options.max_open_documents = 0,
        |options| options.max_diagnostics_per_document = 0,
        |options| options.framing.max_message_bytes = 0,
    ];
    for invalidate in cases {
        let mut invalid = test_options();
        invalidate(&mut invalid);
        assert!(matches!(invalid.validate(), Err(LspError::InvalidOptions(_))));
    }
    test_options().validate().unwrap();
    // A zero-sized stderr buffer is allowed: stderr is drained and discarded.
    ClientOptions { stderr_buffer_bytes: 0, ..test_options() }.validate().unwrap();
}

#[test]
fn sync_support_is_derived_from_every_capability_shape() {
    let parse =
        |value: Value| SyncSupport::from_capabilities(&json!({ "textDocumentSync": value }));
    let none = SyncSupport::from_capabilities(&json!({}));
    assert!(!none.open_close && none.change == 0 && none.save.is_none());
    let zero = parse(json!(0));
    assert!(!zero.open_close && zero.save.is_none());
    let full = parse(json!(1));
    assert!(full.open_close && full.change == 1 && full.save == Some(false));
    let options = parse(json!({ "openClose": true, "change": 2, "save": true }));
    assert!(options.open_close && options.change == 2 && options.save == Some(false));
    let no_save = parse(json!({ "openClose": true, "change": 2, "save": false }));
    assert!(no_save.save.is_none());
    assert!(full_capabilities()["textDocumentSync"].is_object());
}

#[test]
fn configuration_sections_resolve_by_dotted_path() {
    let settings = json!({ "a": { "b": { "c": 1 } }, "list": [1, 2] });
    assert_eq!(lookup_section(Some(&settings), Some("a.b.c")), json!(1));
    assert_eq!(lookup_section(Some(&settings), Some("a.b")), json!({ "c": 1 }));
    assert_eq!(lookup_section(Some(&settings), Some("a.x.c")), Value::Null);
    assert_eq!(lookup_section(Some(&settings), Some("list.0")), Value::Null);
    assert_eq!(lookup_section(Some(&settings), None), settings);
    assert_eq!(lookup_section(None, Some("a")), Value::Null);
}

// ---------------------------------------------------------- real process

#[cfg(unix)]
mod process {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    #[tokio::test]
    async fn stderr_is_captured_in_a_bounded_buffer_when_a_server_dies() {
        let mut options = test_options();
        options.stderr_buffer_bytes = 24;
        let script = "echo 'a long preamble that will be discarded' >&2; \
                      echo 'fatal: missing toolchain' >&2; exit 3";
        let client = LspClient::spawn(shell(script), options).await.unwrap();
        assert!(client.process_id().is_some());

        let error = client.initialize(&workspace(), token()).await.unwrap_err();
        assert!(matches!(error, LspError::Transport(_)), "{error}");
        let tail = client.stderr_tail_settled(Duration::from_secs(5)).await;
        assert_eq!(tail.len(), 24);
        assert!(tail.ends_with("missing toolchain\n"), "{tail:?}");
        assert!(!tail.contains("preamble"));
        client.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_the_client_kills_the_server_process() {
        // `exec` so the shell is replaced and the pid is the sleeper's own.
        let client = LspClient::spawn(shell("exec sleep 600"), test_options()).await.unwrap();
        let pid = client.process_id().unwrap().to_string();
        let alive = || {
            std::process::Command::new("/bin/kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(alive());
        drop(client);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while alive() {
            assert!(std::time::Instant::now() < deadline, "server survived its client");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn shutdown_kills_a_process_that_will_not_exit() {
        let mut options = test_options();
        options.shutdown_timeout = Duration::from_millis(200);
        let client = LspClient::spawn(shell("exec sleep 600"), options).await.unwrap();
        // Never initialized: shutdown skips the handshake and reaps the child.
        let started = std::time::Instant::now();
        client.shutdown().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn spawning_a_missing_binary_is_an_io_error() {
        let command = Command::new("/nonexistent/harness-lsp-test-server");
        assert!(matches!(LspClient::spawn(command, test_options()).await, Err(LspError::Io(_))));
    }
}
