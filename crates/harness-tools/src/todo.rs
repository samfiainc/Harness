//! A session-scoped structured task list the model maintains with `todo_write`.

use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Mutex, PoisonError},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::{Tool, ToolContext, ToolError, ToolOutput, tool::arguments};

/// Most items a list may hold.
pub const MAX_TODO_ITEMS: usize = 100;
/// Longest accepted item text, in bytes.
pub const MAX_TODO_CONTENT_BYTES: usize = 1000;
/// Longest accepted item identifier, in bytes.
pub const MAX_TODO_ID_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[~]",
            Self::Completed => "[x]",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoPriority {
    Low,
    Medium,
    High,
}

impl fmt::Display for TodoPriority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        })
    }
}

/// One task in a [`TodoList`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<TodoPriority>,
}

/// Why a proposed list was rejected. The stored list is left untouched.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum TodoError {
    #[error("a todo list holds at most {MAX_TODO_ITEMS} items, got {0}")]
    TooManyItems(usize),
    #[error("todo {0} has an empty id")]
    EmptyId(usize),
    #[error("todo id {0:?} is longer than {MAX_TODO_ID_BYTES} bytes")]
    IdTooLong(String),
    #[error("todo id {0:?} is used more than once")]
    DuplicateId(String),
    #[error("todo {0:?} has empty content")]
    EmptyContent(String),
    #[error("todo {0:?} content is longer than {MAX_TODO_CONTENT_BYTES} bytes")]
    ContentTooLong(String),
    #[error(
        "only one todo may be in_progress at a time, but {} are: {}",
        .0.len(),
        .0.join(", ")
    )]
    MultipleInProgress(Vec<String>),
}

/// Number of items in each state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct TodoCounts {
    pub pending: usize,
    pub in_progress: usize,
    pub completed: usize,
}

/// A shared, validated task list. Clones refer to the same list.
#[derive(Clone, Debug, Default)]
pub struct TodoList {
    items: Arc<Mutex<Vec<TodoItem>>>,
}

impl TodoList {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of the current items, in list order.
    #[must_use]
    pub fn items(&self) -> Vec<TodoItem> {
        self.lock().clone()
    }

    /// Replace the whole list after validating it.
    pub fn replace(&self, items: Vec<TodoItem>) -> Result<Vec<TodoItem>, TodoError> {
        validate(&items)?;
        *self.lock() = items.clone();
        Ok(items)
    }

    /// Update items whose `id` already exists, append the others, and validate the result.
    pub fn merge(&self, updates: Vec<TodoItem>) -> Result<Vec<TodoItem>, TodoError> {
        // Reject duplicates within the update itself before they overwrite each other.
        validate_ids(&updates)?;
        let mut items = self.lock();
        let mut merged = items.clone();
        for update in updates {
            match merged.iter_mut().find(|item| item.id == update.id) {
                Some(existing) => *existing = update,
                None => merged.push(update),
            }
        }
        validate(&merged)?;
        *items = merged.clone();
        Ok(merged)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<TodoItem>> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn validate_ids(items: &[TodoItem]) -> Result<(), TodoError> {
    let mut seen = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        if item.id.trim().is_empty() {
            return Err(TodoError::EmptyId(index + 1));
        }
        if item.id.len() > MAX_TODO_ID_BYTES {
            return Err(TodoError::IdTooLong(item.id.clone()));
        }
        if !seen.insert(item.id.as_str()) {
            return Err(TodoError::DuplicateId(item.id.clone()));
        }
    }
    Ok(())
}

fn validate(items: &[TodoItem]) -> Result<(), TodoError> {
    if items.len() > MAX_TODO_ITEMS {
        return Err(TodoError::TooManyItems(items.len()));
    }
    validate_ids(items)?;
    for item in items {
        if item.content.trim().is_empty() {
            return Err(TodoError::EmptyContent(item.id.clone()));
        }
        if item.content.len() > MAX_TODO_CONTENT_BYTES {
            return Err(TodoError::ContentTooLong(item.id.clone()));
        }
    }
    let in_progress = items
        .iter()
        .filter(|item| item.status == TodoStatus::InProgress)
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    if in_progress.len() > 1 {
        return Err(TodoError::MultipleInProgress(in_progress));
    }
    Ok(())
}

/// Count the items in each state.
#[must_use]
pub fn todo_counts(items: &[TodoItem]) -> TodoCounts {
    let mut counts = TodoCounts::default();
    for item in items {
        match item.status {
            TodoStatus::Pending => counts.pending += 1,
            TodoStatus::InProgress => counts.in_progress += 1,
            TodoStatus::Completed => counts.completed += 1,
        }
    }
    counts
}

/// Render a plain-text checklist: `[ ]` pending, `[~]` in progress, `[x]` completed.
#[must_use]
pub fn render_todos(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "No todos.".to_owned();
    }
    let counts = todo_counts(items);
    let mut rendered = format!("Todos ({}/{} completed)", counts.completed, items.len());
    for item in items {
        // Item text is single-line in the checklist so one item is always one row.
        let content = item.content.split_whitespace().collect::<Vec<_>>().join(" ");
        rendered.push_str(&format!("\n{} {}. {content}", item.status.marker(), item.id));
        if let Some(priority) = item.priority {
            rendered.push_str(&format!(" ({priority})"));
        }
    }
    rendered
}

