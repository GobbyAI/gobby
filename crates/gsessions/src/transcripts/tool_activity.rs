use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::execution_chain::{definitive_exit_code, functions_command, shell_words};

use super::claude_records::{py_repr, py_string};
use super::codex_items::{mcp_item_failure, normalize_command_execution};
use super::parser::{CliFormat, TranscriptParser, text, truthy};
use super::protocol::TranscriptRecord;
use super::protocol_text::is_instruction_dump;

const HEADER: &str = "[tool activity]";
const MAX_LINES: usize = 80;
const MAX_CHARS: usize = 6000;
const TAIL_LINES: usize = 10;
const PATH_KEYS: [&str; 5] = [
    "file_path",
    "target_file",
    "path",
    "notebook_path",
    "TargetFile",
];

static COMMIT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[[^\]]+[\s\x1c-\x1f]+([0-9a-fA-F]{7,40})\][\s\x1c-\x1f]*(.*)$")
        .expect("valid commit output pattern")
});

#[derive(Clone)]
pub struct ToolActivityEntry {
    pub tool_name: String,
    pub tool_input: Map<String, Value>,
    pub error: Option<String>,
    pub resolved: bool,
    pub record_index: Option<usize>,
}

struct Activity {
    entry: ToolActivityEntry,
    outcome: Option<String>,
}

impl Activity {
    fn new(name: String, input: Map<String, Value>, index: usize) -> Self {
        Self {
            entry: ToolActivityEntry {
                tool_name: name,
                tool_input: input,
                error: None,
                resolved: false,
                record_index: Some(index),
            },
            outcome: None,
        }
    }

    fn resolve(&mut self, result: Option<&Map<String, Value>>, content: Option<&Value>) {
        if let Some(result) = result {
            if let Some(code) = definitive_exit_code(result) {
                if code != 0 {
                    self.entry.resolved = true;
                    self.entry.error = Some(
                        nonempty_content(&Value::Object(result.clone()))
                            .or_else(|| content.and_then(nonempty_content))
                            .unwrap_or_else(|| format!("exit {code}")),
                    );
                    return;
                }
            } else if result.get("success") == Some(&Value::Null) {
                self.entry.resolved = false;
                self.entry.error = None;
                self.outcome = None;
                return;
            }
        }
        self.entry.resolved = true;
        self.entry.error = result.and_then(result_error);
        if self.entry.error.is_none() {
            let content = content.map(content_text);
            self.outcome = commit_outcome_for(
                &self.entry.tool_name,
                &self.entry.tool_input,
                content.as_deref(),
            );
        }
    }
}

pub fn codex_item_activity(records: &[Value]) -> Option<Vec<ToolActivityEntry>> {
    codex_items(records).map(|items| items.into_iter().map(|item| item.entry).collect())
}

fn codex_items(records: &[Value]) -> Option<Vec<Activity>> {
    let mut entries = Vec::new();
    let mut saw_tool_item = false;
    for (index, record) in records.iter().enumerate() {
        let payload = &record["payload"];
        if payload["type"] != "item_completed" {
            continue;
        }
        let Some(item) = payload["item"].as_object() else {
            continue;
        };
        match text(item, "type") {
            Some("McpToolCall") => {
                saw_tool_item = true;
                let wrapper = if text(item, "server") == Some("gobby")
                    && text(item, "tool") == Some("call_tool")
                {
                    item.get("arguments").cloned().unwrap_or(Value::Null)
                } else {
                    json!({"server_name": item.get("server"), "tool_name": item.get("tool"), "arguments": item.get("arguments")})
                };
                let (name, input) = canonical_tool_name(Some("mcp_call_tool"), &wrapper);
                let mut activity = Activity::new(name, input, index);
                activity.entry.error =
                    mcp_item_failure(item).and_then(|error| error.as_str().map(str::to_owned));
                activity.entry.resolved = true;
                if activity.entry.error.is_none() {
                    activity.outcome = commit_outcome_for(
                        &activity.entry.tool_name,
                        &activity.entry.tool_input,
                        None,
                    );
                }
                entries.push(activity);
            }
            Some("CommandExecution") => {
                saw_tool_item = true;
                let Some(outcome) = normalize_command_execution(&payload["item"]) else {
                    continue;
                };
                let args = Map::from_iter([("command".into(), outcome.command.into())]);
                let mut activity = Activity::new("Bash".into(), args, index);
                activity.entry.resolved = outcome.success.is_some();
                if outcome.success == Some(false) || text(item, "status") == Some("failed") {
                    activity.entry.error = Some(if outcome.output.is_empty() {
                        "command failed".into()
                    } else {
                        outcome.output.clone()
                    });
                }
                if outcome.success == Some(true) {
                    activity.outcome = commit_outcome_for(
                        &activity.entry.tool_name,
                        &activity.entry.tool_input,
                        Some(&outcome.output),
                    );
                }
                entries.push(activity);
            }
            Some("FileChange") => {
                saw_tool_item = true;
                if let Some(changes) = item.get("changes").and_then(Value::as_object) {
                    entries.extend(changes.keys().map(|path| {
                        let args = Map::from_iter([("file_path".into(), path.as_str().into())]);
                        let mut activity = Activity::new("apply_patch".into(), args, index);
                        activity.entry.error =
                            (text(item, "status") == Some("failed")).then(|| "failed".into());
                        activity.entry.resolved = true;
                        activity
                    }));
                }
            }
            _ => {}
        }
    }
    saw_tool_item.then_some(entries)
}

