use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use harness_core::ToolCall;
use harness_tools::{ToolRegistry, Workspace};
use lsp_types::Url;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    ManagerOptions, RestartPolicy, ServerRegistry,
    test_support::{FakeLauncher, FakeServer, Installed, Reply, test_options},
};

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    manager: Arc<LspManager>,
    launcher: Arc<FakeLauncher>,
    context: ToolContext,
}

impl Fixture {
    fn write(&self, relative: &str, text: &str) {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn uri(&self, relative: &str) -> String {
        Url::from_file_path(self.root.join(relative)).unwrap().to_string()
    }

    async fn run(&self, tool: &dyn Tool, arguments: Value) -> ToolOutput {
        tool.execute(arguments, &self.context).await.unwrap()
    }

    async fn fail(&self, tool: &dyn Tool, arguments: Value) -> String {
        tool.execute(arguments, &self.context).await.unwrap_err().to_string()
    }
}

fn fixture_with(
    installed: &[&'static str],
    factory: impl Fn(&str, usize) -> Result<FakeServer, LspError> + Send + Sync + 'static,
) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(temp.path()).unwrap();
    let root = workspace.root().to_path_buf();
    let launcher = FakeLauncher::new(factory);
    let options = ManagerOptions {
        client: test_options(),
        diagnostics_debounce: Duration::from_millis(10),
        restart: RestartPolicy { initial_backoff: Duration::from_millis(50), ..Default::default() },
        ..Default::default()
    };
    let manager = LspManager::with_parts(
        &root,
        ServerRegistry::builtin(),
        Arc::new(Installed(installed.to_vec())),
        launcher.clone(),
        options,
    )
    .unwrap();
    Fixture {
        _temp: temp,
        root,
        manager: Arc::new(manager),
        launcher,
        context: ToolContext::new(workspace),
    }
}

fn fixture(server: impl Fn() -> FakeServer + Send + Sync + 'static) -> Fixture {
    fixture_with(&["rust-analyzer", "gopls"], move |_, _| Ok(server()))
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 },
    })
}

/// Reports one diagnostic per line of the form `<severity digit> <message>`.
fn scripted_lints() -> FakeServer {
    FakeServer::new().diagnose(|text| {
        let diagnostics: Vec<Value> = text
            .lines()
            .enumerate()
            .filter_map(|(line, content)| {
                let (severity, message) = content.split_once(' ')?;
                let severity: u8 = severity.parse().ok()?;
                Some(json!({
                    "range": range((line as u32, 2), (line as u32, 3)),
                    "severity": severity,
                    "source": "rustc",
                    "code": format!("E{line:04}"),
                    "message": message,
                }))
            })
            .collect();
        json!(diagnostics)
    })
}

// ------------------------------------------------------------------ set

#[test]
fn the_tool_set_is_complete_well_formed_and_registrable() {
    let f = fixture(FakeServer::new);
    let tools = lsp_tools(Arc::clone(&f.manager));
    let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
    assert_eq!(
        names,
        [
            "lsp_diagnostics",
            "lsp_definition",
            "lsp_references",
            "lsp_hover",
            "lsp_symbols",
            "lsp_rename"
        ]
    );
    let mut registry = ToolRegistry::new();
    for tool in tools {
        let spec = tool.spec();
        assert!(spec.description.len() > 40, "{} needs a real description", spec.name);
        assert_eq!(spec.input_schema["type"], "object");
        assert_eq!(spec.input_schema["additionalProperties"], false);
        let properties = spec.input_schema["properties"].as_object().unwrap();
        for required in spec.input_schema["required"].as_array().unwrap() {
            assert!(
                properties.contains_key(required.as_str().unwrap()),
                "{}: {required}",
                spec.name
            );
        }
        registry.register_shared(tool).unwrap();
    }
    assert!(registry.contains("lsp_rename"));
}

// ----------------------------------------------------------- diagnostics