fn output(items: &[TodoItem]) -> ToolOutput {
    ToolOutput::text(render_todos(items)).with_structured(json!({
        "todos": items,
        "counts": todo_counts(items),
    }))
}

/// Writes the session task list.
#[derive(Clone, Debug, Default)]
pub struct TodoWrite {
    list: TodoList,
}

/// Reads the session task list.
#[derive(Clone, Debug, Default)]
pub struct TodoRead {
    list: TodoList,
}

impl TodoWrite {
    #[must_use]
    pub fn new(list: TodoList) -> Self {
        Self { list }
    }
}

impl TodoRead {
    #[must_use]
    pub fn new(list: TodoList) -> Self {
        Self { list }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    todos: Vec<TodoInput>,
    #[serde(default)]
    merge: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoInput {
    id: Option<String>,
    content: String,
    status: TodoStatus,
    priority: Option<TodoPriority>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {}

/// Give items without an explicit id the smallest unused positive number.
fn assign_ids(inputs: Vec<TodoInput>, taken: &[TodoItem]) -> Vec<TodoItem> {
    let mut used = taken.iter().map(|item| item.id.clone()).collect::<BTreeSet<_>>();
    used.extend(inputs.iter().filter_map(|input| input.id.clone()));
    let mut next = 1_usize;
    inputs
        .into_iter()
        .map(|input| {
            let id = input.id.unwrap_or_else(|| {
                while used.contains(&next.to_string()) {
                    next += 1;
                }
                used.insert(next.to_string());
                next.to_string()
            });
            TodoItem { id, content: input.content, status: input.status, priority: input.priority }
        })
        .collect()
}

#[async_trait]
impl Tool for TodoWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_write".into(),
            description: "Record the task list for this session and return it as a checklist. By default the given list replaces the old one; with merge=true, items are updated by id and new ones appended. At most one item may be in_progress. Use for multi-step work: mark an item in_progress before starting it and completed as soon as it is done.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["todos"],
                "properties": {
                    "todos": {
                        "type": "array",
                        "maxItems": MAX_TODO_ITEMS,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["content", "status"],
                            "properties": {
                                "id": { "type": "string", "minLength": 1, "maxLength": MAX_TODO_ID_BYTES, "description": "Stable identifier; numbered automatically when omitted" },
                                "content": { "type": "string", "minLength": 1, "maxLength": MAX_TODO_CONTENT_BYTES, "description": "What needs to be done" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] },
                                "priority": { "type": "string", "enum": ["low", "medium", "high"] }
                            }
                        }
                    },
                    "merge": { "type": "boolean", "default": false, "description": "Update by id and append instead of replacing the whole list" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: WriteArgs = arguments(value, "todo_write")?;
        let invalid = |error: TodoError| ToolError::invalid("todo_write", error);
        let items = if args.merge {
            let updates = assign_ids(args.todos, &self.list.items());
            self.list.merge(updates).map_err(invalid)?
        } else {
            self.list.replace(assign_ids(args.todos, &[])).map_err(invalid)?
        };
        Ok(output(&items))
    }
}

#[async_trait]
impl Tool for TodoRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_read".into(),
            description: "Return the current session task list as a checklist ([ ] pending, [~] in progress, [x] completed).".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        }
    }

    async fn execute(&self, value: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        // Models commonly send `null` for a tool without parameters.
        if !value.is_null() {
            let _: ReadArgs = arguments(value, "todo_read")?;
        }
        Ok(output(&self.list.items()))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    fn context() -> (tempfile::TempDir, ToolContext) {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        (temp, context)
    }

    fn item(id: &str, content: &str, status: TodoStatus) -> TodoItem {
        TodoItem { id: id.into(), content: content.into(), status, priority: None }
    }

    #[tokio::test]
    async fn write_replaces_the_list_and_read_returns_it() {
        let (_temp, context) = context();
        let list = TodoList::new();
        let write = TodoWrite::new(list.clone());
        let read = TodoRead::new(list.clone());

        let written = write
            .execute(
                json!({"todos": [
                    {"id": "a", "content": "Read the code", "status": "completed"},
                    {"id": "b", "content": "Write the fix", "status": "in_progress", "priority": "high"},
                    {"id": "c", "content": "Run\n  the tests", "status": "pending"}
                ]}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(
            written.output,
            "Todos (1/3 completed)\n[x] a. Read the code\n[~] b. Write the fix (high)\n[ ] c. Run the tests"
        );
        assert_eq!(
            written.structured["counts"],
            json!({"pending": 1, "in_progress": 1, "completed": 1})
        );
        assert_eq!(
            written.structured["todos"][1],
            json!({"id": "b", "content": "Write the fix", "status": "in_progress", "priority": "high"})
        );
        // Items without a priority omit the key rather than sending null.
        assert_eq!(written.structured["todos"][0].get("priority"), None);

        let read_back = read.execute(json!({}), &context).await.unwrap();
        assert_eq!(read_back.output, written.output);
        assert_eq!(read_back.structured, written.structured);

        write
            .execute(json!({"todos": [{"content": "Only one", "status": "pending"}]}), &context)
            .await
            .unwrap();
        assert_eq!(list.items(), [item("1", "Only one", TodoStatus::Pending)]);
    }

    #[tokio::test]
    async fn empty_list_renders_a_placeholder_and_accepts_null_arguments() {
        let (_temp, context) = context();
        let read = TodoRead::default();
        let output = read.execute(Value::Null, &context).await.unwrap();
        assert_eq!(output.output, "No todos.");
        assert_eq!(output.structured["todos"], json!([]));
        assert!(read.execute(json!({"extra": true}), &context).await.is_err());
    }

    #[tokio::test]
    async fn missing_ids_are_numbered_without_colliding() {
        let (_temp, context) = context();
        let list = TodoList::new();
        let write = TodoWrite::new(list.clone());
        write
            .execute(
                json!({"todos": [
                    {"content": "first", "status": "pending"},
                    {"id": "2", "content": "explicit", "status": "pending"},
                    {"content": "third", "status": "pending"}
                ]}),
                &context,
            )
            .await
            .unwrap();
        let ids = list.items().into_iter().map(|item| item.id).collect::<Vec<_>>();
        assert_eq!(ids, ["1", "2", "3"]);
    }

    #[tokio::test]
    async fn merge_updates_by_id_and_appends_new_items() {
        let (_temp, context) = context();
        let list = TodoList::new();
        let write = TodoWrite::new(list.clone());
        write
            .execute(
                json!({"todos": [
                    {"id": "1", "content": "one", "status": "in_progress"},
                    {"id": "2", "content": "two", "status": "pending"}
                ]}),
                &context,
            )
            .await
            .unwrap();
        let merged = write
            .execute(
                json!({"merge": true, "todos": [
                    {"id": "1", "content": "one", "status": "completed"},
                    {"content": "three", "status": "in_progress"}
                ]}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(
            list.items(),
            [
                item("1", "one", TodoStatus::Completed),
                item("2", "two", TodoStatus::Pending),
                item("3", "three", TodoStatus::InProgress),
            ]
        );
        assert!(merged.output.starts_with("Todos (1/3 completed)"));
    }

    #[tokio::test]
    async fn invalid_lists_are_rejected_and_leave_state_untouched() {
        let (_temp, context) = context();
        let list = TodoList::new();
        let write = TodoWrite::new(list.clone());
        let original = vec![item("keep", "existing", TodoStatus::InProgress)];
        list.replace(original.clone()).unwrap();

        let long = "x".repeat(MAX_TODO_CONTENT_BYTES + 1);
        let many = (0..=MAX_TODO_ITEMS)
            .map(|index| json!({"id": index.to_string(), "content": "c", "status": "pending"}))
            .collect::<Vec<_>>();
        for (arguments, expected) in [
            (
                json!({"todos": [
                    {"id": "a", "content": "a", "status": "in_progress"},
                    {"id": "b", "content": "b", "status": "in_progress"}
                ]}),
                "only one todo may be in_progress at a time, but 2 are: a, b",
            ),
            (
                json!({"todos": [
                    {"id": "a", "content": "a", "status": "pending"},
                    {"id": "a", "content": "b", "status": "pending"}
                ]}),
                "used more than once",
            ),
            (
                json!({"todos": [{"id": "a", "content": "  ", "status": "pending"}]}),
                "empty content",
            ),
            (json!({"todos": [{"id": " ", "content": "a", "status": "pending"}]}), "empty id"),
            (json!({"todos": [{"id": "a", "content": long, "status": "pending"}]}), "longer than"),
            (
                json!({"todos": [{"id": "x".repeat(65), "content": "a", "status": "pending"}]}),
                "longer than",
            ),
            (json!({"todos": many}), "at most 100 items"),
            (json!({"todos": [{"id": "a", "content": "a", "status": "done"}]}), "unknown variant"),
            (
                json!({"todos": [{"id": "a", "content": "a", "status": "pending", "x": 1}]}),
                "unknown field",
            ),
            (
                json!({"todos": [{"id": "a", "content": "a", "status": "pending", "priority": "urgent"}]}),
                "unknown variant",
            ),
            (json!({}), "missing field"),
            // Merging a second in-progress item must fail too.
            (
                json!({"merge": true, "todos": [{"id": "new", "content": "n", "status": "in_progress"}]}),
                "keep, new",
            ),
        ] {
            let error = write.execute(arguments, &context).await.unwrap_err();
            assert!(matches!(error, ToolError::InvalidArguments { .. }), "{error}");
            assert!(error.to_string().contains(expected), "{error} should mention {expected:?}");
            assert_eq!(list.items(), original);
        }
    }

    #[test]
    fn clones_share_state() {
        let list = TodoList::new();
        let clone = list.clone();
        clone.replace(vec![item("1", "shared", TodoStatus::Pending)]).unwrap();
        assert_eq!(list.items().len(), 1);
        assert_eq!(todo_counts(&list.items()).pending, 1);
    }

    #[test]
    fn specs_are_strict_objects() {
        for spec in [TodoWrite::default().spec(), TodoRead::default().spec()] {
            assert_eq!(spec.input_schema["type"], "object");
            assert_eq!(spec.input_schema["additionalProperties"], false);
        }
    }
}
