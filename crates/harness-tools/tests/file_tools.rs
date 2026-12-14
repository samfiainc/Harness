//! Cross-tool and adversarial tests for the core file tools, driven the way a model drives
//! them: through the registry, with imperfect inputs and hostile workspaces.

use std::path::Path;

use harness_core::ToolCall;
use harness_tools::{
    ApplyPatch, EditFile, Glob, ListFiles, MultiEdit, ReadFile, ReadFiles, SearchContent, Tool,
    ToolContext, ToolOutput, Workspace, WriteFile, standard_registry,
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const FILE_TOOLS: [&str; 9] = [
    "apply_patch",
    "edit_file",
    "glob",
    "list_files",
    "multi_edit",
    "read_file",
    "read_files",
    "search_content",
    "write_file",
];

fn context(root: &Path) -> ToolContext {
    ToolContext::new(Workspace::new(root).unwrap())
}

fn workspace(files: &[(&str, &[u8])]) -> TempDir {
    let temp = tempdir().unwrap();
    for (file, content) in files {
        let path = temp.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    temp
}

async fn call(root: &Path, tool: &str, arguments: Value) -> (String, bool) {
    let result = standard_registry().execute(ToolCall::new(tool, arguments), context(root)).await;
    (result.output, result.is_error)
}

async fn ok(root: &Path, tool: &str, arguments: Value) -> String {
    let (output, is_error) = call(root, tool, arguments).await;
    assert!(!is_error, "{tool} failed: {output}");
    output
}

async fn err(root: &Path, tool: &str, arguments: Value) -> String {
    let (output, is_error) = call(root, tool, arguments).await;
    assert!(is_error, "{tool} unexpectedly succeeded: {output}");
    output
}

/// Every object schema must reject unknown fields and document each parameter.
fn assert_strict_schema(tool: &str, schema: &Value, path: &str) {
    if schema["type"] == "object" {
        assert_eq!(
            schema["additionalProperties"], false,
            "{tool}{path}: object schema must set additionalProperties=false"
        );
        let properties = schema["properties"].as_object().expect("object schema has properties");
        for (name, property) in properties {
            let described = property["description"].as_str().is_some_and(|text| text.len() >= 10);
            assert!(described, "{tool}{path}.{name}: parameter needs a description");
            assert_strict_schema(tool, property, &format!("{path}.{name}"));
        }
        for required in schema["required"].as_array().into_iter().flatten() {
            let name = required.as_str().unwrap();
            assert!(properties.contains_key(name), "{tool}{path}: required {name} is undefined");
        }
    }
    if schema["type"] == "array" {
        assert_strict_schema(tool, &schema["items"], &format!("{path}[]"));
    }
}

#[test]
fn file_tool_specs_are_strict_documented_and_registered() {
    let specs = standard_registry().specs();
    for tool in FILE_TOOLS {
        let spec = specs
            .iter()
            .find(|spec| spec.name == tool)
            .unwrap_or_else(|| panic!("{tool} is not registered"));
        assert!(
            (80..=1400).contains(&spec.description.len()),
            "{tool}: description should be informative but tight ({} bytes)",
            spec.description.len()
        );
        assert_strict_schema(tool, &spec.input_schema, "");
    }
}

#[tokio::test]
async fn a_model_can_read_search_and_edit_in_one_pass() {
    let temp = workspace(&[
        ("src/lib.rs", b"pub fn area(w: u32, h: u32) -> u32 {\n    w + h\n}\n"),
        ("src/main.rs", b"fn main() {\n    println!(\"{}\", area(2, 3));\n}\n"),
        ("README.md", b"# demo\n"),
    ]);
    let root = temp.path();

    assert_eq!(ok(root, "glob", json!({"pattern":"**/*.rs"})).await.lines().count(), 2);
    let hits = ok(root, "search_content", json!({"query":"area","type":"rust"})).await;
    assert_eq!(
        hits,
        "src/lib.rs\n1:pub fn area(w: u32, h: u32) -> u32 {\n\nsrc/main.rs\n2:    println!(\"{}\", area(2, 3));"
    );
    let read = ok(root, "read_file", json!({"path":"src/lib.rs"})).await;
    assert_eq!(read, "     1\tpub fn area(w: u32, h: u32) -> u32 {\n     2\t    w + h\n     3\t}");

    // The line read back (minus its number prefix) is directly usable as old_string.
    let line = read.lines().nth(1).unwrap().split_once('\t').unwrap().1;
    let edited = ok(
        root,
        "edit_file",
        json!({"path":"src/lib.rs","old_string":line,"new_string":"    w * h"}),
    )
    .await;
    assert!(edited.starts_with("Edited src/lib.rs: 1 replacement at line 2 (+1 -1)"), "{edited}");
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        "pub fn area(w: u32, h: u32) -> u32 {\n    w * h\n}\n"
    );
}

#[tokio::test]
async fn a_failed_edit_carries_enough_to_succeed_on_the_next_call() {
    let temp = workspace(&[(
        "config.py",
        b"TIMEOUT = 30\nRETRIES = 3\n\ndef connect(host, port=8080):\n    return (host, port)\n",
    )]);
    let root = temp.path();
    let failure = err(
        root,
        "edit_file",
        json!({"path":"config.py","old_string":"def connect(host, port=8000):","new_string":"def connect(host, port=9090):"}),
    )
    .await;
    // The error quotes the real line, so the model can copy it without re-reading the file.
    let actual = failure
        .lines()
        .find_map(|line| line.trim().strip_prefix("file has: "))
        .expect("error shows the file's text");
    let old_string: String = serde_json::from_str(actual).unwrap();
    assert_eq!(old_string, "def connect(host, port=8080):");
    ok(
        root,
        "edit_file",
        json!({"path":"config.py","old_string":old_string,"new_string":"def connect(host, port=9090):"}),
    )
    .await;
    assert!(std::fs::read_to_string(root.join("config.py")).unwrap().contains("port=9090"));
}

#[tokio::test]
async fn crlf_and_bom_survive_every_editing_tool() {
    let original = b"\xEF\xBB\xBFalpha\r\nbeta\r\ngamma\r\ndelta\r\n";
    let temp = workspace(&[("win.txt", original)]);
    let root = temp.path();

    ok(
        root,
        "edit_file",
        json!({"path":"win.txt","old_string":"alpha\nbeta","new_string":"ALPHA\nbeta"}),
    )
    .await;
    ok(
        root,
        "multi_edit",
        json!({"path":"win.txt","edits":[
            {"old_string":"beta","new_string":"BETA"},
            {"old_string":"BETA\ngamma\n","new_string":"BETA\nGAMMA\n"},
        ]}),
    )
    .await;
    ok(
        root,
        "apply_patch",
        json!({"patch":"*** Begin Patch\n*** Update File: win.txt\n@@\n GAMMA\n-delta\n+DELTA\n+epsilon\n*** End Patch\n"}),
    )
    .await;
    assert_eq!(
        std::fs::read(root.join("win.txt")).unwrap(),
        b"\xEF\xBB\xBFALPHA\r\nBETA\r\nGAMMA\r\nDELTA\r\nepsilon\r\n"
    );

    // Reading hides the BOM and carriage returns; overwriting keeps them.
    assert_eq!(
        ok(root, "read_file", json!({"path":"win.txt","limit":2})).await,
        "     1\tALPHA\n     2\tBETA\n[showing lines 1-2 of 5; continue with offset=3]"
    );
    ok(root, "write_file", json!({"path":"win.txt","content":"one\ntwo\n"})).await;
    assert_eq!(std::fs::read(root.join("win.txt")).unwrap(), b"\xEF\xBB\xBFone\r\ntwo\r\n");
}

#[tokio::test]
async fn invalid_utf8_is_readable_and_searchable_but_never_rewritten() {
    let bytes = b"name = caf\xe9\nkey = value\n";
    let temp = workspace(&[("latin1.conf", bytes)]);
    let root = temp.path();

    let read = ok(root, "read_file", json!({"path":"latin1.conf"})).await;
    assert!(read.contains("     2\tkey = value"), "{read}");
    assert!(read.contains("[invalid UTF-8 bytes are shown as"), "{read}");
    let found = ok(root, "search_content", json!({"query":"key ="})).await;
    assert_eq!(found, "latin1.conf\n2:key = value");

    let edit = err(
        root,
        "edit_file",
        json!({"path":"latin1.conf","old_string":"key = value","new_string":"key = other"}),
    )
    .await;
    assert!(edit.contains("not valid UTF-8"), "{edit}");
    let multi = err(
        root,
        "multi_edit",
        json!({"path":"latin1.conf","edits":[{"old_string":"key","new_string":"k"}]}),
    )
    .await;
    assert!(multi.contains("not valid UTF-8"), "{multi}");
    let patch = err(
        root,
        "apply_patch",
        json!({"patch":"*** Begin Patch\n*** Update File: latin1.conf\n@@\n-key = value\n+key = other\n*** End Patch\n"}),
    )
    .await;
    assert!(patch.contains("not valid UTF-8"), "{patch}");
    assert_eq!(std::fs::read(root.join("latin1.conf")).unwrap(), bytes);
}

#[tokio::test]
async fn huge_files_are_paged_searched_and_edited_within_budget() {
    let mut text = String::with_capacity(8 << 20);
    for line in 1..=150_000 {
        text.push_str(&format!("record {line:06} payload payload payload payload\n"));
    }
    let temp = workspace(&[("data/big.log", text.as_bytes())]);
    let root = temp.path();

    let first = ok(root, "read_file", json!({"path":"data/big.log"})).await;
    assert!(first.len() <= 128 * 1024);
    assert!(
        first.ends_with("[showing lines 1-2000 of 150000; continue with offset=2001]"),
        "{}",
        &first[first.len() - 100..]
    );
    let tail = ok(root, "read_file", json!({"path":"data/big.log","offset":149_999})).await;
    assert!(tail.starts_with("149999\trecord 149999"), "{tail}");
    assert!(tail.ends_with("[showing lines 149999-150000 of 150000 (end of file)]"), "{tail}");

    let count =
        ok(root, "search_content", json!({"query":"record 0999","output_mode":"count"})).await;
    assert_eq!(count, "data/big.log:100\n[100 matches in 1 file]");
    let capped = ok(root, "search_content", json!({"query":"payload","head_limit":3})).await;
    assert_eq!(capped.lines().filter(|line| line.contains(":record ")).count(), 3);
    assert!(capped.contains("[showing 3 of "), "{capped}");

    let edited = ok(
        root,
        "edit_file",
        json!({"path":"data/big.log","old_string":"record 075000 payload","new_string":"record 075000 CHANGED"}),
    )
    .await;
    assert!(
        edited.starts_with("Edited data/big.log: 1 replacement at line 75000 (+1 -1)"),
        "{edited}"
    );
    assert!(edited.len() < 1024, "{}", edited.len());
}

#[tokio::test]
async fn unicode_paths_and_content_round_trip_through_every_tool() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let path = "документы/ファイル 🦀.txt";
    ok(root, "write_file", json!({"path":path,"content":"première ligne\n第二行 🦀\n"})).await;
    assert_eq!(ok(root, "glob", json!({"pattern":"*.txt"})).await, path);
    assert_eq!(ok(root, "list_files", json!({})).await, path);
    assert_eq!(
        ok(root, "search_content", json!({"query":"第二行"})).await,
        format!("{path}\n2:第二行 🦀")
    );
    ok(root, "edit_file", json!({"path":path,"old_string":"🦀","new_string":"🦀🦀"})).await;
    let patch = format!(
        "*** Begin Patch\n*** Update File: {path}\n*** Move to: 文書/moved.txt\n@@\n-première ligne\n+première ligne ✓\n*** End Patch\n"
    );
    ok(root, "apply_patch", json!({"patch":patch})).await;
    assert_eq!(
        std::fs::read_to_string(root.join("文書/moved.txt")).unwrap(),
        "première ligne ✓\n第二行 🦀🦀\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_cycles_and_escapes_cannot_trap_or_leak() {
    use std::os::unix::fs::symlink;

    let temp = workspace(&[("src/a.txt", b"needle\n")]);
    let outside = workspace(&[("secret.txt", b"needle secret\n")]);
    let root = temp.path();
    symlink(root, root.join("src/loop")).unwrap();
    symlink(outside.path(), root.join("escape")).unwrap();
    symlink(outside.path().join("secret.txt"), root.join("secret_link.txt")).unwrap();

    assert_eq!(ok(root, "glob", json!({"pattern":"*.txt"})).await, "src/a.txt");
    assert_eq!(ok(root, "list_files", json!({})).await, "src/a.txt");
    assert_eq!(ok(root, "search_content", json!({"query":"needle"})).await, "src/a.txt\n1:needle");

    for (tool, arguments) in [
        ("read_file", json!({"path":"secret_link.txt"})),
        ("read_file", json!({"path":"escape/secret.txt"})),
        ("edit_file", json!({"path":"secret_link.txt","old_string":"needle","new_string":"x"})),
        (
            "multi_edit",
            json!({"path":"escape/secret.txt","edits":[{"old_string":"needle","new_string":"x"}]}),
        ),
        ("write_file", json!({"path":"escape/new.txt","content":"x"})),
        ("write_file", json!({"path":"secret_link.txt","content":"x"})),
        ("search_content", json!({"query":"needle","path":"escape"})),
        ("glob", json!({"pattern":"*","path":"escape"})),
        ("list_files", json!({"path":"escape"})),
        (
            "apply_patch",
            json!({"patch":"*** Begin Patch\n*** Add File: escape/new.txt\n+x\n*** End Patch\n"}),
        ),
        (
            "apply_patch",
            json!({"patch":"*** Begin Patch\n*** Update File: src/a.txt\n*** Move to: escape/a.txt\n*** End Patch\n"}),
        ),
    ] {
        let output = err(root, tool, arguments).await;
        assert!(output.contains("escapes workspace"), "{tool}: {output}");
    }
    let listing =
        ok(root, "read_files", json!({"files":[{"path":"secret_link.txt"},{"path":"src/a.txt"}]}))
            .await;
    assert!(
        listing.contains("==> secret_link.txt <==\n[error: path escapes workspace"),
        "{listing}"
    );
    assert!(listing.ends_with("==> src/a.txt <==\n     1\tneedle"), "{listing}");
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "needle secret\n"
    );
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    assert!(root.join("src/a.txt").exists());
}