#[tokio::test]
async fn file_diagnostics_are_compact_filtered_and_counted() {
    let f = fixture(scripted_lints);
    f.write("src/lib.rs", "2 unused variable\n1 mismatched types\n4 consider borrowing\n3 fyi\n");
    let tool = LspDiagnostics::new(Arc::clone(&f.manager));

    let output = f.run(&tool, json!({ "path": "src/lib.rs" })).await;
    assert_eq!(
        output.output,
        "2 diagnostics for src/lib.rs (1 error, 1 warning):\n\
         src/lib.rs:2:3 error [rustc E0001] mismatched types\n\
         src/lib.rs:1:3 warning [rustc E0000] unused variable"
    );
    assert!(!output.truncated);
    assert_eq!(
        output.structured,
        json!({ "count": 2, "errors": 1, "warnings": 1, "notes": [], "truncated": false })
    );

    let errors = f.run(&tool, json!({ "path": "src/lib.rs", "severity": "error" })).await;
    assert_eq!(errors.output.lines().count(), 2);
    assert!(errors.output.starts_with("1 diagnostic for src/lib.rs (1 error, 0 warnings):"));

    let all = f.run(&tool, json!({ "path": "src/lib.rs", "severity": "hint" })).await;
    assert!(all.output.starts_with("4 diagnostics for src/lib.rs (1 error, 1 warning, 2 other):"));
    assert!(all.output.ends_with("src/lib.rs:3:3 hint [rustc E0002] consider borrowing"));

    let error = f.fail(&tool, json!({ "path": "src/lib.rs", "severity": "fatal" })).await;
    assert!(error.contains("unknown severity `fatal`"), "{error}");
    let error = f.fail(&tool, json!({ "file": "src/lib.rs" })).await;
    assert!(error.contains("invalid arguments for lsp_diagnostics"), "{error}");
}

#[tokio::test]
async fn diagnostics_output_is_bounded_by_limit_and_bytes() {
    let mut f = fixture(scripted_lints);
    let source: String = (0..40).map(|n| format!("1 error number {n}\n")).collect();
    f.write("many.rs", &source);
    let tool = LspDiagnostics::new(Arc::clone(&f.manager));

    let limited = f.run(&tool, json!({ "path": "many.rs", "limit": 3 })).await;
    let lines: Vec<&str> = limited.output.lines().collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0], "40 diagnostics for many.rs (40 errors, 0 warnings):");
    assert_eq!(lines[4], "… 37 more not shown");
    assert!(limited.truncated);
    assert_eq!(limited.structured["count"], 40);

    f.context.max_output_bytes = 300;
    let clipped = f.run(&tool, json!({ "path": "many.rs" })).await;
    assert!(clipped.output.len() <= 300, "{} bytes", clipped.output.len());
    assert!(clipped.truncated);
    assert!(clipped.output.lines().last().unwrap().ends_with("more not shown"));
}

#[tokio::test]
async fn clean_and_unsupported_files_say_so() {
    let f = fixture(scripted_lints);
    f.write("ok.rs", "fn main() {}\n");
    f.write("notes.md", "1 not checked\n");
    let tool = LspDiagnostics::new(Arc::clone(&f.manager));

    let clean = f.run(&tool, json!({ "path": "ok.rs" })).await;
    assert_eq!(clean.output, "No diagnostics for ok.rs.");

    let unsupported = f.run(&tool, json!({ "path": "notes.md" })).await;
    assert_eq!(
        unsupported.output,
        "No diagnostics for notes.md.\nnote: no language server is configured for .md files"
    );
    assert_eq!(
        unsupported.structured["notes"][0],
        "no language server is configured for .md files"
    );
}

#[tokio::test]
async fn workspace_and_directory_diagnostics_list_known_files_errors_first() {
    let f = fixture(scripted_lints);
    f.write("src/a.rs", "2 a warning\n");
    f.write("src/b.rs", "1 b error\n");
    f.write("tests/t.rs", "1 t error\n");
    let tool = LspDiagnostics::new(Arc::clone(&f.manager));

    let empty = f.run(&tool, json!({})).await;
    assert!(empty.output.starts_with("No diagnostics for the workspace.\nnote: only files"));

    for path in ["src/a.rs", "src/b.rs", "tests/t.rs"] {
        f.run(&tool, json!({ "path": path })).await;
    }
    let workspace = f.run(&tool, json!({})).await;
    let lines: Vec<&str> = workspace.output.lines().collect();
    assert_eq!(lines[0], "3 diagnostics for the workspace (2 errors, 1 warning):");
    assert_eq!(
        lines[1..4],
        [
            "src/b.rs:1:3 error [rustc E0000] b error",
            "tests/t.rs:1:3 error [rustc E0000] t error",
            "src/a.rs:1:3 warning [rustc E0000] a warning"
        ]
    );
    assert!(lines[4].starts_with("note: only files a language server has already analysed"));

    let directory = f.run(&tool, json!({ "path": "src", "severity": "error" })).await;
    assert!(
        directory.output.starts_with("1 diagnostic for src (1 error, 0 warnings):\nsrc/b.rs:1:3")
    );
    assert!(!directory.output.contains("tests/t.rs"));
}

