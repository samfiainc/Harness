use tree_sitter::{Node, Parser};

const MAX_NAME_CHARS: usize = 240;
const MAX_TREE_DEPTH: usize = 128;

/// A Ruby definition extracted from source code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RubySymbol {
    /// One-based line number of the definition.
    pub line: usize,
    /// The definition category, such as `class`, `method`, or `constant`.
    pub kind: &'static str,
    /// The name qualified by its lexical module or class scope.
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum MethodKind {
    #[default]
    Instance,
    Class,
    Singleton,
}

impl MethodKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "method",
            Self::Class => "class method",
            Self::Singleton => "singleton method",
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Scope {
    name: String,
    method_kind: MethodKind,
}

/// Extract Ruby modules, classes, methods, and constants using Tree-sitter.
///
/// Instance methods use `method`, methods on `self` or a constant use `class method`, and methods
/// on other receivers use `singleton method`. Names are joined with `::`, matching the repository
/// map's qualified-name convention. Malformed source still yields definitions from valid syntax
/// nodes; invalid UTF-8 names and excessively deep subtrees are skipped.
#[must_use]
pub fn extract_ruby_symbols(source: &[u8]) -> Vec<RubySymbol> {
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_ruby::LANGUAGE.into()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let mut symbols = Vec::new();
    let mut pending = vec![(tree.root_node(), Scope::default(), 0_usize)];
    while let Some((node, scope, depth)) = pending.pop() {
        let mut child_scope = scope.clone();
        match node.kind() {
            "module" | "class" => {
                if let Some(name) =
                    node.child_by_field_name("name").and_then(|name| constant_path(name, source))
                {
                    let name = qualify(&scope.name, &name);
                    symbols.push(RubySymbol {
                        line: node.start_position().row + 1,
                        kind: if node.kind() == "module" { "module" } else { "class" },
                        name: name.clone(),
                    });
                    child_scope.name = name;
                    child_scope.method_kind = MethodKind::Instance;
                }
            }
            "singleton_class" => {
                if let Some(target) = node.child_by_field_name("value")
                    && let Some(target_name) = text(target, source)
                {
                    let is_self = target_name == "self";
                    child_scope.method_kind = if is_self || constant_path(target, source).is_some()
                    {
                        MethodKind::Class
                    } else {
                        MethodKind::Singleton
                    };
                    if !is_self {
                        child_scope.name = qualify(&scope.name, &target_name);
                    }
                }
            }
            "method" => {
                if let Some(name) =
                    node.child_by_field_name("name").and_then(|name| text(name, source))
                {
                    symbols.push(RubySymbol {
                        line: node.start_position().row + 1,
                        kind: scope.method_kind.as_str(),
                        name: qualify(&scope.name, &name),
                    });
                }
            }
            "singleton_method" => {
                if let Some(name) = singleton_method_name(node, &scope.name, source) {
                    let class_method = node.child_by_field_name("object").is_some_and(|object| {
                        text(object, source).is_some_and(|object| object == "self")
                            || constant_path(object, source).is_some()
                    });
                    symbols.push(RubySymbol {
                        line: node.start_position().row + 1,
                        kind: if class_method {
                            MethodKind::Class.as_str()
                        } else {
                            MethodKind::Singleton.as_str()
                        },
                        name,
                    });
                }
            }
            "assignment"
            | "command_assignment"
            | "operator_assignment"
            | "command_operator_assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    for name in assigned_constants(left, source) {
                        symbols.push(RubySymbol {
                            line: node.start_position().row + 1,
                            kind: "constant",
                            name: qualify(&scope.name, &name),
                        });
                    }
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
            pending.push((child, child_scope.clone(), depth + 1));
        }
    }
    symbols
}

fn singleton_method_name(node: Node<'_>, scope: &str, source: &[u8]) -> Option<String> {
    let name = text(node.child_by_field_name("name")?, source)?;
    let object = node.child_by_field_name("object")?;
    let object_name = text(object, source)?;
    let name = if object_name == "self" { name } else { format!("{object_name}::{name}") };
    Some(qualify(scope, &name))
}

fn assigned_constants(left: Node<'_>, source: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![(left, 0_usize)];
    while let Some((node, depth)) = pending.pop() {
        if let Some(name) = constant_path(node, source) {
            names.push(name);
            continue;
        }
        // A dynamic scope such as `factory()::NAME` does not establish a lexical constant path.
        // Do not mistake its final constant node for an unqualified assignment target.
        if node.kind() == "scope_resolution" {
            continue;
        }
        if depth >= MAX_TREE_DEPTH {
            continue;
        }
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor).collect::<Vec<_>>();
        for child in children.into_iter().rev() {
            pending.push((child, depth + 1));
        }
    }
    names
}

