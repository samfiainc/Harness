use std::{fs, path::Path};

use async_trait::async_trait;
use harness_core::ToolSpec;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use tree_sitter::{Node, Parser};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TREE_DEPTH: usize = 128;

pub struct RepositoryMap;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<String>,
    query: Option<String>,
    max_files: Option<usize>,
    max_symbols: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
}

impl Language {
    fn for_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rs" => Some(Self::Rust),
            "py" | "pyi" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            _ => None,
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        }
    }

    fn definition(self, node: Node<'_>) -> Option<(&'static str, Node<'_>)> {
        let (kind, field) = match (self, node.kind()) {
            (Self::Rust, "function_item") => ("function", "name"),
            (Self::Rust, "struct_item") => ("struct", "name"),
            (Self::Rust, "enum_item") => ("enum", "name"),
            (Self::Rust, "trait_item") => ("trait", "name"),
            (Self::Rust, "type_item") => ("type", "name"),
            (Self::Rust, "mod_item") => ("module", "name"),
            (Self::Rust, "const_item") => ("constant", "name"),
            (Self::Rust, "static_item") => ("static", "name"),
            (Self::Rust, "macro_definition") => ("macro", "name"),
            (Self::Rust, "impl_item") => ("impl", "type"),
            (Self::Python, "function_definition") => {
                let in_class = node
                    .parent()
                    .and_then(|parent| parent.parent())
                    .is_some_and(|parent| parent.kind() == "class_definition");
                (if in_class { "method" } else { "function" }, "name")
            }
            (Self::Python, "class_definition") => ("class", "name"),
            (Self::JavaScript | Self::TypeScript | Self::Tsx, "function_declaration") => {
                ("function", "name")
            }
            (Self::JavaScript | Self::TypeScript | Self::Tsx, "generator_function_declaration") => {
                ("generator", "name")
            }
            (Self::JavaScript | Self::TypeScript | Self::Tsx, "class_declaration") => {
                ("class", "name")
            }
            (Self::JavaScript | Self::TypeScript | Self::Tsx, "method_definition") => {
                ("method", "name")
            }
            (Self::TypeScript | Self::Tsx, "interface_declaration") => ("interface", "name"),
            (Self::TypeScript | Self::Tsx, "type_alias_declaration") => ("type", "name"),
            (Self::TypeScript | Self::Tsx, "enum_declaration") => ("enum", "name"),
            _ => return None,
        };
        Some((kind, node.child_by_field_name(field)?))
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Symbol {
    path: String,
    line: usize,
    kind: &'static str,
    name: String,
}

#[derive(Debug, Default)]
struct Scan {
    symbols: Vec<Symbol>,
    files: usize,
    file_limit_hit: bool,
    symbol_limit_hit: bool,
    cancelled: bool,
}

#[async_trait]
impl Tool for RepositoryMap {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "repository_map".into(),
            description: "Build a compact syntax-aware map of Rust, Python, JavaScript, and TypeScript definitions. Use this before reading many files.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative file or subtree" },
                    "query": { "type": "string", "description": "Optional case-insensitive qualified-name filter" },
                    "max_files": { "type": "integer", "minimum": 1, "maximum": 5000, "default": 500 },
                    "max_symbols": { "type": "integer", "minimum": 1, "maximum": 5000, "default": 1000 }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "repository_map")?;
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let root = context.workspace.root().to_path_buf();
        let max_files = args.max_files.unwrap_or(500).clamp(1, 5000);
        let max_symbols = args.max_symbols.unwrap_or(1000).clamp(1, 5000);
        let query = args.query.map(|query| query.to_lowercase());
        let cancellation = context.cancellation.clone();
        let scan = tokio::task::spawn_blocking(move || {
            scan_repository(&start, &root, max_files, max_symbols, query.as_deref(), &cancellation)
        })
        .await
        .map_err(|error| ToolError::Denied(format!("repository map task failed: {error}")))?;
        if scan.cancelled {
            return Err(ToolError::Cancelled);
        }
        Ok(format_map(scan, max_files, max_symbols, context.max_output_bytes))
    }
}

