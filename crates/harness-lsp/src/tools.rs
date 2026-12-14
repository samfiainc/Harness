//! Model-facing tools backed by an [`LspManager`].
//!
//! Lines and columns are one-based and columns count characters, matching
//! what the model sees in file listings. Every position-taking tool also
//! accepts a `symbol` name (with an optional `line` hint) instead of an exact
//! column, because models are far better at naming an identifier than at
//! counting columns.

use std::{future::Future, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use harness_core::ToolSpec;
use harness_tools::{SharedTool, Tool, ToolContext, ToolError, ToolOutput};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    FileDiagnostic, FileLocation, FilePosition, Listing, LspError, LspManager, Severity,
    display_path,
    model::{bounded_lines, single_line},
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

/// All LSP tools, sharing one manager.
pub fn lsp_tools(manager: Arc<LspManager>) -> Vec<SharedTool> {
    vec![
        Arc::new(LspDiagnostics::new(Arc::clone(&manager))),
        Arc::new(LspDefinition::new(Arc::clone(&manager))),
        Arc::new(LspReferences::new(Arc::clone(&manager))),
        Arc::new(LspHover::new(Arc::clone(&manager))),
        Arc::new(LspSymbols::new(Arc::clone(&manager))),
        Arc::new(LspRename::new(manager)),
    ]
}

macro_rules! lsp_tool {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        pub struct $name {
            manager: Arc<LspManager>,
        }

        impl $name {
            #[must_use]
            pub fn new(manager: Arc<LspManager>) -> Self {
                Self { manager }
            }
        }
    };
}

lsp_tool!(
    /// `lsp_diagnostics`: compiler and linter diagnostics for a file or the workspace.
    LspDiagnostics
);
lsp_tool!(
    /// `lsp_definition`: definition, type definition, or implementations of a symbol.
    LspDefinition
);
lsp_tool!(
    /// `lsp_references`: every reference to a symbol.
    LspReferences
);
lsp_tool!(
    /// `lsp_hover`: type signature and documentation of a symbol.
    LspHover
);
lsp_tool!(
    /// `lsp_symbols`: a file's outline, or a workspace-wide symbol search.
    LspSymbols
);
lsp_tool!(
    /// `lsp_rename`: preview of a semantic rename. Never modifies files.
    LspRename
);

/// The position properties shared by the symbol-oriented tools.
fn position_properties() -> Value {
    json!({
        "path": { "type": "string", "description": "Workspace-relative path of the source file" },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
        "column": {
            "type": "integer",
            "minimum": 1,
            "description": "1-based column, counted in characters. Optional when `symbol` is given"
        },
        "symbol": {
            "type": "string",
            "description": "Name of the identifier to look up. It is located on `line` (or the nearest line containing it), so no column is needed"
        }
    })
}

