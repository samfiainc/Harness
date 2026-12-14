use std::path::PathBuf;

use lsp_types::{
    Diagnostic, DidChangeTextDocumentParams, GotoDefinitionParams, InitializeResult, Position,
    Range, ReferenceContext, ServerCapabilities, TextDocumentContentChangeEvent,
    TextDocumentIdentifier, TextDocumentPositionParams, VersionedTextDocumentIdentifier,
    WorkDoneProgressParams,
};
use serde_json::{Value, json};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex};

use super::*;

fn options() -> ClientOptions {
    ClientOptions { request_timeout: Duration::from_secs(2), ..Default::default() }
}

fn connected(
    options: ClientOptions,
) -> (LspClient, ReadHalf<DuplexStream>, WriteHalf<DuplexStream>) {
    let (client_io, server_io) = duplex(64 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client_io);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let client = LspClient::from_io(client_reader, client_writer, options).unwrap();
    (client, server_reader, server_writer)
}

async fn read_message(reader: &mut ReadHalf<DuplexStream>) -> Value {
    let body = read_frame(reader, options().framing).await.unwrap().unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn write_message(writer: &mut WriteHalf<DuplexStream>, message: Value) {
    let body = serde_json::to_vec(&message).unwrap();
    write_frame(writer, &body, options().framing).await.unwrap();
}

async fn accept_initialize(
    reader: &mut ReadHalf<DuplexStream>,
    writer: &mut WriteHalf<DuplexStream>,
    workspace_root: &Path,
) {
    let request = read_message(reader).await;
    assert_eq!(request["method"], "initialize");
    let params: InitializeParams = serde_json::from_value(request["params"].clone()).unwrap();
    let expected_uri = Url::from_directory_path(workspace_root).unwrap();
    assert_eq!(params.root_uri, Some(expected_uri.clone()));
    assert_eq!(
        params.workspace_folders,
        Some(vec![WorkspaceFolder {
            uri: expected_uri,
            name: workspace_root.file_name().unwrap().to_string_lossy().into_owned(),
        }])
    );
    assert_eq!(
        params.capabilities.text_document.unwrap().publish_diagnostics.unwrap().version_support,
        Some(true)
    );

    write_message(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": InitializeResult {
                capabilities: ServerCapabilities::default(),
                server_info: None,
            },
        }),
    )
    .await;
    let initialized = read_message(reader).await;
    assert_eq!(initialized["method"], "initialized");
}

fn workspace() -> PathBuf {
    std::env::temp_dir().join("harness-lsp-test-workspace")
}

fn document_uri() -> Url {
    Url::from_file_path(workspace().join("main.rs")).unwrap()
}

fn position_params(uri: Url) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri },
        position: Position::new(0, 4),
    }
}

