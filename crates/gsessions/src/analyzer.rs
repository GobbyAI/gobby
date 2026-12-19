//! Structured facts for session handoff summaries.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use gobby_core::admission::py_strip;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::open_tool_errors::python_str;
use crate::transcripts::parser::truthy;
use crate::transcripts::tool_activity::{canonical_tool_name, commit_outcome};

const RECENT_CALLS: usize = 10;
const MAX_DECISIONS: usize = 10;
const DECISION_WORDS: [&str; 9] = [
    "decided",
    "approach",
    "instead",
    "because",
    "chosen",
    "opted for",
    "went with",
    "switching to",
    "rather than",
];
/// `_normalization_shell._SHELL_TOOLS`.
pub(crate) const SHELL_TOOLS: [&str; 10] = [
    "Bash",
    "bash",
    "shell",
    "run_command",
    "run_shell_command",
    "RunShellCommand",
    "ShellTool",
    "commandExecution",
    "exec_command",
    "functions.exec_command",
];
/// The MCP arguments that say what a call is about, best first.
const TELLING_ARGUMENTS: [&str; 18] = [
    "query",
    "search",
    "pattern",
    "topic",
    "title",
    "name",
    "task_id",
    "id",
    "ref",
    "path",
    "file_path",
    "uri",
    "url",
    "file",
    "description",
    "reason",
    "message",
    "content",
];

#[derive(Clone, Debug, Default, Serialize)]
pub struct HandoffContext {
    pub active_gobby_task: Option<Value>,
    pub task_progress: Vec<Value>,
    pub files_modified: Vec<String>,
    pub git_commits: Vec<Value>,
    pub git_status: String,
    pub initial_goal: String,
    pub recent_activity: Vec<String>,
    pub key_decisions: Option<Vec<String>>,
    pub unresolved_errors: Vec<Value>,
    pub active_worktree: Option<Value>,
}

/// Read the goal, tasks, files, commits, recent calls and decisions out of Claude-shaped turns.
/// Without `initial_goal` the first user message is the goal.
pub fn extract_handoff_context(turns: &[Value], initial_goal: Option<&str>) -> HandoffContext {
    let mut context = HandoffContext {
        initial_goal: match initial_goal {
            Some(goal) => goal.to_owned(),
            None => turns
                .iter()
                .find(|turn| is_user_turn(turn))
                .map_or_else(String::new, user_text),
        },
        ..HandoffContext::default()
    };

    let results: HashMap<&str, (String, bool)> = blocks(turns, "tool_result")
        .filter_map(|block| {
            let text = block.get("content").map(result_text).unwrap_or_default();
            let failed = block.get("is_error").is_some_and(truthy);
            Some((block["tool_use_id"].as_str()?, (text, failed)))
        })
        .collect();

    let mut files = BTreeSet::new();
    for call in newest_calls(turns) {
        let result = call.id.and_then(|id| results.get(id));
        if call.name.starts_with("mcp gobby-tasks:") && result.is_some_and(|(_, failed)| *failed) {
            continue;
        }
        record_call(&call.resolved(), result, &mut context, &mut files);
    }
    context.files_modified = files.into_iter().collect();
    context.task_progress.reverse();

    context.recent_activity = newest_calls(turns)
        .take(RECENT_CALLS)
        .map(|call| {
            let description = describe_call(&call.resolved());
            if call.name.starts_with("mcp ") {
                format!("{}: {description}", call.name)
            } else {
                description
            }
        })
        .collect();

    let decisions: Vec<_> = blocks(turns, "text")
        .filter_map(|block| block["text"].as_str())
        .filter(|text| {
            let text = text.to_lowercase();
            DECISION_WORDS.iter().any(|word| text.contains(word))
        })
        .filter_map(|text| {
            let snippet: String = text.chars().take(200).collect();
            let snippet = py_strip(&snippet);
            (!snippet.is_empty()).then(|| snippet.to_owned())
        })
        .take(MAX_DECISIONS)
        .collect();
    context.key_decisions = (!decisions.is_empty()).then_some(decisions);
    context
}

