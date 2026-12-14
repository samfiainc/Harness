//! C and C++ symbol extraction for repository maps.

use std::{collections::HashSet, path::Path};

use tree_sitter::{Node, Parser};

const MAX_TREE_DEPTH: usize = 128;
const MAX_SYMBOL_NAME_CHARS: usize = 240;

/// A C-family language supported by the repository map.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    C,
    Cpp,
}

impl Language {
    /// Select a grammar from a source file extension.
    pub fn for_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "c" => Some(Self::C),
            "C" | "c++" | "cc" | "cpp" | "cxx" | "h" | "h++" | "hh" | "hpp" | "hxx" => {
                Some(Self::Cpp)
            }
            _ => None,
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        }
    }
}

/// A source symbol with its qualified lexical name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Symbol {
    pub line: usize,
    pub kind: &'static str,
    pub name: String,
}

/// Extract C or C++ definitions in source order.
///
/// Malformed source still yields symbols from the parts Tree-sitter can parse. Anonymous and
/// forward declarations are omitted, as are names that are not valid UTF-8 or are unusually long.
pub fn extract_symbols(language: Language, source: &[u8]) -> Vec<Symbol> {
    let mut parser = Parser::new();
    if parser.set_language(&language.grammar()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let mut symbols = Vec::new();
    let mut types = HashSet::new();
    let mut pending = vec![(tree.root_node(), String::new(), false, 0_usize)];
    while let Some((node, scope, type_scope, depth)) = pending.pop() {
        let mut child_scope = scope.clone();
        let mut child_type_scope = type_scope;
        match node.kind() {
            "namespace_definition" => {
                if let Some(name) = named_node(node, source) {
                    let qualified = qualify(&scope, &name);
                    push_symbol(&mut symbols, node, "namespace", qualified.clone());
                    child_scope = qualified;
                    child_type_scope = false;
                }
            }
            "struct_specifier" | "class_specifier"
                if node.child_by_field_name("body").is_some() =>
            {
                if let Some(name) = named_node(node, source) {
                    let qualified = qualify(&scope, &name);
                    let kind = if node.kind() == "struct_specifier" { "struct" } else { "class" };
                    push_symbol(&mut symbols, node, kind, qualified.clone());
                    types.insert(without_template_arguments(&qualified));
                    child_scope = qualified;
                    child_type_scope = true;
                }
            }
            "enum_specifier" if node.child_by_field_name("body").is_some() => {
                if let Some(name) = named_node(node, source) {
                    push_symbol(&mut symbols, node, "enum", qualify(&scope, &name));
                }
            }
            "function_definition" => {
                if let Some(name_node) = function_name_node(node)
                    && let Some(name) = function_name_text(name_node, source)
                {
                    let qualified = qualify(&scope, &name);
                    let is_method = type_scope
                        || explicit_qualifier(name_node, source).is_some_and(|qualifier| {
                            let qualifier = qualify(&scope, &qualifier);
                            types.contains(&without_template_arguments(&qualifier))
                        });
                    push_symbol(
                        &mut symbols,
                        node,
                        if is_method { "method" } else { "function" },
                        qualified,
                    );
                }
            }
            _ => {}
        }

        if depth >= MAX_TREE_DEPTH {
            continue;
        }
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor).collect::<Vec<_>>();
        for child in children.into_iter().rev() {
            pending.push((child, child_scope.clone(), child_type_scope, depth + 1));
        }
    }
    symbols
}

fn named_node(node: Node<'_>, source: &[u8]) -> Option<String> {
    node.child_by_field_name("name").and_then(|name| node_text(name, source))
}

fn node_text(node: Node<'_>, source: &[u8]) -> Option<String> {
    let text = node.utf8_text(source).ok()?.trim();
    if text.is_empty() || text.chars().count() > MAX_SYMBOL_NAME_CHARS {
        return None;
    }
    Some(text.to_owned())
}