// ------------------------------------------------------------ navigation

fn navigation_server(root: &std::path::Path) -> FakeServer {
    let uri = |name: &str| Url::from_file_path(root.join(name)).unwrap();
    let definition = json!({ "uri": uri("src/util.rs"), "range": range((0, 7), (0, 13)) });
    let call = json!({ "uri": uri("src/main.rs"), "range": range((1, 4), (1, 10)) });
    FakeServer::new()
        .reply("textDocument/definition", definition.clone())
        .reply("textDocument/typeDefinition", Value::Null)
        .reply("textDocument/implementation", json!([definition, call]))
        .reply("textDocument/references", json!([call, definition, call.clone()]))
        .on("textDocument/hover", |params, _| {
            if params["position"]["line"] == 0 {
                return Reply::Result(Value::Null);
            }
            Reply::Result(json!({ "contents": { "kind": "markdown", "value": "```rust\npub fn helper() -> u32\n```\n\nReturns the answer.\n" } }))
        })
}

fn navigation_fixture() -> Fixture {
    let cell: Arc<std::sync::OnceLock<PathBuf>> = Arc::default();
    let for_factory = Arc::clone(&cell);
    let f = fixture(move || navigation_server(for_factory.get().unwrap()));
    cell.set(f.root.clone()).unwrap();
    f.write("src/main.rs", "fn main() {\n    helper(); // 😀 helper\n}\n");
    f.write("src/util.rs", "pub fn helper() -> u32 { 42 }\n");
    f
}

#[tokio::test]
async fn definitions_can_be_requested_by_symbol_name_or_by_column() {
    let f = navigation_fixture();
    let tool = LspDefinition::new(Arc::clone(&f.manager));

    let by_symbol =
        f.run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "line": 2 })).await;
    assert_eq!(by_symbol.output, "src/util.rs:1:8  pub fn helper() -> u32 { 42 }");
    assert_eq!(by_symbol.structured, json!({ "count": 1, "truncated": false }));
    let peer = f.launcher.peer("rust-analyzer");
    let request = peer.wait_for("textDocument/definition").await;
    assert_eq!(request["params"]["position"], json!({ "line": 1, "character": 4 }));

    let by_column = f.run(&tool, json!({ "path": "src/main.rs", "line": 2, "column": 5 })).await;
    assert_eq!(by_column.output, by_symbol.output);
    // Without a line the nearest (first) occurrence is used.
    f.run(&tool, json!({ "path": "src/main.rs", "symbol": "helper" })).await;
    let third = peer.wait_for_nth("textDocument/definition", 2).await;
    assert_eq!(third["params"]["position"], json!({ "line": 1, "character": 4 }));

    let none = f
        .run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "kind": "type_definition" }))
        .await;
    assert_eq!(none.output, "No type definition found for `helper` at src/main.rs:2:5.");

    let several = f
        .run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "kind": "implementation" }))
        .await;
    assert_eq!(
        several.output,
        "2 implementations of `helper` at src/main.rs:2:5:\n\
         src/main.rs:2:5  helper(); // 😀 helper\n\
         src/util.rs:1:8  pub fn helper() -> u32 { 42 }"
    );
}

#[tokio::test]
async fn position_arguments_are_validated_with_guidance() {
    let f = navigation_fixture();
    let tool = LspDefinition::new(Arc::clone(&f.manager));
    let cases = [
        (json!({ "path": "src/main.rs" }), "say which symbol you mean"),
        (json!({ "path": "src/main.rs", "line": 2 }), "say which symbol you mean"),
        (json!({ "path": "src/main.rs", "symbol": "  " }), "say which symbol you mean"),
        (json!({ "path": "src/main.rs", "column": 3 }), "`column` needs a `line`"),
        (json!({ "path": "src/main.rs", "line": 0, "column": 1 }), "1-based"),
        (json!({ "path": "src/main.rs", "symbol": "nowhere" }), "`nowhere` does not occur"),
        (json!({ "path": "src/main.rs", "line": 99, "column": 1 }), "line 99 is past the end"),
        (
            json!({ "path": "src/main.rs", "symbol": "helper", "kind": "decl" }),
            "unknown kind `decl`",
        ),
        (json!({ "path": "src/gone.rs", "symbol": "x" }), "does not exist"),
        (json!({ "symbol": "helper" }), "missing field `path`"),
        (json!({ "path": "src/main.rs", "symbol": "helper", "col": 1 }), "unknown field `col`"),
    ];
    for (arguments, expected) in cases {
        let error = f.fail(&tool, arguments.clone()).await;
        assert!(error.contains(expected), "{arguments}: {error}");
        assert!(error.starts_with("invalid arguments for lsp_definition"), "{error}");
    }
}

