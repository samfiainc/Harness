//! Language-server definitions, discovery, and user configuration.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{LspError, roots::RootStrategy};

/// Workspace-relative location of the user's language-server configuration.
pub const CONFIG_RELATIVE_PATH: &str = ".harness/lsp.json";

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// One way of starting a server; a definition may list several alternatives.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LaunchCommand {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl LaunchCommand {
    fn new(command: &str, args: &[&str]) -> Self {
        Self { command: command.to_owned(), args: args.iter().map(|a| (*a).to_owned()).collect() }
    }
}

/// Everything needed to decide when to run a language server and how.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ServerDefinition {
    /// Stable identifier, also the key used in `.harness/lsp.json`.
    pub id: String,
    /// Launch alternatives in preference order; the first one found is used.
    pub launch: Vec<LaunchCommand>,
    /// Lower-case file extension (no dot) → LSP `languageId`.
    pub extensions: BTreeMap<String, String>,
    /// File or directory names that identify a project root.
    pub root_markers: Vec<String>,
    #[serde(default)]
    pub root_strategy: RootStrategy,
    /// Sent as `initializationOptions` in `initialize`.
    #[serde(default)]
    pub initialization_options: Option<Value>,
    /// Served to the server through `workspace/configuration`.
    #[serde(default)]
    pub settings: Option<Value>,
    /// Extra environment variables for the server process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
}

impl ServerDefinition {
    /// The `languageId` this server expects for `path`, if it handles the file.
    #[must_use]
    pub fn language_id(&self, path: &Path) -> Option<&str> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        self.extensions.get(&extension).map(String::as_str)
    }
}

/// A definition whose launch command was located on this machine.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedServer {
    pub definition: ServerDefinition,
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Locates server executables. Injectable so tests never depend on what is
/// installed on the machine running them.
pub trait CommandResolver: Send + Sync + 'static {
    /// Return the executable to run for `command`, or `None` when unavailable.
    fn resolve(&self, command: &str) -> Option<PathBuf>;
}

/// Resolves commands against a `PATH`-style list of directories.
#[derive(Clone, Debug)]
pub struct PathResolver {
    directories: Vec<PathBuf>,
    suffixes: Vec<OsString>,
}

impl PathResolver {
    /// Search the directories of the current process's `PATH`.
    #[must_use]
    pub fn from_env() -> Self {
        let directories =
            env::var_os("PATH").map(|path| env::split_paths(&path).collect()).unwrap_or_default();
        Self::with_directories(directories)
    }

    /// Search an explicit list of directories, in order.
    #[must_use]
    pub fn with_directories(directories: Vec<PathBuf>) -> Self {
        let suffixes = if cfg!(windows) {
            ["", ".exe", ".cmd", ".bat"].iter().map(OsString::from).collect()
        } else {
            vec![OsString::new()]
        };
        Self { directories, suffixes }
    }

    fn candidate(&self, base: &Path) -> Option<PathBuf> {
        self.suffixes.iter().find_map(|suffix| {
            let mut name = base.as_os_str().to_owned();
            name.push(suffix);
            let path = PathBuf::from(name);
            is_executable(&path).then_some(path)
        })
    }
}