pub fn canonical_tool_name(name: Option<&str>, input: &Value) -> (String, Map<String, Value>) {
    let Some(name) = name else {
        return ("unknown-tool".into(), Map::new());
    };
    let args = input.as_object();
    if is_dispatcher(name) {
        return args
            .and_then(wrapper_input)
            .unwrap_or_else(|| (name.into(), Map::new()));
    }
    if name == "use_tool" {
        return canonical_tool_name(
            args.and_then(|args| text(args, "tool_name")),
            args.and_then(|args| args.get("tool_input"))
                .unwrap_or(&Value::Null),
        );
    }
    (
        normalized_name(name).into(),
        args.cloned().unwrap_or_default(),
    )
}

fn is_dispatcher(name: &str) -> bool {
    matches!(
        name,
        "call_tool"
            | "mcp__gobby__call_tool"
            | "gobby__call_tool"
            | "gobby___call_tool"
            | "mcp_call_tool"
    ) || name.ends_with("___call_tool")
}

fn mapping(input: Option<&Value>) -> Option<Map<String, Value>> {
    match input {
        None | Some(Value::Null) => Some(Map::new()),
        Some(Value::String(raw)) => serde_json::from_str(raw).ok(),
        Some(Value::Object(args)) => Some(args.clone()),
        _ => None,
    }
}

fn aliased_args(input: &Map<String, Value>) -> Result<Option<&Value>, ()> {
    let canonical = input.get("arguments").filter(|value| !value.is_null());
    let alias = input.get("args").filter(|value| !value.is_null());
    if canonical.is_some() && alias.is_some() {
        return Err(());
    }
    Ok(canonical.or(alias))
}

fn wrapper_input(input: &Map<String, Value>) -> Option<(String, Map<String, Value>)> {
    let raw = aliased_args(input).ok()?;
    let outer_server = text(input, "server_name").filter(|value| !value.is_empty());
    let outer_tool = text(input, "tool_name").filter(|value| !value.is_empty());
    if let (Some(server), Some(tool)) = (outer_server, outer_tool) {
        return Some((
            format!("mcp {server}:{tool}"),
            mapping(raw).unwrap_or_default(),
        ));
    }
    let mut nested = mapping(raw)?;
    let server = outer_server
        .or_else(|| text(&nested, "server_name"))
        .filter(|value| !value.is_empty())?;
    let tool = outer_tool
        .or_else(|| text(&nested, "tool_name"))
        .filter(|value| !value.is_empty())?;
    let name = format!("mcp {server}:{tool}");
    if nested.contains_key("arguments") || nested.contains_key("args") {
        let args = aliased_args(&nested).ok()?;
        let args = match args {
            Some(Value::String(_)) => mapping(args)?,
            _ => mapping(args).unwrap_or_default(),
        };
        return Some((name, args));
    }
    for field in ["server_name", "tool_name", "session_id", "project_id"] {
        nested.shift_remove(field);
    }
    if text(input, "intent").is_none_or(str::is_empty) {
        nested.shift_remove("intent");
    }
    Some((name, nested))
}