fn function_name_node(node: Node<'_>) -> Option<Node<'_>> {
    let mut current = node.child_by_field_name("declarator")?;
    for _ in 0..MAX_TREE_DEPTH {
        match current.kind() {
            "function_declarator" => current = current.child_by_field_name("declarator")?,
            "pointer_declarator" | "reference_declarator" | "parenthesized_declarator" => {
                current = declarator_child(current)?;
            }
            "identifier"
            | "field_identifier"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name"
            | "operator_cast"
            | "template_function"
            | "template_method" => {
                return Some(current);
            }
            _ => return None,
        }
    }
    None
}

fn declarator_child(node: Node<'_>) -> Option<Node<'_>> {
    if let Some(child) = node.child_by_field_name("declarator") {
        return Some(child);
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|child| {
        matches!(
            child.kind(),
            "function_declarator"
                | "pointer_declarator"
                | "reference_declarator"
                | "parenthesized_declarator"
                | "identifier"
                | "field_identifier"
                | "qualified_identifier"
                | "destructor_name"
                | "operator_name"
                | "operator_cast"
                | "template_function"
                | "template_method"
        )
    })
}

fn function_name_text(name: Node<'_>, source: &[u8]) -> Option<String> {
    let unqualified = unqualified_name_node(name)?;
    let terminal = if unqualified.kind() == "operator_cast" {
        conversion_operator_text(unqualified, source)?
    } else {
        node_text(unqualified, source)?
    };
    if unqualified == name {
        return Some(terminal);
    }

    let prefix = source.get(name.start_byte()..unqualified.start_byte())?;
    let prefix = std::str::from_utf8(prefix).ok()?.trim();
    Some(format!("{prefix}{terminal}"))
}

fn unqualified_name_node(mut name: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..MAX_TREE_DEPTH {
        if name.kind() != "qualified_identifier" {
            return Some(name);
        }
        name = name.child_by_field_name("name")?;
    }
    None
}

fn conversion_operator_text(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut end = node.end_byte();
    let mut current = node.child_by_field_name("declarator");
    for _ in 0..MAX_TREE_DEPTH {
        let Some(declarator) = current else {
            break;
        };
        if declarator.kind() == "abstract_function_declarator" {
            end = declarator.start_byte();
            break;
        }
        current = declarator.child_by_field_name("declarator");
    }
    let text = std::str::from_utf8(source.get(node.start_byte()..end)?).ok()?.trim();
    if text.is_empty() || text.chars().count() > MAX_SYMBOL_NAME_CHARS {
        return None;
    }
    Some(text.to_owned())
}

fn explicit_qualifier(name: Node<'_>, source: &[u8]) -> Option<String> {
    if name.kind() != "qualified_identifier" {
        return None;
    }
    let unqualified = unqualified_name_node(name)?;
    let prefix = source.get(name.start_byte()..unqualified.start_byte())?;
    let qualifier = std::str::from_utf8(prefix).ok()?.trim();
    Some(qualifier.trim_end_matches("::").trim().to_owned())
}

fn without_template_arguments(name: &str) -> String {
    let mut depth = 0_usize;
    let mut result = String::with_capacity(name.len());
    for character in name.chars() {
        match character {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => result.push(character),
            _ => {}
        }
    }
    result
}

fn qualify(scope: &str, name: &str) -> String {
    let name = name.trim();
    if let Some(global) = name.strip_prefix("::") {
        return global.trim_start().to_owned();
    }
    if scope.is_empty() || name.starts_with(&format!("{scope}::")) {
        name.to_owned()
    } else {
        format!("{scope}::{name}")
    }
}

fn push_symbol(symbols: &mut Vec<Symbol>, node: Node<'_>, kind: &'static str, name: String) {
    if !name.is_empty() && name.chars().count() <= MAX_SYMBOL_NAME_CHARS {
        symbols.push(Symbol { line: node.start_position().row + 1, kind, name });
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Language, extract_symbols};

    #[test]
    fn recognizes_c_and_cpp_extensions() {
        assert_eq!(Language::for_path(Path::new("source.c")), Some(Language::C));
        assert_eq!(Language::for_path(Path::new("source.cpp")), Some(Language::Cpp));
        assert_eq!(Language::for_path(Path::new("header.h")), Some(Language::Cpp));
        assert_eq!(Language::for_path(Path::new("source.rs")), None);
    }

    #[test]
    fn extracts_c_definitions_and_pointer_returning_functions() {
        let source = br#"
struct Engine;
struct Engine { int cylinders; };
enum State { stopped, running };
typedef struct { int hidden; } Anonymous;
static struct Engine *make_engine(void) { return 0; }
int compute(int value) { return value; }
"#;

        let symbols = extract_symbols(Language::C, source);
        let actual = symbols
            .iter()
            .map(|symbol| (symbol.line, symbol.kind, symbol.name.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                (3, "struct", "Engine"),
                (4, "enum", "State"),
                (6, "function", "make_engine"),
                (7, "function", "compute"),
            ]
        );
    }

    #[test]
    fn qualifies_namespaces_types_and_inline_methods() {
        let source = br#"
namespace outer { namespace inner {
class Engine {
public:
    Engine() {}
    ~Engine() {}
    void start() {}
};
enum class State { stopped, running };
void free_function() {}
}}
"#;

        let symbols = extract_symbols(Language::Cpp, source);
        let actual =
            symbols.iter().map(|symbol| (symbol.kind, symbol.name.as_str())).collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                ("namespace", "outer"),
                ("namespace", "outer::inner"),
                ("class", "outer::inner::Engine"),
                ("method", "outer::inner::Engine::Engine"),
                ("method", "outer::inner::Engine::~Engine"),
                ("method", "outer::inner::Engine::start"),
                ("enum", "outer::inner::State"),
                ("function", "outer::inner::free_function"),
            ]
        );
    }

    #[test]
    fn extracts_function_pointer_returning_functions() {
        let source = br#"
int apply(int value) { return value; }
int (*select_handler(int kind))(int) { return kind ? apply : 0; }
"#;

        let symbols = extract_symbols(Language::C, source);
        let actual =
            symbols.iter().map(|symbol| (symbol.kind, symbol.name.as_str())).collect::<Vec<_>>();
        assert_eq!(actual, vec![("function", "apply"), ("function", "select_handler")]);
    }

    #[test]
    fn distinguishes_out_of_line_methods_from_namespace_functions() {
        let source = br#"
namespace ns {
class Engine { public: void start(); };
void helper();
}
void ns::Engine::start() {}
void ns::helper() {}
"#;

        let symbols = extract_symbols(Language::Cpp, source);
        let actual =
            symbols.iter().map(|symbol| (symbol.kind, symbol.name.as_str())).collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                ("namespace", "ns"),
                ("class", "ns::Engine"),
                ("method", "ns::Engine::start"),
                ("function", "ns::helper"),
            ]
        );
    }

    #[test]
    fn qualifies_out_of_line_template_methods() {
        let source = br#"
template <typename T> class Box {
public:
    Box() {}
    T value() const { return T{}; }
};
template <typename T> Box<T>::Box() {}
template <typename T> T Box<T>::value() const { return T{}; }
"#;

        let symbols = extract_symbols(Language::Cpp, source);
        let actual =
            symbols.iter().map(|symbol| (symbol.kind, symbol.name.as_str())).collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                ("class", "Box"),
                ("method", "Box::Box"),
                ("method", "Box::value"),
                ("method", "Box<T>::Box"),
                ("method", "Box<T>::value"),
            ]
        );
    }

    #[test]
    fn extracts_operator_methods_and_nested_namespaces() {
        let source = br#"
namespace outer::inner {
struct Stream {
    bool operator==(const Stream &other) const { return this == &other; }
    operator bool() const;
};
Stream::operator bool() const { return true; }
}
"#;

        let symbols = extract_symbols(Language::Cpp, source);
        let actual =
            symbols.iter().map(|symbol| (symbol.kind, symbol.name.as_str())).collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                ("namespace", "outer::inner"),
                ("struct", "outer::inner::Stream"),
                ("method", "outer::inner::Stream::operator=="),
                ("method", "outer::inner::Stream::operator bool"),
            ]
        );
    }
}