impl CommandResolver for PathResolver {
    fn resolve(&self, command: &str) -> Option<PathBuf> {
        if command.is_empty() {
            return None;
        }
        let as_path = Path::new(command);
        if as_path.is_absolute() {
            return self.candidate(as_path);
        }
        if as_path.components().count() != 1 {
            // Relative paths would depend on the process working directory.
            return None;
        }
        self.directories
            .iter()
            .filter(|directory| directory.is_absolute())
            .find_map(|directory| self.candidate(&directory.join(command)))
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    metadata.is_file() && has_execute_permission(&metadata)
}

#[cfg(unix)]
fn has_execute_permission(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

/// Without permission bits, what can run is decided by the file extension, which
/// [`PathResolver::candidate`] has already applied.
#[cfg(not(unix))]
fn has_execute_permission(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// File extensions in user configuration: a list (language id taken from
/// `language_id`, or the extension itself) or an explicit map.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub enum ExtensionsConfig {
    List(Vec<String>),
    Map(BTreeMap<String, String>),
}

/// Per-server entry of `.harness/lsp.json`. Every field is optional: present
/// fields replace the built-in value, absent fields keep it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerOverride {
    pub disabled: Option<bool>,
    /// Program followed by its arguments.
    pub command: Option<Vec<String>>,
    pub extensions: Option<ExtensionsConfig>,
    pub language_id: Option<String>,
    pub root_markers: Option<Vec<String>>,
    pub root_strategy: Option<RootStrategy>,
    pub initialization_options: Option<Value>,
    pub settings: Option<Value>,
    pub env: Option<BTreeMap<String, String>>,
}

/// Parsed `.harness/lsp.json`.
///
/// ```json
/// {
///   "disabled": false,
///   "servers": {
///     "ruff": { "disabled": true },
///     "rust-analyzer": { "initialization_options": { "check": { "command": "clippy" } } },
///     "nil": { "command": ["nil"], "extensions": ["nix"], "root_markers": ["flake.nix"] }
///   }
/// }
/// ```
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LspConfig {
    /// Turns the whole LSP layer off.
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub servers: BTreeMap<String, ServerOverride>,
}

impl LspConfig {
    /// Parse configuration from JSON text.
    pub fn from_json(text: &str) -> Result<Self, LspError> {
        serde_json::from_str(text)
            .map_err(|error| LspError::Config(format!("invalid LSP configuration: {error}")))
    }

    /// Load a configuration file. A missing file is `Ok(None)`.
    pub fn load(path: &Path) -> Result<Option<Self>, LspError> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(LspError::Config(format!("cannot read {}: {error}", path.display())));
            }
        };
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err(LspError::Config(format!(
                "{} is {} bytes; the limit is {MAX_CONFIG_BYTES}",
                path.display(),
                metadata.len()
            )));
        }
        let text = std::fs::read_to_string(path).map_err(|error| {
            LspError::Config(format!("cannot read {}: {error}", path.display()))
        })?;
        Self::from_json(&text)
            .map(Some)
            .map_err(|error| LspError::Config(format!("{}: {error}", path.display())))
    }

    /// Load `<workspace_root>/.harness/lsp.json` if it exists.
    ///
    /// The file can name arbitrary commands to execute, so callers should only
    /// load it for workspaces the user trusts.
    pub fn load_from_workspace(workspace_root: &Path) -> Result<Option<Self>, LspError> {
        Self::load(&workspace_root.join(CONFIG_RELATIVE_PATH))
    }
}

/// The set of language servers Harness knows how to run.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerRegistry {
    definitions: Vec<ServerDefinition>,
    enabled: bool,
}

impl Default for ServerRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ServerRegistry {
    /// A registry without any servers.
    #[must_use]
    pub fn empty() -> Self {
        Self { definitions: Vec::new(), enabled: true }
    }

    /// The built-in server definitions.
    #[must_use]
    pub fn builtin() -> Self {
        Self { definitions: builtin_definitions(), enabled: true }
    }

    /// Built-in definitions with `<workspace_root>/.harness/lsp.json` applied.
    pub fn for_workspace(workspace_root: &Path) -> Result<Self, LspError> {
        let mut registry = Self::builtin();
        if let Some(config) = LspConfig::load_from_workspace(workspace_root)? {
            registry.apply_config(config)?;
        }
        Ok(registry)
    }