fn normalized_name(name: &str) -> &str {
    match name {
        "run_terminal_command"
        | "Execute"
        | "run_shell_command"
        | "RunShellCommand"
        | "ShellTool"
        | "bash"
        | "shell"
        | "Bash"
        | "Shell" => "Bash",
        "read_file" | "ReadFile" | "ReadFileTool" => "Read",
        "write_file" | "WriteFile" | "WriteFileTool" => "Write",
        "edit_file" | "EditFile" | "EditFileTool" | "replace" | "Replace" | "ReplaceTool" => "Edit",
        "GlobTool" | "glob" => "Glob",
        "GrepTool" | "grep" | "grep_search" | "search_file_content" | "SearchText" => "Grep",
        "list_directory" | "ListDirectory" | "ls" => "Ls",
        "web_fetch" | "FetchTool" => "Fetch",
        "mcp_gobby_call_tool" => "mcp__gobby__call_tool",
        "list_mcp_servers" | "mcp_gobby_list_mcp_servers" => "mcp__gobby__list_mcp_servers",
        "list_tools" | "mcp_gobby_list_tools" => "mcp__gobby__list_tools",
        "get_tool_schema" | "mcp_gobby_get_tool_schema" => "mcp__gobby__get_tool_schema",
        "search_tools" | "mcp_gobby_search_tools" => "mcp__gobby__search_tools",
        "recommend_tools" | "mcp_gobby_recommend_tools" => "mcp__gobby__recommend_tools",
        "mcp_gobby_set_variable" => "mcp__gobby__set_variable",
        "mcp_gobby_get_variable" => "mcp__gobby__get_variable",
        "activate_skill" => "Skill",
        "delegate_to_agent" => "Task",
        _ => name,
    }
}

pub(crate) fn classify_tool(
    name: Option<&str>,
    input: Option<&Value>,
) -> (&'static str, Option<String>) {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return ("unknown", None);
    };
    let mcp = display_mcp_parts(name);
    if name == "call_tool" || mcp == Some(("gobby", "call_tool")) {
        if let Some(args) = input.and_then(Value::as_object) {
            if let Some((route, _)) = wrapper_input(args)
                && let Some((server, _)) = route
                    .strip_prefix("mcp ")
                    .and_then(|name| name.split_once(':'))
            {
                return ("mcp", Some(server.into()));
            }
            if let Some(server) = text(args, "server_name").filter(|value| !value.is_empty()) {
                return ("mcp", Some(server.into()));
            }
            if text(args, "tool_name").is_some_and(|value| !value.is_empty()) {
                return ("mcp", Some("unknown".into()));
            }
        }
        if mcp.is_none() {
            return ("mcp", Some("unknown".into()));
        }
    }
    if let Some((server, _)) = mcp {
        return ("mcp", Some(server.into()));
    }
    if name.starts_with("mcp__") {
        return ("mcp", Some("unknown".into()));
    }
    if matches!(
        name,
        "run_command"
            | "run_shell_command"
            | "RunShellCommand"
            | "ShellTool"
            | "commandExecution"
            | "exec_command"
            | "functions.exec_command"
    ) {
        return ("bash", None);
    }
    let kind = match gobby_core::casefold::casefold(name).as_str() {
        "protocol_context" => "protocol",
        "bash" | "shell" | "run_terminal_command" => "bash",
        "use_tool" => "tool",
        "functions.exec" => "code_execution",
        "functions.wait" => "code_execution_wait",
        "read" | "read_file" => "read",
        "write" => "write",
        "edit" | "multiedit" | "apply_patch" => "edit",
        "grep" => "grep",
        "glob" => "glob",
        "tool_search" | "tool_search_tool" => "search",
        "websearch" => "web_search",
        "webfetch" => "web_fetch",
        "askuserquestion" => "ask_user",
        "agent" => "agent",
        "notebookedit" => "notebook",
        "update_plan" => "plan",
        _ => "unknown",
    };
    (kind, None)
}

fn display_mcp_parts(name: &str) -> Option<(&str, &str)> {
    if let Some(parts) = name.strip_prefix("mcp__") {
        return parts.split_once("__");
    }
    if let Some((server, tool)) = name
        .strip_prefix("mcp_")
        .and_then(|parts| parts.split_once('_'))
        && !server.is_empty()
    {
        return Some((server, tool));
    }
    if let Some((server, tool)) = name.split_once("___")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return Some((server, tool));
    }
    if name.starts_with("mcp_") {
        return None;
    }
    name.split_once("__")
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

