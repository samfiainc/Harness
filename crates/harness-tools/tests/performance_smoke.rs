use std::fs;

use harness_tools::{
    EditFile, ListFiles, RepositoryMap, SearchContent, Tool, ToolContext, Workspace,
};
use serde_json::json;
use tempfile::tempdir;

#[tokio::test]
async fn synthetic_performance_workload_is_deterministic() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join(".git")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    fs::write(
        root.join("src/component.rs"),
        concat!(
            "pub struct Component;\n",
            "impl Component { pub fn run(&self) {} }\n",
            "pub fn describe() -> &'static str { \"benchmark_needle\" }\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/worker.py"),
        concat!(
            "class Worker:\n",
            "    def run(self):\n",
            "        return \"benchmark_needle\"\n",
            "def describe():\n",
            "    return 1\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/client.ts"),
        concat!(
            "export interface Client { run(): void; }\n",
            "export function describe(): string { return \"ordinary_text\"; }\n"
        ),
    )
    .unwrap();
    fs::write(root.join("src/atomic_edit.rs"), "const VALUE: &str = \"before\";\n").unwrap();

    let context = ToolContext::new(Workspace::new(root).unwrap());
    let search_arguments = json!({
        "query": "benchmark_needle",
        "case_sensitive": true,
        "max_results": 1000,
    });
    let first_search = SearchContent.execute(search_arguments.clone(), &context).await.unwrap();
    let second_search = SearchContent.execute(search_arguments, &context).await.unwrap();
    assert_eq!(first_search.output, second_search.output);
    assert_eq!(first_search.structured, second_search.structured);
    assert_eq!(first_search.structured["count"], 2);
    assert!(!first_search.truncated);

    let map_arguments = json!({"max_files": 5000, "max_symbols": 5000});
    let first_map = RepositoryMap.execute(map_arguments.clone(), &context).await.unwrap();
    let second_map = RepositoryMap.execute(map_arguments, &context).await.unwrap();
    assert_eq!(first_map.output, second_map.output);
    assert_eq!(first_map.structured, second_map.structured);
    assert_eq!(first_map.structured["files_scanned"], 4);
    assert_eq!(first_map.structured["symbol_count"], 10);
    assert!(!first_map.truncated);

    let list_arguments = json!({"limit": 5000});
    let first_listing = ListFiles.execute(list_arguments.clone(), &context).await.unwrap();
    let second_listing = ListFiles.execute(list_arguments, &context).await.unwrap();
    assert_eq!(first_listing.output, second_listing.output);
    assert_eq!(first_listing.structured, second_listing.structured);
    assert_eq!(
        first_listing.output.lines().collect::<Vec<_>>(),
        ["src/atomic_edit.rs", "src/client.ts", "src/component.rs", "src/worker.py"]
    );
    assert!(!first_listing.truncated);

    let edit_path = root.join("src/atomic_edit.rs");
    let edit_arguments = json!({
        "path": "src/atomic_edit.rs",
        "old_string": "before",
        "new_string": "after",
    });
    let first_edit = EditFile.execute(edit_arguments.clone(), &context).await.unwrap();
    assert_eq!(fs::read_to_string(&edit_path).unwrap(), "const VALUE: &str = \"after\";\n");
    fs::write(&edit_path, "const VALUE: &str = \"before\";\n").unwrap();
    let second_edit = EditFile.execute(edit_arguments, &context).await.unwrap();
    assert_eq!(first_edit.output, second_edit.output);
    assert_eq!(first_edit.structured, second_edit.structured);
    assert_eq!(first_edit.structured["replacements"], 1);
}