#[tokio::test]
async fn concurrent_writers_to_one_file_never_lose_an_update() {
    let lines: String = (0..30).map(|index| format!("item_{index:02} = 0\n")).collect();
    let temp = workspace(&[("state.txt", lines.as_bytes())]);
    let context = context(temp.path());
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..30 {
        let context = context.clone();
        tasks.spawn(async move {
            let old = format!("item_{index:02} = 0");
            let new = format!("item_{index:02} = 1");
            let result: Result<ToolOutput, _> = match index % 3 {
                0 => EditFile
                    .execute(json!({"path":"state.txt","old_string":old,"new_string":new}), &context)
                    .await,
                1 => MultiEdit
                    .execute(
                        json!({"path":"state.txt","edits":[{"old_string":old,"new_string":new}]}),
                        &context,
                    )
                    .await,
                _ => ApplyPatch
                    .execute(
                        json!({"patch":format!(
                            "*** Begin Patch\n*** Update File: state.txt\n@@\n-{old}\n+{new}\n*** End Patch\n"
                        )}),
                        &context,
                    )
                    .await,
            };
            result.map(|_| ())
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap().unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(temp.path().join("state.txt")).unwrap(),
        lines.replace("= 0", "= 1")
    );
    let leftovers: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "state.txt")
        .collect();
    assert!(leftovers.is_empty(), "temporary files left behind: {leftovers:?}");
}

#[tokio::test]
async fn outputs_never_exceed_the_budget_or_leak_absolute_paths() {
    let source: String =
        (0..400).map(|line| format!("let value_{line} = compute({line});\n")).collect();
    let temp = workspace(&[
        ("src/deep/module.rs", source.as_bytes()),
        ("src/other.rs", b"fn other() {}\n"),
    ]);
    let absolute = dunce::canonicalize(temp.path()).unwrap().display().to_string();
    let rewritten = source.replace("compute", "calculate");
    let patch = "*** Begin Patch\n*** Update File: src/other.rs\n@@\n-fn other() {}\n+fn another() {}\n*** End Patch\n";
    let calls: Vec<(Box<dyn Tool>, Value)> = vec![
        (Box::new(ReadFile), json!({"path":"src/deep/module.rs"})),
        (
            Box::new(ReadFiles),
            json!({"files":[{"path":"src/deep/module.rs"},{"path":"src/other.rs"}]}),
        ),
        (Box::new(SearchContent), json!({"query":"compute","context":2})),
        (Box::new(SearchContent), json!({"query":"nothing_matches_this"})),
        (Box::new(Glob), json!({"pattern":"**/*.rs"})),
        (Box::new(ListFiles), json!({})),
        (Box::new(WriteFile), json!({"path":"src/deep/module.rs","content":rewritten})),
        (
            Box::new(EditFile),
            json!({"path":"src/deep/module.rs","old_string":"calculate","new_string":"derive","replace_all":true}),
        ),
        (
            Box::new(MultiEdit),
            json!({"path":"src/deep/module.rs","edits":[{"old_string":"derive","new_string":"compute","replace_all":true}]}),
        ),
        (Box::new(ApplyPatch), json!({"patch":patch})),
    ];
    for budget in [0, 7, 40, 200, 1000, 128 * 1024] {
        std::fs::write(temp.path().join("src/deep/module.rs"), &source).unwrap();
        std::fs::write(temp.path().join("src/other.rs"), "fn other() {}\n").unwrap();
        let mut context = context(temp.path());
        context.max_output_bytes = budget;
        for (tool, arguments) in &calls {
            let name = tool.spec().name;
            let output = tool.execute(arguments.clone(), &context).await.unwrap_or_else(|error| {
                panic!("{name} failed with a {budget}-byte budget: {error}")
            });
            assert!(output.output.len() <= budget, "{name}: {} > {budget}", output.output.len());
            assert!(!output.output.contains(&absolute), "{name} leaked the workspace root");
            assert!(!output.structured.to_string().contains(&absolute), "{name} leaked the root");
        }
    }
}

#[tokio::test]
async fn errors_name_relative_paths_only() {
    let temp = workspace(&[("dir/file.txt", b"text\n")]);
    let absolute = dunce::canonicalize(temp.path()).unwrap().display().to_string();
    for (tool, arguments) in [
        ("read_file", json!({"path":"dir/missing.txt"})),
        ("read_file", json!({"path":"dir"})),
        ("edit_file", json!({"path":"dir/missing.txt","old_string":"a","new_string":"b"})),
        ("edit_file", json!({"path":"dir/file.txt","old_string":"absent","new_string":"b"})),
        ("multi_edit", json!({"path":"dir","edits":[{"old_string":"a","new_string":"b"}]})),
        ("write_file", json!({"path":"dir","content":"x"})),
        ("search_content", json!({"query":"x","path":"nowhere"})),
        ("glob", json!({"pattern":"*","path":"nowhere"})),
        ("list_files", json!({"path":"nowhere"})),
        (
            "apply_patch",
            json!({"patch":"*** Begin Patch\n*** Update File: dir/missing.txt\n@@\n-a\n+b\n*** End Patch\n"}),
        ),
        (
            "apply_patch",
            json!({"patch":"*** Begin Patch\n*** Add File: dir/file.txt\n+x\n*** End Patch\n"}),
        ),
    ] {
        let output = err(temp.path(), tool, arguments).await;
        assert!(!output.contains(&absolute), "{tool} leaked the workspace root: {output}");
        assert!(output.contains("dir") || output.contains("nowhere"), "{tool}: {output}");
    }
}
