//! Go symbol extraction for repository maps.

use tree_sitter::{Node, Parser};

const MAX_SOURCE_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SYMBOL_NAME_CHARS: usize = 240;
const MAX_TREE_DEPTH: usize = 128;

/// A named Go definition, using `::` to separate lexical scopes.
#[derive(Debug, Eq, PartialEq)]
pub struct Symbol {
    /// One-based line number of the declaration.
    pub line: usize,
    /// Definition category, such as `function`, `method`, or `constant`.
    pub kind: &'static str,
    /// Name qualified with its receiver or enclosing declaration where applicable.
    pub name: String,
}

/// Extract function, method, type, interface, and constant definitions from Go source.
///
/// Parsing and traversal are best-effort: invalid UTF-8 names, unsupported receivers, and
/// parser initialization failures are skipped rather than reported as errors. Sources larger
/// than 2 MiB are rejected before parsing.
pub fn extract_symbols(source: &[u8]) -> Vec<Symbol> {
    if source.len() > MAX_SOURCE_FILE_BYTES {
        return Vec::new();
    }
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_go::LANGUAGE.into()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let mut symbols = Vec::new();
    let mut pending = vec![(tree.root_node(), String::new(), 0_usize)];
    while let Some((node, scope, depth)) = pending.pop() {
        let mut child_scope = scope;
        if node.kind() == "const_spec" {
            let mut cursor = node.walk();
            for name_node in node.children_by_field_name("name", &mut cursor) {
                if let Some(name) = declaration_name(name_node, source) {
                    push_symbol(&mut symbols, node, "constant", qualify(&child_scope, name));
                }
            }
        } else if let Some((kind, name)) = definition(node, source, &child_scope) {
            push_symbol(&mut symbols, node, kind, name.clone());
            child_scope = name;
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

fn definition(node: Node<'_>, source: &[u8], scope: &str) -> Option<(&'static str, String)> {
    let name_node = node.child_by_field_name("name")?;
    let name = declaration_name(name_node, source)?;
    let (kind, qualified) = match node.kind() {
        "function_declaration" => ("function", qualify(scope, name)),
        "method_declaration" => {
            let receiver = receiver_type_name(node, source)?;
            ("method", format!("{receiver}::{name}"))
        }
        "type_spec" | "type_alias" => {
            let kind = if node
                .child_by_field_name("type")
                .is_some_and(|node| node.kind() == "interface_type")
            {
                "interface"
            } else {
                "type"
            };
            (kind, qualify(scope, name))
        }
        "method_elem" => ("method", qualify(scope, name)),
        _ => return None,
    };
    Some((kind, qualified))
}

fn receiver_type_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    let parameter =
        receiver.named_children(&mut cursor).find(|node| node.kind() == "parameter_declaration")?;
    let mut receiver_type = parameter.child_by_field_name("type")?;

    for _ in 0..MAX_TREE_DEPTH {
        match receiver_type.kind() {
            "pointer_type" | "parenthesized_type" => {
                receiver_type = receiver_type.named_child(0)?;
            }
            "generic_type" => {
                receiver_type = receiver_type.child_by_field_name("type")?;
            }
            "type_identifier" => {
                return declaration_name(receiver_type, source).map(str::to_owned);
            }
            "qualified_type" => {
                return receiver_type
                    .child_by_field_name("name")
                    .and_then(|node| declaration_name(node, source))
                    .map(str::to_owned);
            }
            _ => return None,
        }
    }
    None
}

fn declaration_name<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let name = node.utf8_text(source).ok()?.trim();
    (!name.is_empty() && name != "_" && name.chars().count() <= MAX_SYMBOL_NAME_CHARS)
        .then_some(name)
}

fn qualify(scope: &str, name: &str) -> String {
    if scope.is_empty() { name.to_owned() } else { format!("{scope}::{name}") }
}

fn push_symbol(symbols: &mut Vec<Symbol>, node: Node<'_>, kind: &'static str, name: String) {
    if name.chars().count() <= MAX_SYMBOL_NAME_CHARS {
        symbols.push(Symbol { line: node.start_position().row + 1, kind, name });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_symbol(symbols: &[Symbol], kind: &str, name: &str) {
        assert!(
            symbols.iter().any(|symbol| symbol.kind == kind && symbol.name == name),
            "missing {kind} {name} in {symbols:?}"
        );
    }

    #[test]
    fn extracts_functions_types_interfaces_and_grouped_constants() {
        let source = br#"
            package sample

            const Answer = 42
            const (
                First, Second = 1, 2
                Third
            )

            type Engine struct{}
            type Handle = Engine
            type Runner interface {
                Run() error
            }

            func Build() {}
        "#;
        let symbols = extract_symbols(source);

        assert_symbol(&symbols, "constant", "Answer");
        assert_symbol(&symbols, "constant", "First");
        assert_symbol(&symbols, "constant", "Second");
        assert_symbol(&symbols, "constant", "Third");
        assert_symbol(&symbols, "type", "Engine");
        assert_symbol(&symbols, "type", "Handle");
        assert_symbol(&symbols, "interface", "Runner");
        assert_symbol(&symbols, "method", "Runner::Run");
        assert_symbol(&symbols, "function", "Build");
    }

    #[test]
    fn qualifies_value_pointer_and_generic_receivers() {
        let source = br#"
            package sample

            type Engine struct{}
            func (e Engine) Stop() {}
            func (*Engine) Start() {}

            type Pair[A, B any] struct{}
            func (p Pair[A, B]) Swap() {}
            func (p *Pair[A, B]) Clear() {}
        "#;
        let symbols = extract_symbols(source);

        assert_symbol(&symbols, "method", "Engine::Stop");
        assert_symbol(&symbols, "method", "Engine::Start");
        assert_symbol(&symbols, "method", "Pair::Swap");
        assert_symbol(&symbols, "method", "Pair::Clear");
    }

    #[test]
    fn qualifies_declarations_nested_in_functions() {
        let source = br#"
            package sample

            func Build() {
                const Local = 1
                type Result struct{}
            }
        "#;
        let symbols = extract_symbols(source);

        assert_symbol(&symbols, "function", "Build");
        assert_symbol(&symbols, "constant", "Build::Local");
        assert_symbol(&symbols, "type", "Build::Result");
        let build = symbols.iter().find(|symbol| symbol.name == "Build").unwrap();
        assert_eq!(build.line, 4);
    }

    #[test]
    fn rejects_sources_over_the_size_limit_before_parsing() {
        let mut source = b"package sample\nfunc IncludedWithoutTheLimit() {}\n".to_vec();
        source.resize(MAX_SOURCE_FILE_BYTES + 1, b' ');

        assert!(extract_symbols(&source).is_empty());
    }

    #[test]
    fn stops_traversal_at_the_depth_limit() {
        let mut source = String::from("package sample\nfunc Outer() {\nconst Kept = 1\n");
        for _ in 0..MAX_TREE_DEPTH {
            source.push_str("if true {\n");
        }
        source.push_str("const TooDeep = 2\n");
        for _ in 0..MAX_TREE_DEPTH {
            source.push_str("}\n");
        }
        source.push_str("}\n");

        let symbols = extract_symbols(source.as_bytes());
        assert_symbol(&symbols, "function", "Outer");
        assert_symbol(&symbols, "constant", "Outer::Kept");
        assert!(!symbols.iter().any(|symbol| symbol.name.ends_with("TooDeep")));
    }

    #[test]
    fn skips_names_over_the_character_limit() {
        let long_name = "é".repeat(MAX_SYMBOL_NAME_CHARS + 1);
        let source = format!("package sample\nfunc {long_name}() {{}}\nconst Kept = 1\n");

        let symbols = extract_symbols(source.as_bytes());
        assert_eq!(symbols.len(), 1);
        assert_symbol(&symbols, "constant", "Kept");
    }
}
