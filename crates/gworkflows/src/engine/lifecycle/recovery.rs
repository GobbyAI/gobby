//! Blocked-tool, failed-tool and edit/write recovery state: core.py:427-479 and :627-669,
//! event_utils.py:157-190, block_batching.py:96-129, blocked_tool_recovery.py:208-234 and
//! evaluation.py:270-291.

use std::future::{Future, ready};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use gobby_core::tool_outcomes::{ToolOutcomeStatus, hook_event_tool_outcome};
use serde_json::{Map, Value, json};

use crate::condition::value::{Value as ConditionValue, truthy as holds};
use crate::condition::{Args, Condition, FunctionSet, HelperError, HelperFuture, Scope};
use crate::event::SessionSource;

use super::super::pass::{BlockGate, GATE_HEADER};
use super::state::{State, count, truthy};

const BLOCK_COUNT: &str = "consecutive_tool_blocks";
const BATCH_COUNTED: &str = "_last_blocked_batch_counted";
const LAST_BLOCKED_TOOL: &str = "_last_blocked_tool";
const LAST_BLOCKED_RULE_NAME: &str = "_last_blocked_rule_name";
const LAST_BLOCKED_REASON: &str = "_last_blocked_reason";
const RECOVERY_CONDITIONS: &str = "_last_blocked_recovery_conditions";
const TOOL_BLOCK_PENDING: &str = "tool_block_pending";
const EDIT_WRITE_PENDING: &str = "edit_write_pending";
const EDIT_WRITE_STOP_BLOCKS: &str = "edit_write_stop_blocks";
/// event_utils.py:160.
const EDIT_WRITE_PENDING_PROCESS: &str = "edit_write_pending_process";
/// core.py:655.
const EDIT_WRITE_STOP_LIMIT: i64 = 3;

/// core.py:643-646.
const TOOL_FAILURE_REASON: &str = "Rule enforced by Gobby: [tool-failure-recovery]\nA tool just failed. Read the error and recover — do not stop.";
/// core.py:658-662.
const EDIT_WRITE_REASON: &str = "Rule enforced by Gobby: [edit-write-recovery]\nYour last file mutation attempt failed. Read the error and retry — do not stop.";

/// blocking.py:132-137.
const GOBBY_PROXY_PREFIXES: [&str; 3] = ["mcp__gobby__", "mcp_gobby_", "gobby__"];
const GOBBY_CALL_TOOL: &str = "mcp__gobby__call_tool";

/// A hardcoded decision recorded before the rule loop runs (core.py:619-669).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Override {
    None,
    Allow,
    Block(&'static str),
}

/// Retry accounting for a repeat of the last blocked tool (core.py:427-447).
pub(super) fn charge_retry(state: &mut State, data: &Map<String, Value>, source: SessionSource) {
    if !truthy(state.scope_get(LAST_BLOCKED_TOOL)) {
        return;
    }
    // core.py:428-431 (event_utils.py:81-87): a pipeline's direct call_tool clears the block
    // state, so the next real tool starts from 0. The admitted source decides, not the payload.
    if source == SessionSource::Pipeline
        && data
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(is_gobby_call_tool)
    {
        state.scope_set(BLOCK_COUNT, json!(0));
        clear_recovery(state, true);
        return;
    }
    let same = state
        .scope_get(LAST_BLOCKED_TOOL)
        .and_then(Value::as_str)
        .is_some_and(|last| last == tool_identity(data));
    if !same {
        state.scope_set(BLOCK_COUNT, json!(0));
        return;
    }
    // core.py:436-438: a repeat that remediates the last block starts from 0.
    if remediates(state, data) {
        state.scope_set(BLOCK_COUNT, json!(0));
        clear_recovery(state, true);
        return;
    }
    // register_blocked_attempt (block_batching.py:105-123).
    if truthy(state.scope_get(BATCH_COUNTED)) {
        return;
    }
    let charged = count(state.scope_get(BLOCK_COUNT)) + 1;
    state.scope_set(BLOCK_COUNT, json!(charged));
    if delivers_batch_boundary(source) {
        state.scope_set(BATCH_COUNTED, json!(true));
    }
}