#[tokio::test]
async fn supports_workspace_lifecycle_documents_diagnostics_and_navigation() {
    let root = workspace();
    let uri = document_uri();
    let location =
        Location { uri: uri.clone(), range: Range::new(Position::new(0, 3), Position::new(0, 7)) };
    let (client, mut server_reader, mut server_writer) = connected(options());
    let mut diagnostic_events = client.subscribe_diagnostics();

    let server_root = root.clone();
    let server_uri = uri.clone();
    let server_location = location.clone();
    let server = tokio::spawn(async move {
        accept_initialize(&mut server_reader, &mut server_writer, &server_root).await;

        let opened = read_message(&mut server_reader).await;
        assert_eq!(opened["method"], "textDocument/didOpen");
        assert_eq!(opened["params"]["textDocument"]["uri"], server_uri.as_str());
        assert_eq!(opened["params"]["textDocument"]["text"], "fn main() {}");

        let changed = read_message(&mut server_reader).await;
        assert_eq!(changed["method"], "textDocument/didChange");
        assert_eq!(changed["params"]["textDocument"]["version"], 2);
        assert_eq!(changed["params"]["contentChanges"][0]["text"], "fn main() { }");

        let diagnostics = PublishDiagnosticsParams {
            uri: server_uri.clone(),
            diagnostics: vec![Diagnostic {
                range: Range::new(Position::new(0, 0), Position::new(0, 2)),
                message: "example diagnostic".to_owned(),
                ..Default::default()
            }],
            version: Some(2),
        };
        write_message(
            &mut server_writer,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": diagnostics,
            }),
        )
        .await;

        let definition = read_message(&mut server_reader).await;
        assert_eq!(definition["method"], "textDocument/definition");
        write_message(
            &mut server_writer,
            json!({
                "jsonrpc": "2.0",
                "id": definition["id"],
                "result": GotoDefinitionResponse::Scalar(server_location.clone()),
            }),
        )
        .await;

        let references = read_message(&mut server_reader).await;
        assert_eq!(references["method"], "textDocument/references");
        assert_eq!(references["params"]["context"]["includeDeclaration"], true);
        write_message(
            &mut server_writer,
            json!({
                "jsonrpc": "2.0",
                "id": references["id"],
                "result": [server_location],
            }),
        )
        .await;

        let shutdown = read_message(&mut server_reader).await;
        assert_eq!(shutdown["method"], "shutdown");
        write_message(
            &mut server_writer,
            json!({ "jsonrpc": "2.0", "id": shutdown["id"], "result": null }),
        )
        .await;
        let exit = read_message(&mut server_reader).await;
        assert_eq!(exit["method"], "exit");
    });

    client.initialize(&root, CancellationToken::new()).await.unwrap();
    client
        .did_open(TextDocumentItem::new(
            uri.clone(),
            "rust".to_owned(),
            1,
            "fn main() {}".to_owned(),
        ))
        .await
        .unwrap();
    client
        .did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "fn main() { }".to_owned(),
            }],
        })
        .await
        .unwrap();

    let published = diagnostic_events.recv().await.unwrap();
    assert_eq!(published.version, Some(2));
    assert_eq!(published.diagnostics[0].message, "example diagnostic");
    assert_eq!(client.diagnostics(&uri), Some(published));

    let definition = client
        .definition(
            GotoDefinitionParams {
                text_document_position_params: position_params(uri.clone()),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(definition, Some(GotoDefinitionResponse::Scalar(location.clone())));

    let references = client
        .references(
            ReferenceParams {
                text_document_position: position_params(uri),
                context: ReferenceContext { include_declaration: true },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(references, Some(vec![location]));

    client.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn cancellation_and_timeouts_remove_requests_and_notify_server() {
    let root = workspace();
    let uri = document_uri();
    let mut test_options = options();
    test_options.request_timeout = Duration::from_millis(30);
    let (client, mut server_reader, mut server_writer) = connected(test_options);
    let client = Arc::new(client);
    let (definition_seen_tx, definition_seen_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        accept_initialize(&mut server_reader, &mut server_writer, &root).await;

        let definition = read_message(&mut server_reader).await;
        assert_eq!(definition["method"], "textDocument/definition");
        definition_seen_tx.send(()).unwrap();
        let cancel = read_message(&mut server_reader).await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], definition["id"]);

        let references = read_message(&mut server_reader).await;
        assert_eq!(references["method"], "textDocument/references");
        let cancel = read_message(&mut server_reader).await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], references["id"]);

        let shutdown = read_message(&mut server_reader).await;
        assert_eq!(shutdown["method"], "shutdown");
        write_message(
            &mut server_writer,
            json!({ "jsonrpc": "2.0", "id": shutdown["id"], "result": null }),
        )
        .await;
        assert_eq!(read_message(&mut server_reader).await["method"], "exit");
    });

    client.initialize(&workspace(), CancellationToken::new()).await.unwrap();
    let cancellation = CancellationToken::new();
    let request_client = Arc::clone(&client);
    let request_cancellation = cancellation.clone();
    let request_uri = uri.clone();
    let request = tokio::spawn(async move {
        request_client
            .definition(
                GotoDefinitionParams {
                    text_document_position_params: position_params(request_uri),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: Default::default(),
                },
                request_cancellation,
            )
            .await
    });
    definition_seen_rx.await.unwrap();
    cancellation.cancel();
    assert!(matches!(
        request.await.unwrap(),
        Err(LspError::Cancelled { method }) if method == "textDocument/definition"
    ));

    let error = client
        .references(
            ReferenceParams {
                text_document_position: position_params(uri),
                context: ReferenceContext { include_declaration: false },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LspError::Timeout { method, .. } if method == "textDocument/references"
    ));
    assert!(client.shared.pending.lock().await.is_empty());

    client.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn maps_server_errors_and_rejects_requests_before_initialization() {
    let root = workspace();
    let uri = document_uri();
    let (client, mut server_reader, mut server_writer) = connected(options());

    let before_init = client
        .definition(
            GotoDefinitionParams {
                text_document_position_params: position_params(uri.clone()),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(before_init, Err(LspError::NotInitialized)));

    let server = tokio::spawn(async move {
        accept_initialize(&mut server_reader, &mut server_writer, &root).await;
        let request = read_message(&mut server_reader).await;
        write_message(
            &mut server_writer,
            json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {
                    "code": -32803,
                    "message": "request failed",
                    "data": { "retry": false },
                },
            }),
        )
        .await;
        let shutdown = read_message(&mut server_reader).await;
        write_message(
            &mut server_writer,
            json!({ "jsonrpc": "2.0", "id": shutdown["id"], "result": null }),
        )
        .await;
        assert_eq!(read_message(&mut server_reader).await["method"], "exit");
    });

    client.initialize(&workspace(), CancellationToken::new()).await.unwrap();
    let error = client
        .definition(
            GotoDefinitionParams {
                text_document_position_params: position_params(uri),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LspError::Server { code: -32803, ref message, .. } if message == "request failed"
    ));

    client.shutdown().await.unwrap();
    server.await.unwrap();
}

#[test]
fn diagnostic_cache_evicts_least_recently_used_documents() {
    let first = Url::parse("file:///first.rs").unwrap();
    let second = Url::parse("file:///second.rs").unwrap();
    let third = Url::parse("file:///third.rs").unwrap();
    let mut store = DiagnosticStore::new(2);
    for uri in [&first, &second] {
        store.insert(PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: vec![],
            version: None,
        });
    }
    store.insert(PublishDiagnosticsParams {
        uri: first.clone(),
        diagnostics: vec![Diagnostic::default()],
        version: Some(2),
    });
    store.insert(PublishDiagnosticsParams {
        uri: third.clone(),
        diagnostics: vec![],
        version: None,
    });

    assert_eq!(store.get(&first).unwrap().version, Some(2));
    assert!(store.get(&second).is_none());
    assert!(store.get(&third).is_some());
}

#[test]
fn rejects_zero_capacity_options() {
    let mut invalid = options();
    invalid.max_in_flight_requests = 0;
    let (client_io, _server_io) = duplex(16);
    let (reader, writer) = tokio::io::split(client_io);
    assert!(matches!(
        LspClient::from_io(reader, writer, invalid),
        Err(LspError::InvalidOptions(_))
    ));
}