#[tokio::test]
async fn paths_must_stay_inside_the_workspace() {
    let f = navigation_fixture();
    for tool in lsp_tools(Arc::clone(&f.manager)) {
        for path in ["../outside.rs", "/etc/passwd"] {
            let arguments = json!({ "path": path, "symbol": "x", "new_name": "y" });
            let arguments = match tool.spec().name.as_str() {
                "lsp_diagnostics" | "lsp_symbols" => json!({ "path": path }),
                "lsp_rename" => arguments,
                _ => json!({ "path": path, "symbol": "x" }),
            };
            let error = f.fail(tool.as_ref(), arguments).await;
            assert!(error.contains("path escapes workspace"), "{}: {error}", tool.spec().name);
        }
    }
    assert!(f.launcher.launches().is_empty());
}

#[tokio::test]
async fn references_are_listed_with_source_lines_and_a_limit() {
    let f = navigation_fixture();
    let tool = LspReferences::new(Arc::clone(&f.manager));

    let output = f.run(&tool, json!({ "path": "src/util.rs", "symbol": "helper" })).await;
    assert_eq!(
        output.output,
        "3 references of `helper` at src/util.rs:1:8:\n\
         src/main.rs:2:5  helper(); // 😀 helper\n\
         src/util.rs:1:8  pub fn helper() -> u32 { 42 }"
    );
    assert_eq!(output.structured["count"], 2, "duplicates are reported once");
    assert!(!output.truncated);
    let request = f.launcher.peer("rust-analyzer").wait_for("textDocument/references").await;
    assert_eq!(request["params"]["context"]["includeDeclaration"], true);

    let limited = f
        .run(
            &tool,
            json!({ "path": "src/util.rs", "symbol": "helper", "limit": 1, "include_declaration": false }),
        )
        .await;
    assert!(limited.truncated);
    assert!(
        limited.output.ends_with("src/main.rs:2:5  helper(); // 😀 helper\n… 1 more not shown")
    );
    let request = f.launcher.peer("rust-analyzer").wait_for_nth("textDocument/references", 1).await;
    assert_eq!(request["params"]["context"]["includeDeclaration"], false);
}

#[tokio::test]
async fn hover_returns_markdown_or_says_nothing_was_found() {
    let mut f = navigation_fixture();
    let tool = LspHover::new(Arc::clone(&f.manager));

    let found = f.run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "line": 2 })).await;
    assert_eq!(found.output, "```rust\npub fn helper() -> u32\n```\n\nReturns the answer.");
    assert_eq!(found.structured["found"], true);

    let nothing = f.run(&tool, json!({ "path": "src/main.rs", "line": 1, "column": 1 })).await;
    assert_eq!(nothing.output, "No hover information at src/main.rs:1:1.");
    assert_eq!(nothing.structured["found"], false);

    f.context.max_output_bytes = 12;
    let clipped =
        f.run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "line": 2 })).await;
    assert_eq!(clipped.output, "```rust\npub ");
    assert!(clipped.truncated);
}

#[tokio::test]
async fn symbols_show_an_indented_outline_or_workspace_matches() {
    let f = fixture(|| {
        FakeServer::new()
            .reply(
                "textDocument/documentSymbol",
                json!([{
                    "name": "Server", "kind": 23, "detail": "pub struct",
                    "range": range((0, 0), (2, 1)), "selectionRange": range((0, 11), (0, 17)),
                    "children": [{
                        "name": "port", "kind": 8,
                        "range": range((1, 4), (1, 13)), "selectionRange": range((1, 4), (1, 8)),
                    }],
                }]),
            )
            .on("workspace/symbol", |params, _| {
                if params["query"] == "none" {
                    return Reply::Result(json!([]));
                }
                Reply::Result(json!([{
                    "name": "Server", "kind": 23, "containerName": "net",
                    "location": { "uri": "file:///elsewhere/net.rs", "range": range((9, 4), (9, 10)) },
                }]))
            })
    });
    f.write("src/net.rs", "pub struct Server {\n    port: u16,\n}\n");
    let tool = LspSymbols::new(Arc::clone(&f.manager));

    let outline = f.run(&tool, json!({ "path": "src/net.rs" })).await;
    assert_eq!(
        outline.output,
        "2 symbols in src/net.rs:\nstruct Server pub struct  :1:12\n  field port  :2:5"
    );

    let matches = f.run(&tool, json!({ "query": "Serv", "path": "src/net.rs" })).await;
    assert_eq!(
        matches.output,
        "1 symbol matching `Serv`:\nstruct Server (net)  /elsewhere/net.rs:10:5"
    );
    // The server started above keeps answering without a path hint.
    let none = f.run(&tool, json!({ "query": "none" })).await;
    assert_eq!(none.output, "No symbols matching `none`.");

    let error = f.fail(&tool, json!({})).await;
    assert!(error.contains("provide `path` for a file outline, or `query`"), "{error}");
}