/// `is_blocked_tool_recovery_remediation` (blocked_tool_recovery.py:217-234): whether a stored
/// recovery condition holds over exactly the tool data as `event` and the block scope as
/// `variables`. No function is admitted, so a call anywhere refuses the whole condition, where
/// Python refuses only a call it reaches: `True or f()` holds there and never here (ruling,
/// #26431). Non-strings are skipped; an entry that fails is logged and skipped. `remember_block`
/// is the only producer of the conditions.
fn remediates(state: &State, data: &Map<String, Value>) -> bool {
    let Some(Value::Array(conditions)) = state.scope_get(RECOVERY_CONDITIONS) else {
        return false;
    };
    let mut sources = conditions.iter().filter_map(Value::as_str).peekable();
    if sources.peek().is_none() {
        return false;
    }
    let roots = (
        ConditionValue::from_json(&Value::Object(data.clone())),
        ConditionValue::from_json(&Value::Object(state.scope().cloned().unwrap_or_default())),
    );
    let (Ok(event), Ok(variables)) = roots else {
        tracing::warn!("blocked-tool recovery conditions skipped: unconvertible evaluation roots");
        return false;
    };
    let mut scope = RemediationScope { event, variables };
    sources.any(|source| {
        let evaluated = Condition::prepare(source, &FunctionSet::exact(|_| false))
            .ok()
            .and_then(|condition| {
                // No function can be called, so evaluation never waits.
                let mut evaluation = pin!(condition.evaluate(&mut scope));
                match evaluation
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                {
                    Poll::Ready(Ok(value)) => Some(holds(&value)),
                    Poll::Ready(Err(_)) | Poll::Pending => None,
                }
            });
        evaluated.unwrap_or_else(|| {
            tracing::warn!("invalid blocked-tool recovery condition");
            false
        })
    })
}

/// The two roots a recovery condition reads, and no functions.
struct RemediationScope {
    event: ConditionValue,
    variables: ConditionValue,
}

impl Scope for RemediationScope {
    fn variable(&self, name: &str) -> Option<ConditionValue> {
        match name {
            "event" => Some(self.event.clone()),
            "variables" => Some(self.variables.clone()),
            _ => None,
        }
    }

    fn has_function(&self, _name: &str) -> bool {
        false
    }

    fn call<'a>(&'a mut self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        Box::pin(ready(Err(HelperError::Exception)))
    }
}

/// `remember_blocked_tool_recovery_state` (blocked_tool_recovery.py:193-205) for an original
/// BeforeTool block, on the block scope (evaluation.py:384-395). The rule name is `rule_name`,
/// else the one in the reason's standard header, else `rule-engine-block`; the conditions are
/// the gates' nonempty `recovery_when`. A retry-limit escalation never calls this.
pub(super) fn remember_block(
    state: &mut State,
    data: &Map<String, Value>,
    rule_name: Option<&str>,
    reason: &str,
    gates: &[BlockGate],
) {
    let rule_name = rule_name
        .filter(|name| !name.is_empty())
        .or_else(|| header_rule_name(reason))
        .unwrap_or("rule-engine-block");
    let conditions = gates
        .iter()
        .filter_map(|gate| gate.recovery_when.as_deref())
        .filter(|condition| !condition.is_empty())
        .map(Value::from)
        .collect();
    state.scope_set(LAST_BLOCKED_TOOL, json!(tool_identity(data)));
    state.scope_set(LAST_BLOCKED_RULE_NAME, json!(rule_name));
    state.scope_set(LAST_BLOCKED_REASON, json!(reason));
    state.scope_set(RECOVERY_CONDITIONS, Value::Array(conditions));
}

/// `extract_rule_name` (blocked_tool_recovery.py:33-40): the first `[name]` of the standard
/// header.
pub(super) fn header_rule_name(reason: &str) -> Option<&str> {
    reason
        .strip_prefix(GATE_HEADER)?
        .strip_prefix('[')?
        .split_once(']')
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty())
}

/// `close_response_batch` on PostToolBatch (core.py:453-456).
pub(super) fn close_batch(state: &mut State) {
    state.scope_set(BATCH_COUNTED, json!(false));
}

