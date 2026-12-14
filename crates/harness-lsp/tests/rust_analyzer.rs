//! End-to-end check against a real rust-analyzer.
//!
//! Ignored by default because it needs `rust-analyzer` and `cargo` on `PATH`:
//!
//! ```text
//! cargo test -p harness-lsp --test rust_analyzer -- --ignored
//! ```

use std::{fs, path::Path, time::Duration};

use harness_lsp::{
    CommandResolver, FilePosition, LspManager, ManagerOptions, PathResolver, ServerRegistry,
    Severity,
};

#[tokio::test]
#[ignore = "requires rust-analyzer on PATH"]
async fn real_rust_analyzer_reports_errors_and_navigates() {
    // A rustup proxy can be on PATH without the component being installed,
    // so ask the binary itself.
    let usable = PathResolver::from_env().resolve("rust-analyzer").is_some_and(|program| {
        std::process::Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if !usable {
        eprintln!("no working rust-analyzer on PATH; skipping");
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"lsp-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    let source = "fn greet() -> &'static str {\n    \"héllo 😀\"\n}\n\nfn main() {\n    println!(\"{}\", greet());\n}\n";
    fs::write(root.join("src/main.rs"), source).unwrap();

    let options = ManagerOptions {
        diagnostics_timeout: Duration::from_secs(90),
        diagnostics_debounce: Duration::from_millis(500),
        ..Default::default()
    };
    let manager = LspManager::new(root, ServerRegistry::builtin(), options).unwrap();
    let main = Path::new("src/main.rs");

    // A clean file first: establishes the baseline for the edit hook.
    let report = manager.touch_file(main).await.unwrap();
    assert_eq!(report.servers, ["rust-analyzer"], "{:?}", report.notes);
    assert!(
        report.diagnostics.iter().all(|d| d.severity != Severity::Error),
        "{:?}",
        report.diagnostics
    );

    // Semantic navigation: the call on line 6 resolves to the definition on line 1.
    let position = manager.locate(main, "greet", Some(6)).await.unwrap();
    assert_eq!(position, FilePosition::new(6, 20));
    let mut definition = Vec::new();
    for _ in 0..60 {
        // rust-analyzer answers with nothing until the project has loaded.
        definition = manager.definition(main, position).await.unwrap().items;
        if !definition.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(definition.len(), 1, "definition never resolved");
    assert_eq!(definition[0].start, FilePosition::new(1, 4));
    assert!(definition[0].path.ends_with("src/main.rs"));

    let outline = manager.document_symbols(main).await.unwrap();
    let names: Vec<&str> = outline.items.iter().map(|symbol| symbol.name.as_str()).collect();
    assert_eq!(names, ["greet", "main"]);

    // Break the file: the post-edit hook reports the new syntax error.
    fs::write(root.join("src/main.rs"), source.replace("greet());", "greet(;")).unwrap();
    let summary = manager
        .diagnostics_after_edit(main, Duration::from_secs(90))
        .await
        .expect("rust-analyzer should report the syntax error");
    assert!(summary.starts_with("LSP diagnostics:"), "{summary}");
    assert!(summary.contains("src/main.rs:6:"), "{summary}");
    assert!(summary.contains(" error "), "{summary}");

    manager.shutdown().await;
}