pub fn extract_result_metadata(
    tool_type: &str,
    result: &Value,
    input: Option<&Value>,
) -> Map<String, Value> {
    let mut metadata = Map::new();
    if result.is_null() {
        return metadata;
    }
    match tool_type {
        "bash" if result.is_object() => {
            metadata.insert("exit_code".into(), result["exit_code"].clone());
            for (key, target) in [("stdout", "stdout_lines"), ("stderr", "stderr_lines")] {
                if let Some(text) = result.get(key).map_or(Some(""), Value::as_str) {
                    metadata.insert(target.into(), split_line_count(text).into());
                }
            }
        }
        "read" | "edit" => {
            if tool_type == "read"
                && let Some(text) = result.as_str()
            {
                metadata.insert("line_count".into(), split_line_count(text).into());
            }
            if let Some(input) = input
                .and_then(Value::as_object)
                .filter(|input| !input.is_empty())
            {
                let path = input
                    .get("file_path")
                    .filter(|value| truthy(value))
                    .or_else(|| input.get("path"));
                metadata.insert("file_path".into(), path.cloned().unwrap_or(Value::Null));
            }
        }
        "grep" if result.is_object() => {
            for key in ["files_matched", "total_matches"] {
                metadata.insert(key.into(), result[key].clone());
            }
        }
        "glob" => {
            if let Some(files) = result.as_array() {
                metadata.insert("files_found".into(), files.len().into());
            }
        }
        _ => {}
    }
    metadata
}

fn split_line_count(text: &str) -> usize {
    let mut count = 0;
    let mut after_cr = false;
    let mut terminated = true;
    for character in text.chars() {
        terminated = matches!(
            character,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if terminated && !(after_cr && character == '\n') {
            count += 1;
        }
        after_cr = character == '\r';
    }
    count + usize::from(!terminated)
}

pub fn commit_outcome(name: &str, input: &Value, output: Option<&str>) -> Option<String> {
    commit_outcome_for(name, input.as_object()?, output)
}

fn commit_outcome_for(
    name: &str,
    input: &Map<String, Value>,
    output: Option<&str>,
) -> Option<String> {
    if !commit_producing(name, input) {
        return None;
    }
    if name.starts_with("mcp gobby-tasks:") {
        return Some(format!("commit {}", text(input, "commit_sha")?));
    }
    let matched = COMMIT_LINE.captures(output?)?;
    let hash = matched.get(1)?.as_str();
    let subject: String = py_strip(matched.get(2)?.as_str())
        .chars()
        .take(80)
        .collect();
    Some(if subject.is_empty() {
        format!("commit {hash}")
    } else {
        format!("commit {hash} {subject}")
    })
}

pub(crate) fn commit_producing(name: &str, input: &Map<String, Value>) -> bool {
    match name {
        "Bash" => text(input, "command").is_some_and(git_commit),
        "mcp gobby-tasks:close_task" | "mcp gobby-tasks:link_commit" => {
            text(input, "commit_sha").is_some_and(|sha| !sha.is_empty())
        }
        _ => false,
    }
}

fn git_commit(command: &str) -> bool {
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in command.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if quote.is_none() && matches!(character, ';' | '|' | '&' | '\n') {
            if git_commit_segment(&command[start..index], 0) {
                return true;
            }
            start = index + 1;
        }
    }
    git_commit_segment(&command[start..], 0)
}

fn git_commit_segment(command: &str, depth: usize) -> bool {
    if depth == 8 {
        return false;
    }
    let Some(words) = shell_words(py_strip(command)) else {
        return false;
    };
    let mut words = words.iter().map(String::as_str).peekable();
    let Some(mut head) = words.next() else {
        return false;
    };
    while head.contains('=')
        || matches!(head, "env" | "command" | "rtk" | "proxy" | "bypass" | "--")
    {
        let Some(next) = words.next() else {
            return false;
        };
        head = next;
    }
    match head.rsplit('/').next() {
        Some("bash" | "sh" | "zsh") if matches!(words.next(), Some("-c" | "-lc")) => words
            .next()
            .is_some_and(|shell| git_commit_segment(shell, depth + 1)),
        Some("git") => {
            while let Some(arg) = words.next() {
                match arg {
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                        words.next();
                    }
                    flag if flag.starts_with('-') => {}
                    command => return command == "commit",
                }
            }
            false
        }
        _ => false,
    }
}