fn scan_repository(
    start: &Path,
    root: &Path,
    max_files: usize,
    max_symbols: usize,
    query: Option<&str>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Scan {
    let mut scan = Scan::default();
    let walker = WalkBuilder::new(start)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .build();
    'walk: for entry in walker {
        if cancellation.is_cancelled() {
            scan.cancelled = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(language) = Language::for_path(entry.path()) else { continue };
        if scan.files == max_files {
            scan.file_limit_hit = true;
            break;
        }
        if entry.metadata().map(|metadata| metadata.len() > MAX_SOURCE_FILE_BYTES).unwrap_or(true) {
            continue;
        }
        let Ok(source) = fs::read(entry.path()) else { continue };
        if source.contains(&0) {
            continue;
        }
        scan.files += 1;
        let path =
            crate::glob::relative_display(entry.path().strip_prefix(root).unwrap_or(entry.path()));
        for mut symbol in extract_symbols(language, &source) {
            if query.is_some_and(|query| !symbol.name.to_lowercase().contains(query)) {
                continue;
            }
            symbol.path.clone_from(&path);
            if scan.symbols.len() == max_symbols {
                scan.symbol_limit_hit = true;
                break 'walk;
            }
            scan.symbols.push(symbol);
        }
    }
    scan.symbols.sort_unstable_by(|left, right| {
        (&left.path, left.line, left.kind, &left.name).cmp(&(
            &right.path,
            right.line,
            right.kind,
            &right.name,
        ))
    });
    scan
}

fn extract_symbols(language: Language, source: &[u8]) -> Vec<Symbol> {
    let mut parser = Parser::new();
    if parser.set_language(&language.grammar()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else { return Vec::new() };
    let mut symbols = Vec::new();
    let mut pending = vec![(tree.root_node(), String::new(), 0_usize)];
    while let Some((node, scope, depth)) = pending.pop() {
        let mut child_scope = scope;
        if let Some((kind, name_node)) = language.definition(node)
            && let Ok(name) = name_node.utf8_text(source)
        {
            let name = name.trim();
            if !name.is_empty() && name.chars().count() <= 240 {
                let qualified = if child_scope.is_empty() {
                    name.to_owned()
                } else {
                    format!("{child_scope}::{name}")
                };
                symbols.push(Symbol {
                    path: String::new(),
                    line: node.start_position().row + 1,
                    kind,
                    name: qualified.clone(),
                });
                child_scope = qualified;
            }
        }
        if depth >= MAX_TREE_DEPTH {
            continue;
        }
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor).collect::<Vec<_>>();
        for child in children.into_iter().rev() {
            pending.push((child, child_scope.clone(), depth + 1));
        }
    }
    symbols
}

fn format_map(scan: Scan, max_files: usize, max_symbols: usize, max_bytes: usize) -> ToolOutput {
    let count = scan.symbols.len();
    let text = if scan.symbols.is_empty() {
        "No supported symbols found.".into()
    } else {
        scan.symbols
            .iter()
            .map(|symbol| {
                format!("{}:{} {} {}", symbol.path, symbol.line, symbol.kind, symbol.name)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (output, output_truncated) = truncate_utf8(&text, max_bytes);
    let truncated = scan.file_limit_hit || scan.symbol_limit_hit || output_truncated;
    ToolOutput::text(output)
        .with_structured(json!({
            "files_scanned": scan.files,
            "symbol_count": count,
            "file_limit": max_files,
            "symbol_limit": max_symbols,
            "file_limit_hit": scan.file_limit_hit,
            "symbol_limit_hit": scan.symbol_limit_hit,
            "truncated": truncated,
        }))
        .truncated(truncated)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    #[test]
    fn extracts_qualified_definitions_from_real_syntax() {
        let source = br#"
            pub struct Engine;
            impl Engine {
                pub fn start(&self) {}
            }
            fn helper() {}
        "#;
        let symbols = extract_symbols(Language::Rust, source);
        assert!(symbols.iter().any(|symbol| symbol.name == "Engine" && symbol.kind == "struct"));
        assert!(
            symbols
                .iter()
                .any(|symbol| symbol.name == "Engine::start" && symbol.kind == "function")
        );
        assert!(symbols.iter().any(|symbol| symbol.name == "helper"));
    }

    #[test]
    fn parses_typescript_interfaces_and_methods() {
        let source = br#"
            interface Client { request(): void }
            class HttpClient { request() {} }
            type Result = string;
        "#;
        let symbols = extract_symbols(Language::TypeScript, source);
        assert!(symbols.iter().any(|symbol| symbol.name == "Client" && symbol.kind == "interface"));
        assert!(symbols.iter().any(|symbol| symbol.name == "HttpClient::request"));
        assert!(symbols.iter().any(|symbol| symbol.name == "Result" && symbol.kind == "type"));
    }

    #[tokio::test]
    async fn respects_ignores_and_filters_qualified_names() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).await.unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored.py\n").await.unwrap();
        fs::write(temp.path().join("ignored.py"), "def hidden(): pass\n").await.unwrap();
        fs::write(temp.path().join("main.py"), "class Worker:\n    def run(self): pass\n")
            .await
            .unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RepositoryMap.execute(json!({"query":"worker"}), &context).await.unwrap();
        assert!(output.output.contains("class Worker"));
        assert!(output.output.contains("method Worker::run"));
        assert!(!output.output.contains("hidden"));
        assert_eq!(output.structured["files_scanned"], 1);
    }

    #[tokio::test]
    async fn symbol_limit_is_reported() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("main.py"), "def one(): pass\ndef two(): pass\n").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RepositoryMap.execute(json!({"max_symbols":1}), &context).await.unwrap();
        assert!(output.truncated);
        assert_eq!(output.structured["symbol_count"], 1);
        assert_eq!(output.structured["symbol_limit_hit"], true);
    }
}