fn content_blocks(turn: &Value) -> &[Value] {
    turn["message"]["content"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

fn blocks<'a>(turns: &'a [Value], kind: &'static str) -> impl Iterator<Item = &'a Value> {
    turns
        .iter()
        .flat_map(content_blocks)
        .filter(move |block| block["type"] == kind)
}

/// Tool calls from the last turn back, in their own order inside a turn.
fn newest_calls(turns: &[Value]) -> impl Iterator<Item = Call<'_>> {
    turns
        .iter()
        .rev()
        .flat_map(content_blocks)
        .filter(|block| block["type"] == "tool_use")
        .map(Call::new)
}

fn is_user_turn(turn: &Value) -> bool {
    turn["type"] == "user" && turn["isMeta"] != true && turn["isCompactSummary"] != true
}

fn user_text(turn: &Value) -> String {
    let text = match &turn["message"]["content"] {
        Value::Null => String::new(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                Value::String(text) => Some(text.as_str()),
                block if block["type"] == "text" => {
                    Some(block["text"].as_str().unwrap_or_default())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        content => python_str(content),
    };
    py_strip(&text).to_owned()
}

fn result_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(result_text).collect::<Vec<_>>().join("\n"),
        Value::Object(fields) => ["text", "output", "content", "message", "error"]
            .iter()
            .filter_map(|key| fields.get(*key))
            .map(result_text)
            .find(|text| !text.is_empty())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

#[derive(Clone)]
struct Call<'a> {
    id: Option<&'a str>,
    name: String,
    input: Map<String, Value>,
}

impl<'a> Call<'a> {
    fn new(block: &'a Value) -> Self {
        let id = block["id"].as_str();
        let Some(raw_name) = block["name"].as_str() else {
            return Self {
                id,
                name: "unknown".into(),
                input: Map::new(),
            };
        };
        let (name, mut input) = canonical_tool_name(Some(raw_name), &block["input"]);
        // A wrapper that names no tool keeps its arguments.
        if name == raw_name && matches!(raw_name, "mcp_call_tool" | "mcp__gobby__call_tool") {
            input = block["input"].as_object().cloned().unwrap_or_default();
        }
        Self { id, name, input }
    }

    /// One provider name becomes the gateway's name first, so its wrapper opens on a second pass.
    fn resolved(&self) -> Cow<'_, Self> {
        if self.name != "mcp__gobby__call_tool" {
            return Cow::Borrowed(self);
        }
        let input = Value::Object(self.input.clone());
        let (name, input) = canonical_tool_name(Some(&self.name), &input);
        if name == self.name {
            return Cow::Borrowed(self);
        }
        Cow::Owned(Self {
            id: self.id,
            name,
            input,
        })
    }

    /// The first of `keys` with a truthy value.
    fn first(&self, keys: &[&str]) -> Option<&Value> {
        keys.iter()
            .filter_map(|key| self.input.get(*key))
            .find(|value| truthy(value))
    }

    fn text(&self, key: &str, default: &str) -> String {
        self.input
            .get(key)
            .map_or_else(|| default.to_owned(), python_str)
    }
}

fn record_call(
    call: &Call<'_>,
    result: Option<&(String, bool)>,
    context: &mut HandoffContext,
    files: &mut BTreeSet<String>,
) {
    if let Some(route) = call.name.strip_prefix("mcp ") {
        if let Some(("gobby-tasks", tool)) = route.split_once(':') {
            record_task_call(call, tool, context);
        }
        return;
    }
    if matches!(
        call.name.as_str(),
        "Edit"
            | "Write"
            | "Replace"
            | "apply_patch"
            | "create_file"
            | "edit_file"
            | "replace_file_content"
            | "search_replace"
            | "write"
            | "write_file"
            | "write_to_file"
    ) {
        let path = call.first(&["file_path", "TargetFile", "path", "target_file"]);
        files.extend(path.and_then(Value::as_str).map(str::to_owned));
        return;
    }
    if !SHELL_TOOLS.contains(&call.name.as_str()) {
        return;
    }
    let command = call.input.get("command").and_then(Value::as_str);
    let Some(command) = command.filter(|command| command.contains("git commit")) else {
        return;
    };
    let outcome = result
        .filter(|(_, failed)| !failed)
        .and_then(|(text, _)| {
            if text.starts_with("commit ") {
                return Some(text.clone());
            }
            commit_outcome(&call.name, &Value::Object(call.input.clone()), Some(text))
        })
        .unwrap_or_default();
    let mut parts = outcome.splitn(3, ' ').skip(1);
    let mut commit = json!({
        "hash": parts.next().unwrap_or_default(),
        "message": parts.next().unwrap_or(command),
    });
    if let Some(id) = call.id {
        commit["tool_use_id"] = id.into();
    }
    context.git_commits.push(commit);
}

fn record_task_call(call: &Call<'_>, tool: &str, context: &mut HandoffContext) {
    let task = call.first(&["task_id", "id"]);
    if let Some(id) = task {
        let fallback = || Value::String(format!("Task {}", python_str(id)));
        if !tool.is_empty() {
            let title = call.first(&["title"]).cloned().unwrap_or_else(fallback);
            context
                .task_progress
                .push(json!({"id": id, "action": tool, "title": title}));
        }
        if context.active_gobby_task.is_none() {
            let title = call.input.get("title").cloned().unwrap_or_else(fallback);
            context.active_gobby_task = Some(json!({"id": id, "action": tool, "title": title}));
        }
    }
    if matches!(tool, "close_task" | "link_commit")
        && let Some(sha) = call.input.get("commit_sha").and_then(Value::as_str)
    {
        let message = format!("{tool} {}", task.map(python_str).unwrap_or_default());
        context
            .git_commits
            .push(json!({"hash": sha, "message": py_strip(&message)}));
    }
}

fn describe_call(call: &Call<'_>) -> String {
    if let Some(route) = call.name.strip_prefix("mcp ") {
        let (server, tool) = route.split_once(':').unwrap_or(("unknown", "unknown"));
        return (server == "gobby-tasks")
            .then(|| describe_task_call(call, tool))
            .flatten()
            .unwrap_or_else(|| describe_mcp(server, tool, &call.input));
    }
    let name = call.name.as_str();
    let called = || format!("Called {name}");
    let labelled = |label: &str, key: &str, limit: usize| {
        call.first(&[key]).map_or_else(called, |value| {
            format!("{label}: {}", truncate(&python_str(value), limit))
        })
    };
    match name {
        "mcp__gobby__call_tool" | "mcp_call_tool" => describe_mcp(
            &call.text("server_name", "unknown"),
            &call.text("tool_name", "unknown"),
            call.input
                .get("arguments")
                .and_then(Value::as_object)
                .unwrap_or(&Map::new()),
        ),
        _ if SHELL_TOOLS.contains(&name) => {
            format!("Ran: {}", truncate(&call.text("command", ""), 60))
        }
        "Edit" | "Write" | "Read" => labelled(name, "file_path", usize::MAX),
        "Glob" => labelled(name, "pattern", usize::MAX),
        "Grep" => labelled(name, "pattern", 40),
        "Task" => {
            let description = call.first(&["description"]).map(python_str);
            match (call.first(&["subagent_type"]).map(python_str), description) {
                (Some(kind), Some(description)) => format!("Task ({kind}): {description}"),
                (Some(kind), None) => format!("Task ({kind})"),
                (None, Some(description)) => format!("Task: {description}"),
                (None, None) => called(),
            }
        }
        _ => called(),
    }
}

fn describe_task_call(call: &Call<'_>, tool: &str) -> Option<String> {
    let task = call.text("task_id", "?");
    Some(match tool {
        "create_task" => {
            let title = call.text("title", "Untitled");
            match call.first(&["parent_task_id"]) {
                Some(parent) => format!("Created task: {title} (parent: {})", python_str(parent)),
                None => format!("Created task: {title}"),
            }
        }
        "update_task" => format!("Updated task {task}"),
        "close_task" if call.input.get("preview") == Some(&Value::Bool(true)) => {
            format!("Conditionally closed task {task}")
        }
        "close_task" => match call.first(&["reason"]) {
            Some(reason) => {
                format!("Closed task {task}: {}", truncate(&python_str(reason), 40))
            }
            None => format!("Closed task {task}"),
        },
        "claim_task" => format!("Claimed task {task}"),
        "get_task" => format!("Fetched task {task}"),
        _ => return None,
    })
}

fn describe_mcp(server: &str, tool: &str, args: &Map<String, Value>) -> String {
    let telling = TELLING_ARGUMENTS
        .iter()
        .filter_map(|key| args.get(*key))
        .find(|value| truthy(value))
        .map(python_str)
        .or_else(|| {
            args.iter()
                .filter(|(key, _)| !matches!(key.as_str(), "session_id" | "server_name"))
                .filter_map(|(_, value)| value.as_str())
                .find(|text| !text.is_empty())
                .map(str::to_owned)
        });
    match telling {
        Some(text) => format!("{server}.{tool}: {}", truncate(&text, 100)),
        None => format!("Called {server}.{tool}"),
    }
}

/// Cut `text` to `limit` characters, the last three an ellipsis.
fn truncate(text: &str, limit: usize) -> Cow<'_, str> {
    if text.chars().nth(limit).is_none() {
        return text.into();
    }
    let kept: String = text.chars().take(limit - 3).collect();
    format!("{kept}...").into()
}