/// The turn-start reset and initial server discovery (core.py:458-479). Returns the
/// discovery `mcp_call` when this turn seeds it.
pub(super) fn turn_start(state: &mut State) -> Option<Value> {
    let blocked_turn = truthy(state.pop("_blocked_turn_end_pending").as_ref());
    state.set(BLOCK_COUNT, json!(0));
    clear_recovery(state, false);
    state.set(TOOL_BLOCK_PENDING, json!(false));
    if !blocked_turn {
        state.set("stop_attempts", json!(0));
        state.set("_block_reasons_shown", json!([]));
    }
    if truthy(state.get("servers_listed")) {
        return None;
    }
    // The hook receipt marks discovery complete after the inventory was captured.
    Some(json!({
        "server": "_proxy",
        "tool": "list_mcp_servers",
        "arguments": {"name_filter": "gobby-*"},
        "inject_result": true,
    }))
}

/// `_is_write_like_event_data` (event_utils.py:193-197).
pub(super) fn is_write_like(data: &Map<String, Value>) -> bool {
    truthy(data.get("canonical_repo_mutation"))
        || data.get("canonical_tool_kind").and_then(Value::as_str) == Some("write")
}

/// `mark_edit_write_pending` (event_utils.py:164-177): true when this call armed the mark.
pub(super) fn mark_edit_write(state: &mut State, token: &str) -> bool {
    if outcome_lost(state, token) {
        clear_edit_write(state);
    }
    let armed = !truthy(state.scope_get(EDIT_WRITE_PENDING));
    state.scope_set(EDIT_WRITE_PENDING, json!(true));
    state.scope_set(EDIT_WRITE_PENDING_PROCESS, json!(token));
    armed
}

/// `_clear_edit_write_state` (event_utils.py:186-190).
pub(super) fn clear_edit_write(state: &mut State) {
    state.scope_set(EDIT_WRITE_PENDING, json!(false));
    state.scope_set(EDIT_WRITE_STOP_BLOCKS, json!(0));
    state.scope_pop(EDIT_WRITE_PENDING_PROCESS);
}

/// The stop overrides (core.py:627-669), ending with the subagent scope drop.
pub(super) fn stop_override(
    state: &mut State,
    turn_end: bool,
    subagent_stop: bool,
    token: &str,
) -> Override {
    let decision = if turn_end && truthy(state.get("force_allow_stop")) {
        state.set("force_allow_stop", json!(false));
        if truthy(state.get("task_claimed")) {
            Override::None
        } else {
            Override::Allow
        }
    } else if (turn_end || subagent_stop) && truthy(state.scope_get(TOOL_BLOCK_PENDING)) {
        state.scope_set(TOOL_BLOCK_PENDING, json!(false));
        Override::Block(TOOL_FAILURE_REASON)
    } else if (turn_end || subagent_stop) && truthy(state.scope_get(EDIT_WRITE_PENDING)) {
        let blocks = count(state.scope_get(EDIT_WRITE_STOP_BLOCKS));
        if outcome_lost(state, token) {
            clear_edit_write(state);
            Override::None
        } else if blocks < EDIT_WRITE_STOP_LIMIT {
            state.scope_set(EDIT_WRITE_STOP_BLOCKS, json!(blocks + 1));
            Override::Block(EDIT_WRITE_REASON)
        } else {
            clear_edit_write(state);
            Override::None
        }
    } else {
        Override::None
    };
    if subagent_stop && !matches!(decision, Override::Block(_)) {
        state.drop_scope();
    }
    decision
}

