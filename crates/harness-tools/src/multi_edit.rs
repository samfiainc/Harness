//! `multi_edit`: several ordered replacements to one file, applied all-or-nothing.

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    diff::compact_diff,
    edit_file::{
        DIFF_CONTEXT_LINES, MAX_DIFF_BYTES, Replacement, apply_replacement, commit_change,
        load_text_file, lock_path, write_target,
    },
    tool::arguments,
    truncate::{pluralize, truncate_middle},
};

/// Most edits accepted in one call.
const MAX_EDITS: usize = 100;

/// Apply an ordered list of replacements to one file as a single atomic change.
pub struct MultiEdit;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    edits: Vec<EditArgs>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for MultiEdit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "multi_edit".into(),
            description: "Apply several replacements to one existing file in a single atomic operation. \
Edits run in order, each against the result of the previous one, so a later old_string must match the text as already edited. \
If any edit fails nothing is written and the error names the failing edit. \
Each edit follows edit_file rules: old_string must identify one location unless replace_all is true. \
Prefer this over repeated edit_file calls when changing several places in the same file.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "edits"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path of an existing file" },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_EDITS,
                        "description": "Replacements applied in order",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["old_string", "new_string"],
                            "properties": {
                                "old_string": { "type": "string", "minLength": 1, "description": "Exact text to replace, as it appears after earlier edits in this call" },
                                "new_string": { "type": "string", "description": "Replacement text; must differ from old_string" },
                                "replace_all": { "type": "boolean", "default": false, "description": "Replace every exact occurrence" }
                            }
                        }
                    }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "multi_edit")?;
        if args.edits.is_empty() {
            return Err(ToolError::invalid("multi_edit", "edits must contain at least one edit"));
        }
        if args.edits.len() > MAX_EDITS {
            return Err(ToolError::invalid(
                "multi_edit",
                format!("edits contains {} entries; the maximum is {MAX_EDITS}", args.edits.len()),
            ));
        }
        let requested = context.workspace.resolve(&args.path)?;
        let display_path = context.workspace.display_path(&requested);
        let path = write_target(requested).await;
        let _lock = lock_path(&path).await;
        let (original, file) = load_text_file(context, &path, &display_path).await?;

        let total = args.edits.len();
        let mut text = file.text.clone();
        let mut replacements = 0;
        let mut notes = Vec::new();
        let mut applied_edits = Vec::with_capacity(total);
        for (index, edit) in args.edits.iter().enumerate() {
            if context.cancellation.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let number = index + 1;
            let applied = apply_replacement(
                &text,
                file.line_ending,
                Replacement {
                    old: &edit.old_string,
                    new: &edit.new_string,
                    replace_all: edit.replace_all,
                },
            )
            .map_err(|message| {
                let earlier = match index {
                    0 => String::new(),
                    1 => " Edit 1 was valid; this edit is matched against its result.".to_owned(),
                    _ => format!(
                        " Edits 1-{index} were valid; this edit is matched against their result."
                    ),
                };
                ToolError::Edit(format!(
                    "{display_path}: edit {number} of {total} failed and no edits were applied.{earlier}\n{message}"
                ))
            })?;
            if let Some(note) = applied.strategy.note() {
                notes.push(format!("edit {number} {note}"));
            }
            replacements += applied.replacements;
            applied_edits.push(json!({
                "index": number,
                "replacements": applied.replacements,
                "strategy": applied.strategy.name(),
            }));
            text = applied.text;
        }
        if text == file.text {
            return Err(ToolError::Edit(format!(
                "{display_path}: the edits cancel each other out, so the file was not changed"
            )));
        }
        commit_change(context, &path, &display_path, Some(&original), &file.encode(&text)).await?;

        let (diff, stats) = compact_diff(&file.text, &text, DIFF_CONTEXT_LINES, MAX_DIFF_BYTES);
        let mut output = format!(
            "Edited {display_path}: {}, {} ({stats})",
            pluralize(total, "edit"),
            pluralize(replacements, "replacement")
        );
        for note in &notes {
            output.push_str("\nNote: ");
            output.push_str(note);
        }
        if !diff.is_empty() {
            output.push('\n');
            output.push_str(&diff);
        }
        Ok(ToolOutput::text(truncate_middle(&output, context.max_output_bytes).text)
            .with_structured(json!({
                "path": display_path,
                "edits": applied_edits,
                "replacements": replacements,
                "added": stats.added,
                "removed": stats.removed,
            })))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    async fn run(root: &Path, arguments: Value) -> Result<ToolOutput, ToolError> {
        MultiEdit.execute(arguments, &ToolContext::new(Workspace::new(root).unwrap())).await
    }

    #[tokio::test]
    async fn applies_edits_in_order_against_the_running_result() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.rs");
        fs::write(&path, "fn old_name() {}\nfn caller() { old_name(); }\n").await.unwrap();
        let output = run(
            temp.path(),
            json!({"path":"a.rs","edits":[
                {"old_string":"old_name","new_string":"new_name","replace_all":true},
                {"old_string":"fn new_name() {}","new_string":"fn new_name() -> u8 { 1 }"},
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).await.unwrap(),
            "fn new_name() -> u8 { 1 }\nfn caller() { new_name(); }\n"
        );
        assert!(output.output.starts_with("Edited a.rs: 2 edits, 3 replacements (+2 -2)\n@@ "));
        assert_eq!(
            output.structured,
            json!({
                "path": "a.rs",
                "edits": [
                    {"index":1,"replacements":2,"strategy":"exact"},
                    {"index":2,"replacements":1,"strategy":"exact"},
                ],
                "replacements": 3,
                "added": 2,
                "removed": 2,
            })
        );
    }

    #[tokio::test]
    async fn a_failing_edit_aborts_everything_and_names_itself() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "alpha\nbeta\ngamma\n").await.unwrap();
        let error = run(
            temp.path(),
            json!({"path":"a.txt","edits":[
                {"old_string":"alpha","new_string":"ALPHA"},
                {"old_string":"beta","new_string":"BETA"},
                {"old_string":"gama\n","new_string":"GAMMA\n"},
                {"old_string":"never","new_string":"reached"},
            ]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("a.txt: edit 3 of 4 failed and no edits were applied."), "{error}");
        assert!(error.contains("Edits 1-2 were valid"), "{error}");
        assert!(error.contains("Closest match is lines 3-3"), "{error}");
        assert!(error.contains("file has: \"gamma\""), "{error}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "alpha\nbeta\ngamma\n");
    }

    #[tokio::test]
    async fn an_edit_invalidated_by_an_earlier_one_is_explained() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "value = 1\n").await.unwrap();
        let error = run(
            temp.path(),
            json!({"path":"a.txt","edits":[
                {"old_string":"value = 1","new_string":"value = 2"},
                {"old_string":"value = 1","new_string":"value = 3"},
            ]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("edit 2 of 2 failed"), "{error}");
        assert!(error.contains("Edit 1 was valid; this edit is matched against its result."));
        assert!(error.contains("file has: \"value = 2\""), "{error}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "value = 1\n");
    }

    #[tokio::test]
    async fn ambiguity_is_reported_per_edit() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "x\nx\n").await.unwrap();
        let error =
            run(temp.path(), json!({"path":"a.txt","edits":[{"old_string":"x","new_string":"y"}]}))
                .await
                .unwrap_err()
                .to_string();
        assert!(error.contains("edit 1 of 1 failed"), "{error}");
        assert!(error.contains("matches 2 locations, at lines 1, 2."), "{error}");
    }

    #[tokio::test]
    async fn fuzzy_strategies_are_noted_per_edit_and_encoding_is_preserved() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("win.txt");
        fs::write(&path, b"\xEF\xBB\xBFone  \r\ntwo\r\nthree\r\n").await.unwrap();
        let output = run(
            temp.path(),
            json!({"path":"win.txt","edits":[
                {"old_string":"one\ntwo\n","new_string":"1\n2\n"},
                {"old_string":"three","new_string":"3"},
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"\xEF\xBB\xBF1\r\n2\r\n3\r\n");
        assert!(
            output.output.contains("Note: edit 1 matched ignoring trailing whitespace"),
            "{}",
            output.output
        );
        assert_eq!(output.structured["edits"][0]["strategy"], "trailing_whitespace");
        assert_eq!(output.structured["edits"][1]["strategy"], "exact");
    }

    #[tokio::test]
    async fn rejects_empty_oversized_and_self_cancelling_edit_lists() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "a\n").await.unwrap();
        let empty = run(temp.path(), json!({"path":"a.txt","edits":[]})).await.unwrap_err();
        assert!(empty.to_string().contains("at least one edit"), "{empty}");

        let many: Vec<Value> =
            (0..=MAX_EDITS).map(|_| json!({"old_string":"a","new_string":"b"})).collect();
        let oversized = run(temp.path(), json!({"path":"a.txt","edits":many})).await.unwrap_err();
        assert!(oversized.to_string().contains("the maximum is 100"), "{oversized}");

        let cancelling = run(
            temp.path(),
            json!({"path":"a.txt","edits":[
                {"old_string":"a","new_string":"b"},
                {"old_string":"b","new_string":"a"},
            ]}),
        )
        .await
        .unwrap_err();
        assert!(cancelling.to_string().contains("cancel each other out"), "{cancelling}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "a\n");
    }

    #[tokio::test]
    async fn the_whole_batch_is_one_checkpointed_write() {
        let temp = tempdir().unwrap();
        let store = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "one\ntwo\n").await.unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let id = harness_core::RunId::new();
        let checkpoint =
            crate::Checkpoint::create(store.path(), workspace.clone(), id).await.unwrap();
        let mut context = ToolContext::new(workspace.clone());
        context.checkpoint = Some(checkpoint);
        MultiEdit
            .execute(
                json!({"path":"a.txt","edits":[
                    {"old_string":"one","new_string":"1"},
                    {"old_string":"two","new_string":"2"},
                ]}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "1\n2\n");
        crate::Checkpoint::restore(store.path(), &workspace, id, false).await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "one\ntwo\n");
    }

    #[tokio::test]
    async fn missing_files_and_unknown_fields_are_actionable_errors() {
        let temp = tempdir().unwrap();
        let missing = run(
            temp.path(),
            json!({"path":"nope.txt","edits":[{"old_string":"a","new_string":"b"}]}),
        )
        .await
        .unwrap_err();
        assert!(missing.to_string().contains("nope.txt: file not found"), "{missing}");
        let unknown = run(
            temp.path(),
            json!({"path":"a.txt","edits":[{"old_string":"a","new_string":"b","extra":1}]}),
        )
        .await
        .unwrap_err();
        assert!(unknown.to_string().contains("invalid arguments for multi_edit"), "{unknown}");
    }
}