#[tokio::test]
async fn workspace_symbol_search_explains_when_no_server_is_running() {
    let f = fixture(FakeServer::new);
    let tool = LspSymbols::new(Arc::clone(&f.manager));
    let output = f.run(&tool, json!({ "query": "Thing" })).await;
    assert!(
        output.output.starts_with("lsp_symbols could not get an answer from a language server")
    );
    assert!(output.output.contains("pass the path of a source file"), "{}", output.output);
    assert_eq!(output.structured["available"], false);
}

#[tokio::test]
async fn rename_shows_every_edit_and_changes_nothing() {
    let cell: Arc<std::sync::OnceLock<PathBuf>> = Arc::default();
    let for_factory = Arc::clone(&cell);
    let f = fixture(move || {
        let root = for_factory.get().unwrap().clone();
        let uri = move |name: &str| Url::from_file_path(root.join(name)).unwrap().to_string();
        FakeServer::new().on("textDocument/rename", move |params, _| {
            if params["newName"] == "same" {
                return Reply::Result(Value::Null);
            }
            Reply::Result(json!({ "changes": {
                uri("src/main.rs"): [
                    { "range": range((1, 4), (1, 10)), "newText": params["newName"] },
                ],
                uri("src/util.rs"): [
                    { "range": range((0, 7), (0, 13)), "newText": params["newName"] },
                ],
            } }))
        })
    });
    cell.set(f.root.clone()).unwrap();
    let main = "fn main() {\n    helper();\n}\n";
    f.write("src/main.rs", main);
    f.write("src/util.rs", "pub fn helper() -> u32 { 42 }\n");
    let tool = LspRename::new(Arc::clone(&f.manager));

    let preview = f
        .run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "new_name": " compute " }))
        .await;
    assert_eq!(
        preview.output,
        "Rename preview (no files were changed): 2 edits in 2 files\n\
         src/main.rs\n  2:5-2:11 `helper` -> `compute`\n\
         src/util.rs\n  1:8-1:14 `helper` -> `compute`"
    );
    assert_eq!(
        preview.structured,
        json!({ "applied": false, "edits": 2, "files": 2, "truncated": false })
    );
    assert_eq!(fs::read_to_string(f.root.join("src/main.rs")).unwrap(), main);
    let request = f.launcher.peer("rust-analyzer").wait_for("textDocument/rename").await;
    assert_eq!(request["params"]["newName"], "compute");

    let nothing = f
        .run(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "new_name": "same" }))
        .await;
    assert_eq!(
        nothing.output,
        "The language server proposed no edits for renaming `helper` at src/main.rs:2:5 to `same`."
    );

    let error =
        f.fail(&tool, json!({ "path": "src/main.rs", "symbol": "helper", "new_name": " " })).await;
    assert!(error.contains("`new_name` must not be empty"), "{error}");
    let error = f.fail(&tool, json!({ "path": "src/main.rs", "symbol": "helper" })).await;
    assert!(error.contains("missing field `new_name`"), "{error}");
}

// -------------------------------------------------------------- failures