/// `_manage_after_tool_recovery_state` (evaluation.py:270-291).
pub(super) fn after_tool(
    state: &mut State,
    data: &Map<String, Value>,
    metadata: &Map<String, Value>,
) {
    let outcome = hook_event_tool_outcome(
        &Value::Object(data.clone()),
        &Value::Object(metadata.clone()),
    );
    if outcome.status == ToolOutcomeStatus::Failed {
        state.scope_set(TOOL_BLOCK_PENDING, json!(true));
        if is_catastrophic_failure(data.get("tool_output")) {
            state.set("force_allow_stop", json!(true));
        }
        return;
    }
    let had_pending_failure = truthy(state.scope_get(TOOL_BLOCK_PENDING));
    state.scope_set(TOOL_BLOCK_PENDING, json!(false));
    clear_recovery(state, true);
    state.scope_set(BLOCK_COUNT, json!(0));
    if truthy(state.scope_get(EDIT_WRITE_PENDING)) && (is_write_like(data) || !had_pending_failure)
    {
        clear_edit_write(state);
    }
}

fn is_catastrophic_failure(output: Option<&Value>) -> bool {
    let Ok(output) = super::super::agent_tools::python_text(output, "") else {
        return false;
    };
    let output = gobby_runtime::pystr::lower(&output);
    [
        "out of usage",
        "rate limit",
        "quota exceeded",
        "billing",
        "account suspended",
    ]
    .into_iter()
    .any(|phrase| output.contains(phrase))
}

/// `_get_tool_identity` (event_utils.py:29-54).
pub fn tool_identity(data: &Map<String, Value>) -> String {
    let name = match data.get("tool_name") {
        None => String::new(),
        Some(Value::String(name)) => name.clone(),
        Some(other) => other.to_string(),
    };
    if is_gobby_call_tool(&name) {
        if name == GOBBY_CALL_TOOL
            && let (Some(server), Some(tool)) = (
                non_empty(data.get("mcp_server")),
                non_empty(data.get("mcp_tool")),
            )
        {
            return format!("{server}:{tool}");
        }
        if let Some(input) = data.get("tool_input").and_then(Value::as_object)
            && let (Some(server), Some(tool)) = (
                non_empty(input.get("server_name")),
                non_empty(input.get("tool_name")),
            )
        {
            return format!("{server}:{tool}");
        }
        return name;
    }
    if name.starts_with("mcp__") {
        let parts: Vec<&str> = name.splitn(3, "__").collect();
        if let [_, server, tool] = parts.as_slice()
            && !server.is_empty()
            && !tool.is_empty()
        {
            return format!("{server}:{tool}");
        }
    }
    name
}

/// The nonempty tool suffix of a provider's spelling of the Gobby proxy.
pub(in crate::engine) fn gobby_proxy_suffix(name: &str) -> Option<&str> {
    GOBBY_PROXY_PREFIXES.into_iter().find_map(|prefix| {
        name.strip_prefix(prefix)
            .filter(|suffix| !suffix.is_empty())
    })
}

/// `is_gobby_call_tool` (blocking.py:139-153), for the one name it asks about.
pub(in crate::engine) fn is_gobby_call_tool(name: &str) -> bool {
    gobby_proxy_suffix(name).unwrap_or(name) == "call_tool"
}

fn non_empty(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// `delivers_response_batch_boundary` (block_batching.py:96-102) over
/// `EVENT_TYPE_CLI_SUPPORT[POST_TOOL_BATCH]` (hooks/events.py:360-363): Claude only.
fn delivers_batch_boundary(source: SessionSource) -> bool {
    source == SessionSource::Claude
}

/// `clear_blocked_tool_recovery_state` (blocked_tool_recovery.py:208-214), on the block scope
/// (`scoped`) or on the flat variables.
fn clear_recovery(state: &mut State, scoped: bool) {
    let writes = [
        (LAST_BLOCKED_TOOL, json!("")),
        (LAST_BLOCKED_RULE_NAME, json!("")),
        (LAST_BLOCKED_REASON, json!("")),
        (RECOVERY_CONDITIONS, json!([])),
        (BATCH_COUNTED, json!(false)),
    ];
    for (key, value) in writes {
        if scoped {
            state.scope_set(key, value);
        } else {
            state.set(key, value);
        }
    }
}

/// `edit_write_outcome_lost` (event_utils.py:180-183).
fn outcome_lost(state: &State, token: &str) -> bool {
    match state.scope_get(EDIT_WRITE_PENDING_PROCESS) {
        None | Some(Value::Null) => false,
        Some(recorded) => recorded.as_str() != Some(token),
    }
}