    /// Whether the LSP layer as a whole is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// All definitions, including disabled ones, in priority order.
    #[must_use]
    pub fn definitions(&self) -> &[ServerDefinition] {
        &self.definitions
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&ServerDefinition> {
        self.definitions.iter().find(|definition| definition.id == id)
    }

    /// Add a definition, replacing any existing one with the same id.
    pub fn insert(&mut self, definition: ServerDefinition) {
        match self.definitions.iter_mut().find(|existing| existing.id == definition.id) {
            Some(existing) => *existing = definition,
            None => self.definitions.push(definition),
        }
    }

    /// Merge user configuration over the current definitions.
    pub fn apply_config(&mut self, config: LspConfig) -> Result<(), LspError> {
        if config.disabled {
            self.enabled = false;
        }
        for (id, overrides) in config.servers {
            if id.trim().is_empty() {
                return Err(LspError::Config("server ids must not be empty".to_owned()));
            }
            let existing = self.get(&id).cloned();
            let definition = merge_override(&id, existing, overrides)?;
            self.insert(definition);
        }
        Ok(())
    }

    /// Enabled servers that handle `path`, in priority order.
    #[must_use]
    pub fn for_path(&self, path: &Path) -> Vec<&ServerDefinition> {
        if !self.enabled {
            return Vec::new();
        }
        self.definitions
            .iter()
            .filter(|definition| !definition.disabled && definition.language_id(path).is_some())
            .collect()
    }

    /// Locate the executable for `definition` using `resolver`.
    #[must_use]
    pub fn resolve(
        definition: &ServerDefinition,
        resolver: &dyn CommandResolver,
    ) -> Option<ResolvedServer> {
        definition.launch.iter().find_map(|launch| {
            resolver.resolve(&launch.command).map(|program| ResolvedServer {
                definition: definition.clone(),
                program,
                args: launch.args.clone(),
            })
        })
    }
}

fn merge_override(
    id: &str,
    existing: Option<ServerDefinition>,
    overrides: ServerOverride,
) -> Result<ServerDefinition, LspError> {
    let is_new = existing.is_none();
    let mut definition = existing.unwrap_or_else(|| ServerDefinition {
        id: id.to_owned(),
        launch: Vec::new(),
        extensions: BTreeMap::new(),
        root_markers: Vec::new(),
        root_strategy: RootStrategy::default(),
        initialization_options: None,
        settings: None,
        env: BTreeMap::new(),
        disabled: false,
    });

    if let Some(disabled) = overrides.disabled {
        definition.disabled = disabled;
    }
    if let Some(command) = overrides.command {
        let (program, args) = command
            .split_first()
            .filter(|(program, _)| !program.trim().is_empty())
            .ok_or_else(|| LspError::Config(format!("server `{id}`: `command` is empty")))?;
        definition.launch = vec![LaunchCommand { command: program.clone(), args: args.to_vec() }];
    }
    match overrides.extensions {
        Some(ExtensionsConfig::Map(map)) => {
            definition.extensions = map
                .into_iter()
                .map(|(ext, language)| (normalize_extension(&ext), language))
                .collect();
        }
        Some(ExtensionsConfig::List(list)) => {
            definition.extensions = list
                .iter()
                .map(|ext| {
                    let ext = normalize_extension(ext);
                    let language = overrides.language_id.clone().unwrap_or_else(|| ext.clone());
                    (ext, language)
                })
                .collect();
        }
        None => {
            if let Some(language) = &overrides.language_id {
                for value in definition.extensions.values_mut() {
                    value.clone_from(language);
                }
            }
        }
    }
    if let Some(markers) = overrides.root_markers {
        definition.root_markers = markers;
    }
    if let Some(strategy) = overrides.root_strategy {
        definition.root_strategy = strategy;
    }
    if let Some(options) = overrides.initialization_options {
        definition.initialization_options = Some(options);
    }
    if let Some(settings) = overrides.settings {
        definition.settings = Some(settings);
    }
    if let Some(variables) = overrides.env {
        definition.env = variables;
    }

    if definition.extensions.keys().any(String::is_empty) {
        return Err(LspError::Config(format!("server `{id}`: extensions must not be empty")));
    }
    if is_new && !definition.disabled {
        if definition.launch.is_empty() {
            return Err(LspError::Config(format!(
                "server `{id}` is not built in, so it needs a `command`"
            )));
        }
        if definition.extensions.is_empty() {
            return Err(LspError::Config(format!(
                "server `{id}` is not built in, so it needs `extensions`"
            )));
        }
    }
    Ok(definition)
}

fn normalize_extension(extension: &str) -> String {
    extension.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn definition(
    id: &str,
    launch: Vec<LaunchCommand>,
    extensions: &[(&str, &str)],
    root_markers: &[&str],
    root_strategy: RootStrategy,
) -> ServerDefinition {
    ServerDefinition {
        id: id.to_owned(),
        launch,
        extensions: extensions
            .iter()
            .map(|(ext, language)| ((*ext).to_owned(), (*language).to_owned()))
            .collect(),
        root_markers: root_markers.iter().map(|marker| (*marker).to_owned()).collect(),
        root_strategy,
        initialization_options: None,
        settings: None,
        env: BTreeMap::new(),
        disabled: false,
    }
}

fn builtin_definitions() -> Vec<ServerDefinition> {
    use RootStrategy::{Nearest, Outermost};

    let mut pyright = definition(
        "pyright",
        vec![
            LaunchCommand::new("basedpyright-langserver", &["--stdio"]),
            LaunchCommand::new("pyright-langserver", &["--stdio"]),
        ],
        &[("py", "python"), ("pyi", "python")],
        &[
            "pyproject.toml",
            "pyrightconfig.json",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
        Nearest,
    );
    // pyright only analyses on demand unless told which files matter.
    pyright.settings = Some(json!({
        "python": { "analysis": { "autoSearchPaths": true, "diagnosticMode": "openFilesOnly" } },
        "basedpyright": { "analysis": { "autoSearchPaths": true, "diagnosticMode": "openFilesOnly" } },
    }));

    let mut gopls = definition(
        "gopls",
        vec![LaunchCommand::new("gopls", &[])],
        &[("go", "go")],
        &["go.work", "go.mod"],
        Nearest,
    );
    gopls.settings = Some(json!({ "gopls": { "staticcheck": false } }));

    let mut lua = definition(
        "lua-language-server",
        vec![LaunchCommand::new("lua-language-server", &[])],
        &[("lua", "lua")],
        &[".luarc.json", ".luarc.jsonc", ".stylua.toml", "stylua.toml", "selene.toml"],
        Nearest,
    );
    lua.settings = Some(json!({ "Lua": { "telemetry": { "enable": false } } }));

    vec![
        definition(
            "rust-analyzer",
            vec![LaunchCommand::new("rust-analyzer", &[])],
            &[("rs", "rust")],
            &["Cargo.toml", "rust-project.json"],
            Outermost,
        ),
        definition(
            "typescript-language-server",
            vec![LaunchCommand::new("typescript-language-server", &["--stdio"])],
            &[
                ("ts", "typescript"),
                ("mts", "typescript"),
                ("cts", "typescript"),
                ("tsx", "typescriptreact"),
                ("js", "javascript"),
                ("mjs", "javascript"),
                ("cjs", "javascript"),
                ("jsx", "javascriptreact"),
            ],
            &["tsconfig.json", "jsconfig.json", "package.json"],
            Nearest,
        ),
        pyright,
        definition(
            "ruff",
            vec![LaunchCommand::new("ruff", &["server"])],
            &[("py", "python"), ("pyi", "python")],
            &["pyproject.toml", "ruff.toml", ".ruff.toml"],
            Nearest,
        ),
        gopls,
        definition(
            "clangd",
            vec![LaunchCommand::new("clangd", &["--background-index"])],
            &[
                ("c", "c"),
                ("h", "c"),
                ("cc", "cpp"),
                ("cpp", "cpp"),
                ("cxx", "cpp"),
                ("hh", "cpp"),
                ("hpp", "cpp"),
                ("hxx", "cpp"),
                ("m", "objective-c"),
                ("mm", "objective-cpp"),
            ],
            &["compile_commands.json", "compile_flags.txt", ".clangd", "CMakeLists.txt"],
            Outermost,
        ),
        definition(
            "jdtls",
            vec![LaunchCommand::new("jdtls", &[])],
            &[("java", "java")],
            &[
                "pom.xml",
                "build.gradle",
                "build.gradle.kts",
                "settings.gradle",
                "settings.gradle.kts",
                ".project",
            ],
            Outermost,
        ),
        lua,
        definition(
            "zls",
            vec![LaunchCommand::new("zls", &[])],
            &[("zig", "zig"), ("zon", "zig")],
            &["build.zig", "zls.json"],
            Nearest,
        ),
        definition(
            "ruby-lsp",
            vec![LaunchCommand::new("ruby-lsp", &[])],
            &[("rb", "ruby"), ("rake", "ruby"), ("gemspec", "ruby"), ("ru", "ruby")],
            &["Gemfile", ".ruby-version"],
            Nearest,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    /// Resolver that "finds" exactly the commands it was told about.
    struct Installed(&'static [&'static str]);

    impl CommandResolver for Installed {
        fn resolve(&self, command: &str) -> Option<PathBuf> {
            self.0.contains(&command).then(|| PathBuf::from("/fake/bin").join(command))
        }
    }

    fn ids(definitions: &[&ServerDefinition]) -> Vec<String> {
        definitions.iter().map(|definition| definition.id.clone()).collect()
    }

    #[test]
    fn builtin_registry_covers_the_expected_servers() {
        let registry = ServerRegistry::builtin();
        let all: Vec<&str> = registry.definitions().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            all,
            [
                "rust-analyzer",
                "typescript-language-server",
                "pyright",
                "ruff",
                "gopls",
                "clangd",
                "jdtls",
                "lua-language-server",
                "zls",
                "ruby-lsp"
            ]
        );
        for definition in registry.definitions() {
            assert!(!definition.launch.is_empty(), "{} has no launch command", definition.id);
            assert!(!definition.extensions.is_empty(), "{} has no extensions", definition.id);
            assert!(!definition.root_markers.is_empty(), "{} has no root markers", definition.id);
            assert!(!definition.disabled);
        }
        let markers = |id: &str| registry.get(id).unwrap().root_markers.clone();
        assert!(markers("rust-analyzer").contains(&"Cargo.toml".to_owned()));
        assert!(markers("typescript-language-server").contains(&"tsconfig.json".to_owned()));
        assert!(markers("pyright").contains(&"pyproject.toml".to_owned()));
        assert!(markers("gopls").contains(&"go.mod".to_owned()));
        assert!(markers("clangd").contains(&"compile_commands.json".to_owned()));
    }

    #[test]
    fn matches_servers_and_language_ids_by_extension() {
        let registry = ServerRegistry::builtin();
        assert_eq!(ids(&registry.for_path(Path::new("src/lib.rs"))), ["rust-analyzer"]);
        assert_eq!(ids(&registry.for_path(Path::new("app/main.py"))), ["pyright", "ruff"]);
        assert!(registry.for_path(Path::new("README.md")).is_empty());
        assert!(registry.for_path(Path::new("Makefile")).is_empty());

        let typescript = registry.get("typescript-language-server").unwrap();
        assert_eq!(typescript.language_id(Path::new("a/View.TSX")), Some("typescriptreact"));
        assert_eq!(typescript.language_id(Path::new("a/util.mjs")), Some("javascript"));
        assert_eq!(typescript.language_id(Path::new("a/lib.rs")), None);
        let clangd = registry.get("clangd").unwrap();
        assert_eq!(clangd.language_id(Path::new("x.hpp")), Some("cpp"));
        assert_eq!(clangd.language_id(Path::new("x.h")), Some("c"));
    }

    #[test]
    fn resolution_uses_the_first_available_launch_alternative() {
        let registry = ServerRegistry::builtin();
        let pyright = registry.get("pyright").unwrap();

        let based = ServerRegistry::resolve(pyright, &Installed(&["basedpyright-langserver"]));
        assert_eq!(based.unwrap().program, PathBuf::from("/fake/bin/basedpyright-langserver"));

        let plain = ServerRegistry::resolve(pyright, &Installed(&["pyright-langserver"])).unwrap();
        assert_eq!(plain.program, PathBuf::from("/fake/bin/pyright-langserver"));
        assert_eq!(plain.args, ["--stdio"]);

        assert!(ServerRegistry::resolve(pyright, &Installed(&[])).is_none());
    }

    #[test]
    fn config_can_disable_override_and_add_servers() {
        let mut registry = ServerRegistry::builtin();
        let config = LspConfig::from_json(
            r#"{
                "servers": {
                    "ruff": { "disabled": true },
                    "rust-analyzer": {
                        "command": ["ra-multiplex", "client"],
                        "initialization_options": { "check": { "command": "clippy" } },
                        "env": { "RA_LOG": "error" }
                    },
                    "nil": {
                        "command": ["nil"],
                        "extensions": [".Nix"],
                        "root_markers": ["flake.nix"],
                        "root_strategy": "outermost",
                        "settings": { "nil": { "formatting": null } }
                    },
                    "svelte": {
                        "command": ["svelteserver", "--stdio"],
                        "extensions": { "svelte": "svelte", "svx": "markdown" }
                    }
                }
            }"#,
        )
        .unwrap();
        registry.apply_config(config).unwrap();

        assert_eq!(ids(&registry.for_path(Path::new("main.py"))), ["pyright"]);

        let rust = registry.get("rust-analyzer").unwrap();
        assert_eq!(rust.launch, [LaunchCommand::new("ra-multiplex", &["client"])]);
        assert_eq!(rust.initialization_options, Some(json!({ "check": { "command": "clippy" } })));
        assert_eq!(rust.env.get("RA_LOG").map(String::as_str), Some("error"));
        // Untouched fields keep their built-in values.
        assert_eq!(rust.root_strategy, RootStrategy::Outermost);
        assert_eq!(rust.language_id(Path::new("lib.rs")), Some("rust"));

        let nil = registry.get("nil").unwrap();
        assert_eq!(nil.language_id(Path::new("flake.nix")), Some("nix"));
        assert_eq!(nil.root_strategy, RootStrategy::Outermost);
        assert_eq!(nil.root_markers, ["flake.nix"]);
        assert!(nil.settings.is_some());

        let svelte = registry.get("svelte").unwrap();
        assert_eq!(svelte.language_id(Path::new("post.svx")), Some("markdown"));
        assert!(registry.is_enabled());
    }

    #[test]
    fn language_id_override_applies_to_list_and_existing_extensions() {
        let mut registry = ServerRegistry::builtin();
        registry
            .apply_config(
                LspConfig::from_json(
                    r#"{ "servers": {
                        "deno": { "command": ["deno", "lsp"], "extensions": ["ts", "tsx"], "language_id": "typescript" },
                        "zls": { "language_id": "ziglang" }
                    } }"#,
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            registry.get("deno").unwrap().language_id(Path::new("a.tsx")),
            Some("typescript")
        );
        assert_eq!(registry.get("zls").unwrap().language_id(Path::new("a.zig")), Some("ziglang"));
    }

    #[test]
    fn global_disable_turns_every_server_off() {
        let mut registry = ServerRegistry::builtin();
        registry.apply_config(LspConfig::from_json(r#"{ "disabled": true }"#).unwrap()).unwrap();
        assert!(!registry.is_enabled());
        assert!(registry.for_path(Path::new("src/lib.rs")).is_empty());
    }

    #[test]
    fn rejects_invalid_configuration_with_actionable_messages() {
        let message = |json: &str| {
            let error = match LspConfig::from_json(json) {
                Ok(config) => ServerRegistry::builtin().apply_config(config).unwrap_err(),
                Err(error) => error,
            };
            error.to_string()
        };
        assert!(message("{ not json").contains("invalid LSP configuration"));
        assert!(message(r#"{ "serverz": {} }"#).contains("unknown field"));
        assert!(message(r#"{ "servers": { "x": { "cmd": [] } } }"#).contains("unknown field"));
        assert!(
            message(r#"{ "servers": { "x": { "extensions": ["x"] } } }"#).contains("`command`")
        );
        assert!(
            message(r#"{ "servers": { "x": { "command": ["x"] } } }"#).contains("`extensions`")
        );
        assert!(message(r#"{ "servers": { "gopls": { "command": [] } } }"#).contains("is empty"));
        assert!(
            message(r#"{ "servers": { "gopls": { "command": [" "] } } }"#).contains("is empty")
        );
        assert!(
            message(r#"{ "servers": { "x": { "command": ["x"], "extensions": ["."] } } }"#)
                .contains("must not be empty")
        );
        // A disabled, never-defined server is harmless and accepted.
        let mut registry = ServerRegistry::builtin();
        registry
            .apply_config(
                LspConfig::from_json(r#"{ "servers": { "x": { "disabled": true } } }"#).unwrap(),
            )
            .unwrap();
        assert!(registry.get("x").unwrap().disabled);
    }

    #[test]
    fn loads_configuration_from_the_workspace() {
        let temp = tempdir().unwrap();
        assert_eq!(LspConfig::load_from_workspace(temp.path()).unwrap(), None);
        assert_eq!(ServerRegistry::for_workspace(temp.path()).unwrap(), ServerRegistry::builtin());

        fs::create_dir(temp.path().join(".harness")).unwrap();
        let path = temp.path().join(CONFIG_RELATIVE_PATH);
        fs::write(&path, r#"{ "servers": { "gopls": { "disabled": true } } }"#).unwrap();
        let registry = ServerRegistry::for_workspace(temp.path()).unwrap();
        assert!(registry.for_path(Path::new("main.go")).is_empty());

        fs::write(&path, r#"{ "servers": 3 }"#).unwrap();
        let error = ServerRegistry::for_workspace(temp.path()).unwrap_err().to_string();
        assert!(error.contains("lsp.json"), "{error}");

        fs::write(&path, vec![b' '; (MAX_CONFIG_BYTES + 1) as usize]).unwrap();
        let error = LspConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("limit"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn path_resolver_finds_only_executable_files_in_order() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let make = |path: &Path, mode: u32| {
            fs::write(path, "#!/bin/sh\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        make(&first.join("tool"), 0o644); // present but not executable
        make(&second.join("tool"), 0o755);
        make(&second.join("other"), 0o755);
        fs::create_dir(first.join("dir-tool")).unwrap();

        let resolver = PathResolver::with_directories(vec![
            PathBuf::from("relative-dir"),
            first.clone(),
            second.clone(),
        ]);
        assert_eq!(resolver.resolve("tool"), Some(second.join("tool")));
        assert_eq!(resolver.resolve("other"), Some(second.join("other")));
        assert_eq!(resolver.resolve("dir-tool"), None);
        assert_eq!(resolver.resolve("missing"), None);
        assert_eq!(resolver.resolve(""), None);
        assert_eq!(resolver.resolve("second/tool"), None);
        let absolute = second.join("tool");
        assert_eq!(resolver.resolve(absolute.to_str().unwrap()), Some(absolute));
        assert_eq!(resolver.resolve(first.join("tool").to_str().unwrap()), None);
    }

    #[test]
    fn env_resolver_constructs_without_panicking() {
        let resolver = PathResolver::from_env();
        assert_eq!(resolver.resolve("harness-lsp-definitely-not-a-real-binary"), None);
    }
}