fn constant_path(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "constant" => text(node, source),
        "scope_resolution" => {
            let name = node.child_by_field_name("name")?;
            if name.kind() != "constant" {
                return None;
            }
            if let Some(scope) = node.child_by_field_name("scope") {
                constant_path(scope, source)?;
            }
            text(node, source)
        }
        _ => None,
    }
}

fn text(node: Node<'_>, source: &[u8]) -> Option<String> {
    let text = node.utf8_text(source).ok()?.trim();
    if text.is_empty() || text.chars().count() > MAX_NAME_CHARS {
        None
    } else {
        Some(text.to_owned())
    }
}

fn qualify(scope: &str, name: &str) -> String {
    if scope.is_empty() || name.starts_with("::") {
        name.to_owned()
    } else {
        format!("{scope}::{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definitions(source: &str) -> Vec<(usize, &'static str, String)> {
        extract_ruby_symbols(source.as_bytes())
            .into_iter()
            .map(|symbol| (symbol.line, symbol.kind, symbol.name))
            .collect()
    }

    #[test]
    fn extracts_namespaced_modules_classes_methods_and_constants() {
        let source = r#"module Billing
  VAT = 0.2

  class Client
    ENDPOINT = "https://example.test"

    def request(path)
    end

    def self.build = new

    class << self
      def configure
      end
    end
  end
end
"#;

        assert_eq!(
            definitions(source),
            vec![
                (1, "module", "Billing".into()),
                (2, "constant", "Billing::VAT".into()),
                (4, "class", "Billing::Client".into()),
                (5, "constant", "Billing::Client::ENDPOINT".into()),
                (7, "method", "Billing::Client::request".into()),
                (10, "class method", "Billing::Client::build".into()),
                (13, "class method", "Billing::Client::configure".into()),
            ]
        );
    }

    #[test]
    fn supports_compact_and_absolute_constant_paths() {
        let source = r#"module Admin::Users
  class ::Guest
    ROLES = %w[read].freeze
  end
end
::ROOT = true
Admin::Users::DEFAULT = :member
"#;

        assert_eq!(
            definitions(source),
            vec![
                (1, "module", "Admin::Users".into()),
                (2, "class", "::Guest".into()),
                (3, "constant", "::Guest::ROLES".into()),
                (6, "constant", "::ROOT".into()),
                (7, "constant", "Admin::Users::DEFAULT".into()),
            ]
        );
    }

    #[test]
    fn distinguishes_class_and_singleton_receivers() {
        let source = r#"class Router
  def Helpers.call(env)
  end

  def self.build
  end
end

def Router.call(env)
end

request = Object.new
def request.call
end

class << request
  def body
  end
end
"#;

        assert_eq!(
            definitions(source),
            vec![
                (1, "class", "Router".into()),
                (2, "class method", "Router::Helpers::call".into()),
                (5, "class method", "Router::build".into()),
                (9, "class method", "Router::call".into()),
                (13, "singleton method", "request::call".into()),
                (17, "singleton method", "request::body".into()),
            ]
        );
    }

    #[test]
    fn extracts_only_constant_assignment_targets() {
        let source = r#"class Config
  FIRST, SECOND = 1, 2
  Nested::THIRD, local = 3, 4
  retries = 5
  @timeout = 10
  FALLBACK ||= FIRST
  factory()::DYNAMIC = 6
end
"#;

        assert_eq!(
            definitions(source),
            vec![
                (1, "class", "Config".into()),
                (2, "constant", "Config::FIRST".into()),
                (2, "constant", "Config::SECOND".into()),
                (3, "constant", "Config::Nested::THIRD".into()),
                (6, "constant", "Config::FALLBACK".into()),
            ]
        );
    }

    #[test]
    fn supports_endless_methods_and_method_name_operators() {
        let source = r#"class Collection
  def [](index) = @items[index]
  def empty? = @items.empty?
  def size = @items.size
end
"#;

        assert_eq!(
            definitions(source),
            vec![
                (1, "class", "Collection".into()),
                (2, "method", "Collection::[]".into()),
                (3, "method", "Collection::empty?".into()),
                (4, "method", "Collection::size".into()),
            ]
        );
    }

    #[test]
    fn ignores_variables_and_invalid_utf8_without_panicking() {
        assert!(definitions("answer = 42\nvalue ||= 1\n").is_empty());

        let mut source = b"class Valid\n  def call\n  end\nend\n".to_vec();
        source.extend_from_slice(b"\xff");
        assert!(extract_ruby_symbols(&source).iter().any(|symbol| symbol.name == "Valid"));
    }
}
