//! Java symbol extraction for repository maps.

use tree_sitter::{Node, Parser};

const MAX_SYMBOL_NAME_CHARS: usize = 240;
const MAX_TREE_DEPTH: usize = 128;

/// A Java definition with its one-based source line and qualified name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JavaSymbol {
    pub line: usize,
    pub kind: &'static str,
    pub name: String,
}

/// Extract Java type and executable definitions in source order.
///
/// Package, type, and member components are separated by `::`, matching the
/// repository map's qualified-name format. Both regular and compact record
/// constructors are included.
pub fn extract_symbols(source: &[u8]) -> Vec<JavaSymbol> {
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_java::LANGUAGE.into()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let root = tree.root_node();
    let package = {
        let mut cursor = root.walk();
        root.named_children(&mut cursor)
            .find(|node| node.kind() == "package_declaration")
            .and_then(|node| package_name(node, source))
            .unwrap_or_default()
    };
    let mut symbols = Vec::new();
    let mut pending = vec![(root, package, 0_usize)];
    while let Some((node, scope, depth)) = pending.pop() {
        let mut child_scope = scope;
        if let Some((kind, name_node)) = definition(node)
            && let Ok(name) = name_node.utf8_text(source)
        {
            let name = name.trim();
            if !name.is_empty() && name.chars().count() <= MAX_SYMBOL_NAME_CHARS {
                let qualified = if child_scope.is_empty() {
                    name.to_owned()
                } else {
                    format!("{child_scope}::{name}")
                };
                symbols.push(JavaSymbol {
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

fn definition(node: Node<'_>) -> Option<(&'static str, Node<'_>)> {
    let kind = match node.kind() {
        "class_declaration" => "class",
        "interface_declaration" => "interface",
        "enum_declaration" => "enum",
        "record_declaration" => "record",
        "constructor_declaration" | "compact_constructor_declaration" => "constructor",
        "method_declaration" => "method",
        _ => return None,
    };
    Some((kind, node.child_by_field_name("name")?))
}

fn package_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    let name = node
        .named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "identifier" | "scoped_identifier"))?
        .utf8_text(source)
        .ok()?
        .trim();
    if name.is_empty() || name.chars().count() > MAX_SYMBOL_NAME_CHARS {
        return None;
    }
    Some(name.replace('.', "::"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simplified(source: &[u8]) -> Vec<(usize, &'static str, String)> {
        extract_symbols(source)
            .into_iter()
            .map(|symbol| (symbol.line, symbol.kind, symbol.name))
            .collect()
    }

    #[test]
    fn extracts_types_constructors_and_methods_with_package_names() {
        let source = br#"package com.example;

public class Widget {
    public Widget() {}
    public String render() { return "widget"; }
}

interface Repository {
    void save();
}

enum Level {
    LOW;
    Level() {}
    String label() { return "low"; }
}

record Point(int x, int y) {
    Point {
        if (x < 0) throw new IllegalArgumentException();
    }
    int sum() { return x + y; }
}
"#;

        assert_eq!(
            simplified(source),
            vec![
                (3, "class", "com::example::Widget".into()),
                (4, "constructor", "com::example::Widget::Widget".into()),
                (5, "method", "com::example::Widget::render".into()),
                (8, "interface", "com::example::Repository".into()),
                (9, "method", "com::example::Repository::save".into()),
                (12, "enum", "com::example::Level".into()),
                (14, "constructor", "com::example::Level::Level".into()),
                (15, "method", "com::example::Level::label".into()),
                (18, "record", "com::example::Point".into()),
                (19, "constructor", "com::example::Point::Point".into()),
                (22, "method", "com::example::Point::sum".into()),
            ]
        );
    }

    #[test]
    fn qualifies_nested_types_and_regular_record_constructors() {
        let source = br#"class Outer {
    static class Inner {
        Inner() {}
        void run() {}
    }

    interface Callback {
        void call();
    }
}

record Range(int start, int end) {
    Range(int start, int end) {
        this.start = start;
        this.end = end;
    }
}
"#;

        let symbols = simplified(source);
        assert!(symbols.contains(&(1, "class", "Outer".into())));
        assert!(symbols.contains(&(2, "class", "Outer::Inner".into())));
        assert!(symbols.contains(&(3, "constructor", "Outer::Inner::Inner".into())));
        assert!(symbols.contains(&(4, "method", "Outer::Inner::run".into())));
        assert!(symbols.contains(&(7, "interface", "Outer::Callback".into())));
        assert!(symbols.contains(&(8, "method", "Outer::Callback::call".into())));
        assert!(symbols.contains(&(12, "record", "Range".into())));
        assert!(symbols.contains(&(13, "constructor", "Range::Range".into())));
    }

    #[test]
    fn preserves_overloads_and_unicode_identifiers() {
        let source = "class Café {\n    void naïve() {}\n    void naïve(String value) {}\n}\n";

        assert_eq!(
            simplified(source.as_bytes()),
            vec![
                (1, "class", "Café".into()),
                (2, "method", "Café::naïve".into()),
                (3, "method", "Café::naïve".into()),
            ]
        );
    }

    #[test]
    fn ignores_non_definitions_and_handles_empty_source() {
        let source = br#"package demo;

class FieldsOnly {
    private int count;
    static { System.out.println("initialized"); }
}
"#;

        assert_eq!(simplified(source), vec![(3, "class", "demo::FieldsOnly".into())]);
        assert!(extract_symbols(b"").is_empty());
    }
}