fn schema(mut properties: Value, extra: Value, required: &[&str]) -> Value {
    if let (Some(properties), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
        properties.extend(extra.clone());
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticsArgs {
    path: Option<String>,
    severity: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for LspDiagnostics {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_diagnostics".into(),
            description: "Get compiler and linter diagnostics from the language server. With a \
                          file `path` the file is re-checked as it is on disk and its current \
                          diagnostics are returned. With a directory, or without `path`, the \
                          diagnostics already known for files in it are listed. Each line is \
                          `path:line:col severity [source code] message`."
                .into(),
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Workspace-relative file or directory. Omit for the whole workspace" },
                    "severity": {
                        "type": "string",
                        "enum": ["error", "warning", "info", "hint"],
                        "default": "warning",
                        "description": "Least severe level to include"
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT }
                }),
                json!({}),
                &[],
            ),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_diagnostics";
        let args: DiagnosticsArgs = arguments(value, TOOL)?;
        let threshold = match args.severity.as_deref() {
            None => Severity::Warning,
            Some(name) => Severity::parse(name).ok_or_else(|| {
                ToolError::invalid(
                    TOOL,
                    format!("unknown severity `{name}`; use error, warning, info, or hint"),
                )
            })?,
        };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let target = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let root = self.manager.workspace_root().to_path_buf();

        let (scope, mut diagnostics, notes) = if target.is_dir() {
            let all =
                cancellable(context, async { Ok(self.manager.all_diagnostics().await) }).await;
            let all = match all {
                Ok(all) => all,
                Err(error) => return soften(TOOL, error),
            };
            let scope = match context.workspace.display_path(&target) {
                shown if shown.is_empty() => "the workspace".to_owned(),
                shown => shown,
            };
            // The manager reports canonical paths.
            let real = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
            let diagnostics: Vec<FileDiagnostic> = all
                .into_iter()
                .filter(|(path, _)| path.starts_with(&real))
                .flat_map(|(_, diagnostics)| diagnostics)
                .collect();
            let notes = vec![
                "only files a language server has already analysed are covered; pass a file \
                 path to check that file now"
                    .to_owned(),
            ];
            (scope, diagnostics, notes)
        } else {
            let wait = self.manager.options().diagnostics_timeout.min(context.timeout / 2);
            let touched =
                cancellable(context, self.manager.touch_file_with_timeout(&target, wait)).await;
            match touched {
                Ok(report) => (display_path(&report.path, &root), report.diagnostics, report.notes),
                Err(error) => return soften(TOOL, error),
            }
        };

        diagnostics.retain(|diagnostic| diagnostic.severity <= threshold);
        // Most severe first, so truncation drops the least important lines.
        diagnostics
            .sort_by(|a, b| (a.severity, &a.path, a.start).cmp(&(b.severity, &b.path, b.start)));
        let count = |severity| diagnostics.iter().filter(|d| d.severity == severity).count();
        let (errors, warnings) = (count(Severity::Error), count(Severity::Warning));
        let total = diagnostics.len();

        let mut lines = Vec::new();
        if total == 0 {
            lines.push(format!("No diagnostics for {scope}."));
        } else {
            let others = total - errors - warnings;
            let mut breakdown = vec![plural(errors, "error"), plural(warnings, "warning")];
            if others > 0 {
                breakdown.push(format!("{others} other"));
            }
            lines.push(format!(
                "{} for {scope} ({}):",
                plural(total, "diagnostic"),
                breakdown.join(", ")
            ));
        }
        let header = lines.len();
        lines.extend(diagnostics.iter().take(limit).map(|diagnostic| diagnostic.render(&root)));
        let shown_limit = lines.len();
        lines.extend(notes.iter().map(|note| format!("note: {note}")));
        let (output, truncated) =
            finish(lines, total.saturating_sub(shown_limit - header), context);
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "count": total,
                "errors": errors,
                "warnings": warnings,
                "notes": notes,
                "truncated": truncated,
            }))
            .truncated(truncated))
    }
}