pub(crate) fn escape_ledger_text(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\0'..='\x1f' | '\x7f' => escaped.push_str(&format!("\\x{:02x}", character as u32)),
            _ => escaped.push(character),
        }
    }
    escaped
}

pub fn format_tool_activity_line(entry: &ToolActivityEntry) -> String {
    format_line(entry, None)
}

fn format_line(entry: &ToolActivityEntry, outcome: Option<&str>) -> String {
    let mut line = format!("- {}", escape_ledger_text(&entry.tool_name));
    let primary = primary_argument(entry);
    if !primary.is_empty() {
        line.push(' ');
        line.extend(escape_ledger_text(&primary).chars().take(160));
    }
    if let Some(outcome) = outcome.filter(|outcome| !outcome.is_empty()) {
        line.push_str(" → ");
        line.extend(escape_ledger_text(outcome).chars().take(160));
    }
    if let Some(error) = &entry.error {
        line.push_str(" ! failed: ");
        line.extend(escape_ledger_text(error).chars().take(160));
    } else if !entry.resolved {
        line.push_str(" (no result recorded)");
    }
    line
}

fn primary_argument(entry: &ToolActivityEntry) -> String {
    let args = &entry.tool_input;
    let value = |key| args.get(key).filter(|value| !value.is_null());
    for key in PATH_KEYS.into_iter().chain(["command"]) {
        if let Some(value) = value(key) {
            return py_string(value);
        }
    }
    for key in ["pattern", "query"] {
        if let Some(value) = value(key) {
            return py_repr(&py_string(value).into());
        }
    }
    if entry.tool_name.to_lowercase().contains("skill")
        && let Some(value) = value("name")
    {
        return format!("name={}", py_string(value));
    }
    if entry.tool_name.starts_with("mcp gobby-tasks:") {
        let mut parts: Vec<_> = ["task_id", "commit_sha"]
            .into_iter()
            .filter_map(|key| Some(format!("{key}={}", py_string(value(key)?))))
            .collect();
        if let Some(title) = value("title") {
            parts.push(format!(
                "title={}",
                py_string(title).chars().take(60).collect::<String>()
            ));
        }
        return parts.join(" ");
    }
    String::new()
}

pub fn render_tool_activity(entries: &[ToolActivityEntry]) -> String {
    render(entries.iter().map(|entry| (entry, None)))
}

struct Group {
    line: String,
    count: usize,
    protected: bool,
}

fn render<'a>(entries: impl Iterator<Item = (&'a ToolActivityEntry, Option<&'a str>)>) -> String {
    let mut groups: Vec<Group> = Vec::new();
    let mut seen_edits = HashSet::new();
    for (entry, outcome) in entries {
        let line = format_line(entry, outcome);
        let first_edit = matches!(
            entry.tool_name.as_str(),
            "apply_patch"
                | "Edit"
                | "MultiEdit"
                | "NotebookEdit"
                | "Write"
                | "search_replace"
                | "write_file"
        ) && PATH_KEYS
            .into_iter()
            .find_map(|key| entry.tool_input.get(key))
            .is_some_and(|path| seen_edits.insert(py_string(path)));
        let protected = first_edit
            || entry.error.is_some()
            || commit_producing(&entry.tool_name, &entry.tool_input)
            || matches!(
                entry.tool_name.strip_prefix("mcp gobby-tasks:"),
                Some("claim_task" | "close_task" | "update_task" | "link_commit" | "create_task")
            );
        if let Some(last) = groups.last_mut().filter(|group| group.line == line) {
            last.count += 1;
            last.protected |= protected;
        } else {
            groups.push(Group {
                line,
                count: 1,
                protected,
            });
        }
    }
    for group in &mut groups {
        if group.count > 1 {
            group.line.push_str(&format!(" (x{})", group.count));
        }
    }
    let mut selected: BTreeSet<_> = (0..groups.len()).collect();
    let all = join_selection(&groups, &selected);
    if fits(&all) {
        return all;
    }
    selected.retain(|&index| {
        groups[index].protected || index >= groups.len().saturating_sub(TAIL_LINES)
    });
    while !selected.is_empty() && !fits(&join_selection(&groups, &selected)) {
        selected.pop_first();
    }
    for index in 0..groups.len() {
        if selected.insert(index) && !fits(&join_selection(&groups, &selected)) {
            selected.remove(&index);
        }
    }
    join_selection(&groups, &selected)
}