#[tokio::test]
async fn server_problems_become_answers_the_model_can_act_on() {
    // Not installed.
    let f = fixture_with(&[], |_, _| Ok(FakeServer::new()));
    f.write("a.rs", "fn main() {}\n");
    let hover = LspHover::new(Arc::clone(&f.manager));
    let output = f.run(&hover, json!({ "path": "a.rs", "symbol": "main" })).await;
    assert_eq!(
        output.output,
        "lsp_hover could not get an answer from a language server: rust-analyzer is not \
         installed (looked for `rust-analyzer` on PATH). Use text search for this lookup instead."
    );
    assert_eq!(output.structured["available"], false);
    // Diagnostics degrade to a note instead.
    let diagnostics = LspDiagnostics::new(Arc::clone(&f.manager));
    let output = f.run(&diagnostics, json!({ "path": "a.rs" })).await;
    assert!(output.output.contains("note: rust-analyzer is not installed"), "{}", output.output);

    // A request the server rejects.
    let f = fixture(|| {
        FakeServer::new()
            .on("textDocument/references", |_, _| Reply::Error(-32801, "content modified"))
    });
    f.write("a.rs", "fn main() {}\n");
    let references = LspReferences::new(Arc::clone(&f.manager));
    let output = f.run(&references, json!({ "path": "a.rs", "symbol": "main" })).await;
    assert!(output.output.contains("content modified"), "{}", output.output);

    // A file type nothing handles.
    f.write("notes.txt", "main\n");
    let output = f.run(&references, json!({ "path": "notes.txt", "symbol": "main" })).await;
    assert!(output.output.contains("no language server is configured for .txt files"));
}

#[tokio::test]
async fn cancellation_and_timeouts_surface_as_tool_errors() {
    let mut f = fixture(|| FakeServer::new().on("textDocument/hover", |_, _| Reply::Deferred));
    f.write("a.rs", "fn main() {}\n");
    let hover = LspHover::new(Arc::clone(&f.manager));

    let cancellation = f.context.cancellation.clone();
    let pending = {
        let (hover, context) = (LspHover::new(Arc::clone(&f.manager)), f.context.clone());
        tokio::spawn(async move {
            hover.execute(json!({ "path": "a.rs", "symbol": "main" }), &context).await
        })
    };
    let request = f.launcher.launched("rust-analyzer").await.wait_for("textDocument/hover").await;
    cancellation.cancel();
    assert!(matches!(pending.await.unwrap(), Err(ToolError::Cancelled)));
    // The abandoned request is cancelled on the server too.
    let cancel = f.launcher.peer("rust-analyzer").wait_for("$/cancelRequest").await;
    assert_eq!(cancel["params"]["id"], request["id"]);

    // An already-cancelled context does no work at all.
    assert!(matches!(
        hover.execute(json!({ "path": "a.rs", "line": 1, "column": 4 }), &f.context).await,
        Err(ToolError::Cancelled)
    ));

    // Through the registry, the tool's own timeout bounds a silent server.
    f.context.cancellation = tokio_util::sync::CancellationToken::new();
    f.context.timeout = Duration::from_millis(100);
    let mut registry = ToolRegistry::new();
    for tool in lsp_tools(Arc::clone(&f.manager)) {
        registry.register_shared(tool).unwrap();
    }
    let call = ToolCall::new("lsp_hover", json!({ "path": "a.rs", "line": 1, "column": 4 }));
    let result = registry.execute(call, f.context.clone()).await;
    assert!(result.is_error);
    assert!(result.output.contains("timed out"), "{}", result.output);
}

#[tokio::test]
async fn tools_work_end_to_end_through_the_registry() {
    let f = fixture(scripted_lints);
    f.write("src/lib.rs", "1 cannot find value `x`\n");
    let mut registry = ToolRegistry::new();
    for tool in lsp_tools(Arc::clone(&f.manager)) {
        registry.register_shared(tool).unwrap();
    }
    let call = ToolCall::new("lsp_diagnostics", json!({ "path": "src/lib.rs" }));
    let result = registry.execute(call, f.context.clone()).await;
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(
        result.output,
        "1 diagnostic for src/lib.rs (1 error, 0 warnings):\n\
         src/lib.rs:1:3 error [rustc E0000] cannot find value `x`"
    );
    assert_eq!(result.structured["errors"], 1);
    let _ = f.uri("src/lib.rs");
}

#[test]
fn output_helpers_respect_character_boundaries() {
    assert_eq!(truncate_utf8("héllo", 2), ("h".to_owned(), true));
    assert_eq!(truncate_utf8("héllo", 3), ("hé".to_owned(), true));
    assert_eq!(truncate_utf8("héllo", 64), ("héllo".to_owned(), false));
    assert_eq!(truncate_utf8("😀", 0), (String::new(), true));
    assert_eq!(plural(1, "edit"), "1 edit");
    assert_eq!(plural(0, "edit"), "0 edits");
}