/// How a tool call identifies a symbol.
struct PositionArgs {
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoverArgs {
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefinitionArgs {
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<String>,
    kind: Option<String>,
}

#[async_trait]
impl Tool for LspDefinition {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_definition".into(),
            description: "Jump to where a symbol is defined, using the language server's \
                          semantic understanding (follows imports, generics, and re-exports; \
                          more precise than text search). Identify the symbol by `symbol` name \
                          plus `line`, or by exact `line` and `column`."
                .into(),
            input_schema: schema(
                position_properties(),
                json!({
                    "kind": {
                        "type": "string",
                        "enum": ["definition", "type_definition", "implementation"],
                        "default": "definition",
                        "description": "definition of the symbol, definition of its type, or implementations of a trait/interface"
                    }
                }),
                &["path"],
            ),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_definition";
        let args: DefinitionArgs = arguments(value, TOOL)?;
        let kind = args.kind.as_deref().unwrap_or("definition");
        if !["definition", "type_definition", "implementation"].contains(&kind) {
            return Err(ToolError::invalid(
                TOOL,
                format!(
                    "unknown kind `{kind}`; use definition, type_definition, or implementation"
                ),
            ));
        }
        let position = PositionArgs {
            path: args.path,
            line: args.line,
            column: args.column,
            symbol: args.symbol,
        };
        let target = match locate(&self.manager, position, context, TOOL).await? {
            Ok(target) => target,
            Err(error) => return soften(TOOL, error),
        };
        let found = cancellable(context, async {
            match kind {
                "type_definition" => {
                    self.manager.type_definition(&target.path, target.position).await
                }
                "implementation" => {
                    self.manager.implementation(&target.path, target.position).await
                }
                _ => self.manager.definition(&target.path, target.position).await,
            }
        })
        .await;
        match found {
            Ok(listing) => Ok(render_locations(
                &self.manager,
                &kind.replace('_', " "),
                &target,
                &listing,
                MAX_LIMIT,
                context,
            )),
            Err(error) => soften(TOOL, error),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferencesArgs {
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<String>,
    include_declaration: Option<bool>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for LspReferences {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_references".into(),
            description: "Find every reference to a symbol across the project using the \
                          language server (semantic, so it distinguishes same-named symbols \
                          and finds renamed imports). Use before changing a signature. \
                          Identify the symbol by `symbol` name plus `line`, or by exact `line` \
                          and `column`."
                .into(),
            input_schema: schema(
                position_properties(),
                json!({
                    "include_declaration": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT }
                }),
                &["path"],
            ),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_references";
        let args: ReferencesArgs = arguments(value, TOOL)?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let include_declaration = args.include_declaration.unwrap_or(true);
        let position = PositionArgs {
            path: args.path,
            line: args.line,
            column: args.column,
            symbol: args.symbol,
        };
        let target = match locate(&self.manager, position, context, TOOL).await? {
            Ok(target) => target,
            Err(error) => return soften(TOOL, error),
        };
        let found = cancellable(
            context,
            self.manager.references(&target.path, target.position, include_declaration),
        )
        .await;
        match found {
            Ok(listing) => {
                Ok(render_locations(&self.manager, "reference", &target, &listing, limit, context))
            }
            Err(error) => soften(TOOL, error),
        }
    }
}

#[async_trait]
impl Tool for LspHover {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_hover".into(),
            description: "Show the type signature and documentation the language server has \
                          for a symbol (inferred types, function signatures, doc comments). \
                          Identify the symbol by `symbol` name plus `line`, or by exact `line` \
                          and `column`."
                .into(),
            input_schema: schema(position_properties(), json!({}), &["path"]),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_hover";
        let args: HoverArgs = arguments(value, TOOL)?;
        let position = PositionArgs {
            path: args.path,
            line: args.line,
            column: args.column,
            symbol: args.symbol,
        };
        let target = match locate(&self.manager, position, context, TOOL).await? {
            Ok(target) => target,
            Err(error) => return soften(TOOL, error),
        };
        let hover = cancellable(context, self.manager.hover(&target.path, target.position)).await;
        match hover {
            Ok(Some(text)) => {
                let (output, truncated) = truncate_utf8(text.trim(), context.max_output_bytes);
                Ok(ToolOutput::text(output)
                    .with_structured(json!({ "found": true, "truncated": truncated }))
                    .truncated(truncated))
            }
            Ok(None) => Ok(ToolOutput::text(format!(
                "No hover information at {}.",
                target.describe(&self.manager)
            ))
            .with_structured(json!({ "found": false }))),
            Err(error) => soften(TOOL, error),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SymbolsArgs {
    path: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for LspSymbols {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_symbols".into(),
            description: "List symbols using the language server. With only `path`: the \
                          outline of that file (functions, types, fields, nested by \
                          indentation). With `query`: search symbol names across the whole \
                          workspace; also pass the `path` of any source file in the language \
                          of interest so its server is running."
                .into(),
            input_schema: schema(
                json!({
                    "path": { "type": "string", "description": "Workspace-relative source file" },
                    "query": { "type": "string", "description": "Symbol name or fragment to search the workspace for" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT }
                }),
                json!({}),
                &[],
            ),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_symbols";
        let args: SymbolsArgs = arguments(value, TOOL)?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let path = args.path.as_deref().map(|path| context.workspace.resolve(path)).transpose()?;
        let root = self.manager.workspace_root();

        let (heading, listing, outline) = match (&args.query, &path) {
            (Some(query), hint) => {
                let found =
                    cancellable(context, self.manager.workspace_symbols(query, hint.as_deref()))
                        .await;
                match found {
                    Ok(listing) => (format!("matching `{query}`"), listing, false),
                    Err(error) => return soften(TOOL, error),
                }
            }
            (None, Some(path)) => {
                match cancellable(context, self.manager.document_symbols(path)).await {
                    Ok(listing) => (format!("in {}", display_path(path, root)), listing, true),
                    Err(error) => return soften(TOOL, error),
                }
            }
            (None, None) => {
                return Err(ToolError::invalid(
                    TOOL,
                    "provide `path` for a file outline, or `query` to search the workspace",
                ));
            }
        };

        let mut lines = Vec::new();
        if listing.items.is_empty() {
            lines.push(format!("No symbols {heading}."));
        } else {
            lines.push(format!("{} {heading}:", plural(listing.total, "symbol")));
        }
        lines.extend(listing.items.iter().take(limit).map(|symbol| {
            let detail = symbol
                .detail
                .as_deref()
                .map(|detail| format!(" {}", single_line(detail, 80)))
                .unwrap_or_default();
            if outline {
                format!(
                    "{}{} {}{detail}  :{}:{}",
                    "  ".repeat(symbol.depth.min(16)),
                    symbol.kind,
                    symbol.name,
                    symbol.location.start.line,
                    symbol.location.start.column,
                )
            } else {
                let container = symbol
                    .container
                    .as_deref()
                    .map(|container| format!(" ({container})"))
                    .unwrap_or_default();
                format!(
                    "{} {}{container}  {}:{}:{}",
                    symbol.kind,
                    symbol.name,
                    display_path(&symbol.location.path, root),
                    symbol.location.start.line,
                    symbol.location.start.column,
                )
            }
        }));
        let shown = lines.len().saturating_sub(1);
        let (output, truncated) = finish(lines, listing.total.saturating_sub(shown), context);
        Ok(ToolOutput::text(output)
            .with_structured(json!({ "count": listing.total, "truncated": truncated }))
            .truncated(truncated))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameArgs {
    path: String,
    line: Option<u32>,
    column: Option<u32>,
    symbol: Option<String>,
    new_name: String,
}

#[async_trait]
impl Tool for LspRename {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp_rename".into(),
            description: "Preview a semantic rename of a symbol: lists every edit the language \
                          server would make across the project. This tool does NOT modify any \
                          file; apply the listed edits with the editing tools. Identify the \
                          symbol by `symbol` name plus `line`, or by exact `line` and `column`."
                .into(),
            input_schema: schema(
                position_properties(),
                json!({ "new_name": { "type": "string", "description": "The new identifier" } }),
                &["path", "new_name"],
            ),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        const TOOL: &str = "lsp_rename";
        let args: RenameArgs = arguments(value, TOOL)?;
        let new_name = args.new_name.trim().to_owned();
        if new_name.is_empty() {
            return Err(ToolError::invalid(TOOL, "`new_name` must not be empty"));
        }
        let position = PositionArgs {
            path: args.path,
            line: args.line,
            column: args.column,
            symbol: args.symbol,
        };
        let target = match locate(&self.manager, position, context, TOOL).await? {
            Ok(target) => target,
            Err(error) => return soften(TOOL, error),
        };
        let preview =
            cancellable(context, self.manager.rename(&target.path, target.position, &new_name))
                .await;
        let preview = match preview {
            Ok(preview) => preview,
            Err(error) => return soften(TOOL, error),
        };

        let root = self.manager.workspace_root();
        let edits = preview.edit_count();
        let mut lines = Vec::new();
        if edits == 0 && preview.resource_operations.is_empty() {
            lines.push(format!(
                "The language server proposed no edits for renaming {} to `{}`.",
                target.describe(&self.manager),
                new_name
            ));
        } else {
            lines.push(format!(
                "Rename preview (no files were changed): {} in {}",
                plural(edits, "edit"),
                plural(preview.files.len(), "file")
            ));
        }
        for file in &preview.files {
            lines.push(display_path(&file.path, root));
            for edit in &file.edits {
                let old = edit
                    .old_text
                    .as_deref()
                    .map(|old| format!("`{}` -> ", single_line(old, 80)))
                    .unwrap_or_default();
                lines.push(format!(
                    "  {}:{}-{}:{} {old}`{}`",
                    edit.start.line,
                    edit.start.column,
                    edit.end.line,
                    edit.end.column,
                    single_line(&edit.new_text, 80)
                ));
            }
        }
        lines.extend(
            preview.resource_operations.iter().map(|operation| format!("also: {operation}")),
        );
        if preview.truncated {
            lines.push(
                "note: the edit list was cut short; narrow the rename or apply it in parts"
                    .to_owned(),
            );
        }
        let (output, cut) = finish(lines, 0, context);
        let truncated = cut || preview.truncated;
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "applied": false,
                "edits": edits,
                "files": preview.files.len(),
                "truncated": truncated,
            }))
            .truncated(truncated))
    }
}

fn render_locations(
    manager: &LspManager,
    noun: &str,
    target: &Target,
    listing: &Listing<FileLocation>,
    limit: usize,
    context: &ToolContext,
) -> ToolOutput {
    let root = manager.workspace_root();
    let mut lines = Vec::new();
    if listing.items.is_empty() {
        lines.push(format!("No {noun} found for {}.", target.describe(manager)));
    } else if listing.total > 1 {
        lines.push(format!("{} of {}:", plural(listing.total, noun), target.describe(manager)));
    }
    let header = lines.len();
    lines.extend(listing.items.iter().take(limit).map(|location| location.render(root)));
    let shown = lines.len() - header;
    // `total` also counts duplicates and non-file entries the manager dropped;
    // those are not "more results", so only count them when the list was cut.
    let available = if listing.is_truncated() { listing.total } else { listing.items.len() };
    let omitted = available.saturating_sub(shown);
    let (output, truncated) = finish(lines, omitted, context);
    ToolOutput::text(output)
        .with_structured(json!({ "count": listing.items.len(), "truncated": truncated }))
        .truncated(truncated)
}

/// A resolved file position and how the caller referred to it.
struct Target {
    path: PathBuf,
    position: FilePosition,
    symbol: Option<String>,
}

impl Target {
    fn describe(&self, manager: &LspManager) -> String {
        let place = format!(
            "{}:{}:{}",
            display_path(&self.path, manager.workspace_root()),
            self.position.line,
            self.position.column
        );
        match &self.symbol {
            Some(symbol) => format!("`{symbol}` at {place}"),
            None => place,
        }
    }
}

/// Turn tool arguments into a position. The outer error is a bad request;
/// the inner one is an LSP-side problem to be explained to the model.
async fn locate(
    manager: &LspManager,
    args: PositionArgs,
    context: &ToolContext,
    tool: &str,
) -> Result<Result<Target, LspError>, ToolError> {
    let path = context.workspace.resolve(&args.path)?;
    let symbol = args.symbol.filter(|symbol| !symbol.trim().is_empty());
    let position = match (args.line, args.column, &symbol) {
        (Some(line), Some(column), _) => FilePosition::new(line, column),
        (line, None, Some(symbol)) => {
            match cancellable(context, manager.locate(&path, symbol.trim(), line)).await {
                Ok(position) => position,
                Err(error) => return Ok(Err(error)),
            }
        }
        (None, Some(_), _) => {
            return Err(ToolError::invalid(tool, "`column` needs a `line`"));
        }
        (_, None, None) => {
            return Err(ToolError::invalid(
                tool,
                "say which symbol you mean: pass `symbol` (its name, optionally with `line`), or both `line` and `column`",
            ));
        }
    };
    if position.line == 0 || position.column == 0 {
        return Err(ToolError::invalid(tool, "`line` and `column` are 1-based"));
    }
    Ok(Ok(Target { path, position, symbol }))
}

/// Run `operation` unless the tool call is cancelled first.
async fn cancellable<T>(
    context: &ToolContext,
    operation: impl Future<Output = Result<T, LspError>>,
) -> Result<T, LspError> {
    tokio::select! {
        biased;
        () = context.cancellation.cancelled() => {
            Err(LspError::Cancelled { method: "tool call".to_owned() })
        }
        result = operation => result,
    }
}

/// Map an LSP failure to a tool result.
///
/// Problems the model caused or can fix are errors. A language server that is
/// missing, restarting, or failing is not the model's mistake: it is reported
/// as a plain answer so the model moves on to text search instead of retrying.
fn soften(tool: &str, error: LspError) -> Result<ToolOutput, ToolError> {
    match error {
        LspError::OutsideWorkspace(path) => Err(ToolError::OutsideWorkspace(path)),
        LspError::Cancelled { .. } => Err(ToolError::Cancelled),
        LspError::InvalidPosition(message) => Err(ToolError::invalid(tool, message)),
        error @ LspError::File { .. } => Err(ToolError::invalid(tool, error)),
        LspError::Timeout { timeout, .. } => Err(ToolError::Timeout(timeout.as_secs().max(1))),
        error => {
            let reason = match &error {
                LspError::Unavailable(reason) => reason.clone(),
                other => other.to_string(),
            };
            Ok(ToolOutput::text(format!(
                "{tool} could not get an answer from a language server: {reason}. \
                 Use text search for this lookup instead."
            ))
            .with_structured(json!({ "available": false, "reason": reason })))
        }
    }
}

fn arguments<T: DeserializeOwned>(value: Value, tool: &str) -> Result<T, ToolError> {
    serde_json::from_value(value).map_err(|error| ToolError::invalid(tool, error))
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 { format!("1 {noun}") } else { format!("{count} {noun}s") }
}

/// Join lines within the context's output budget and note anything left out.
/// `already_omitted` counts items dropped earlier by a result limit.
fn finish(lines: Vec<String>, already_omitted: usize, context: &ToolContext) -> (String, bool) {
    let reserve = 48;
    let budget = context.max_output_bytes.saturating_sub(reserve);
    let (mut output, cut) = bounded_lines(lines, usize::MAX, budget);
    let omitted = already_omitted + cut;
    if omitted > 0 {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!("… {omitted} more not shown"));
    }
    let (output, clipped) = truncate_utf8(&output, context.max_output_bytes);
    (output, omitted > 0 || clipped)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

#[cfg(test)]
mod tests;