fn fits(rendered: &str) -> bool {
    rendered.chars().count() <= MAX_CHARS && split_line_count(rendered) <= MAX_LINES
}

fn join_selection(groups: &[Group], selected: &BTreeSet<usize>) -> String {
    let mut joined = HEADER.to_owned();
    let mut omitted = 0;
    for (index, group) in groups.iter().enumerate() {
        if selected.contains(&index) {
            joined.push('\n');
            joined.push_str(&group.line);
        } else {
            omitted += group.count;
        }
    }
    if omitted != 0 {
        joined.push_str(&format!("\n- … {omitted} more tool calls omitted"));
    }
    joined
}

fn content_text(value: &Value) -> String {
    match value {
        Value::Object(object) => ["error", "message", "detail", "output", "content", "text"]
            .into_iter()
            .find_map(|key| object.get(key).and_then(nonempty_content))
            .unwrap_or_default(),
        Value::Array(values) => values
            .iter()
            .filter_map(nonempty_content)
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        value => py_string(value),
    }
}

fn nonempty_content(value: &Value) -> Option<String> {
    let text = content_text(value);
    (!text.is_empty()).then_some(text)
}

fn result_error(result: &Map<String, Value>) -> Option<String> {
    let status =
        text(result, "status").filter(|status| matches!(*status, "error" | "cancelled" | "failed"));
    if status.is_some()
        || result.get("success") == Some(&Value::Bool(false))
        || ["is_error", "isError"]
            .into_iter()
            .any(|key| result.get(key) == Some(&Value::Bool(true)))
    {
        return Some(
            ["error", "message", "output", "content"]
                .into_iter()
                .find_map(|key| result.get(key).and_then(nonempty_content))
                .unwrap_or_else(|| status.unwrap_or("failed").into()),
        );
    }
    if let Some(error) = result.get("error").filter(|error| !error.is_null()) {
        return Some(nonempty_content(error).unwrap_or_else(|| "failed".into()));
    }
    ["toolCallResult", "output"]
        .into_iter()
        .find_map(|key| result.get(key)?.as_object().and_then(result_error))
        .or_else(|| {
            result
                .get("response")?
                .get("error")
                .filter(|error| !error.is_null())
                .map(|error| nonempty_content(error).unwrap_or_else(|| "failed".into()))
        })
}

#[allow(dead_code, reason = "the parser port precedes renderer integration")]
pub(crate) fn activity_by_user_index(
    parser: &TranscriptParser,
    records: &[Value],
) -> BTreeMap<usize, String> {
    let format = parser.format();
    let mut scan = parser.fresh_scan();
    let mut wrappers: Vec<Activity> = Vec::new();
    let mut by_id = HashMap::new();
    let mut serialized = String::new();
    for raw in records {
        serialized.push_str(&raw.to_string());
        serialized.push('\n');
    }
    for event in scan.parse_events(&serialized, 0) {
        for record in &event.records {
            let TranscriptRecord::Message(message) = record else {
                continue;
            };
            match message.content_type.as_str() {
                "tool_use" => {
                    let input = message
                        .tool_input
                        .as_ref()
                        .map(|input| Value::Object(input.clone()))
                        .unwrap_or_default();
                    let ref_name = message.tool_name.as_deref();
                    let (name, input) = if let Some(command) = pending_exec(ref_name, &input) {
                        (
                            "Bash".into(),
                            Map::from_iter([("command".into(), command.into())]),
                        )
                    } else {
                        canonical_tool_name(ref_name, &input)
                    };
                    if let Some(id) = &message.tool_use_id {
                        by_id.insert(id.clone(), wrappers.len());
                    }
                    wrappers.push(Activity::new(name, input, event.raw_line_no));
                }
                "tool_result" => {
                    if let Some(wrapper) = message
                        .tool_use_id
                        .as_ref()
                        .and_then(|id| by_id.get(id))
                        .and_then(|&index| wrappers.get_mut(index))
                    {
                        wrapper.resolve(message.tool_result.as_ref(), Some(&message.content));
                    }
                }
                _ => {}
            }
        }
        for outcome in event.codex_exec_outcomes {
            let input = Map::from_iter([("command".into(), outcome.command.into())]);
            let outer = outcome.identity.rsplit_once(':').map(|(outer, _)| outer);
            if let Some(activity) = outer
                .and_then(|outer| by_id.get(outer))
                .and_then(|&index| wrappers.get_mut(index))
                .filter(|activity| activity.entry.tool_name == "Bash")
            {
                activity.entry.tool_input = input;
                activity.resolve(Some(&outcome.result), outcome.result.get("output"));
            } else {
                let mut activity = Activity::new("Bash".into(), input, event.raw_line_no);
                activity.resolve(Some(&outcome.result), outcome.result.get("output"));
                wrappers.push(activity);
            }
        }
    }
    let user_indexes: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(index, raw)| is_user_text(raw, format).then_some(index))
        .collect();
    let mut wrappers = partition(wrappers, &user_indexes);
    let items = matches!(format, CliFormat::Codex)
        .then(|| codex_items(records))
        .flatten();
    let mut buckets = partition(items.unwrap_or_default(), &user_indexes);
    for (index, bucket) in &mut buckets {
        if let Some(remaining) = wrappers.get_mut(index) {
            for item in bucket.iter() {
                if let Some(matched) = remaining
                    .iter()
                    .position(|wrapper| entry_match(&item.entry, &wrapper.entry))
                {
                    remaining.remove(matched);
                }
            }
        }
    }
    for (index, wrapper) in wrappers {
        buckets.entry(index).or_default().extend(wrapper);
    }
    buckets
        .into_iter()
        .map(|(index, bucket)| {
            let mut bucket = bucket;
            bucket.sort_by_key(|entry| entry.entry.record_index);
            (
                index,
                render(
                    bucket
                        .iter()
                        .map(|activity| (&activity.entry, activity.outcome.as_deref())),
                ),
            )
        })
        .collect()
}

pub(crate) fn pending_exec(name: Option<&str>, input: &Value) -> Option<String> {
    match name {
        Some("exec" | "functions.exec") => functions_command(input.get("raw")?),
        Some("exec_command" | "functions.exec_command") => functions_command(input),
        _ => None,
    }
}

fn entry_match(item: &ToolActivityEntry, wrapper: &ToolActivityEntry) -> bool {
    item.tool_name == wrapper.tool_name
        && match item.tool_name.as_str() {
            "Bash" => {
                item.tool_input.get("command") == wrapper.tool_input.get("command")
                    && (!wrapper.resolved || item.error.is_none() == wrapper.error.is_none())
            }
            name if name.starts_with("mcp ") => item.tool_input == wrapper.tool_input,
            _ => false,
        }
}

fn partition(entries: Vec<Activity>, user_indexes: &[usize]) -> BTreeMap<usize, Vec<Activity>> {
    let mut buckets = BTreeMap::<_, Vec<_>>::new();
    for entry in entries {
        let Some(index) = entry.entry.record_index else {
            continue;
        };
        let insertion = user_indexes.partition_point(|user| *user <= index);
        if let Some(previous) = insertion.checked_sub(1) {
            buckets
                .entry(user_indexes[previous])
                .or_default()
                .push(entry);
        }
    }
    buckets
}

fn is_user_text(raw: &Value, format: CliFormat) -> bool {
    let payload = match format {
        CliFormat::Codex if raw["payload"]["type"] == "message" => &raw["payload"],
        CliFormat::Droid if raw["type"] == "message" => &raw["message"],
        CliFormat::Claude => &raw["message"],
        _ => return false,
    };
    if payload["role"] != "user" {
        return false;
    }
    let content = &payload["content"];
    let visible = content
        .as_str()
        .is_some_and(|text| !py_strip(text).is_empty())
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                ) && block["text"]
                    .as_str()
                    .is_some_and(|text| !py_strip(text).is_empty())
            })
        });
    visible && (!matches!(format, CliFormat::Codex) || !is_instruction_dump(&content_text(content)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_line_pattern_requires_a_git_header() {
        assert_eq!(
            commit_outcome(
                "Bash",
                &json!({"command": "git -C /repo commit -m x"}),
                Some("noise\n[λ abc1234]\u{85}title\n")
            )
            .as_deref(),
            Some("commit abc1234 title")
        );
        assert!(
            commit_outcome(
                "Bash",
                &json!({"command": "git commit -m x"}),
                Some("[main xyz] title\n")
            )
            .is_none()
        );
    }
}
