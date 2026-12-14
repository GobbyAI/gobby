//! Context pressure guidance (workflows/observer_context_usage.py). Turn start runs
//! `detect_context_compact_guidance` (:83-161); an after-tool event runs
//! `detect_mid_turn_context_compact_guidance` (:164-241), as observer_dispatch.py:149-187
//! dispatches them.

use serde_json::{Map, Value};

use super::ObserverResult;
use super::handoff_epoch::{
    Gate, HANDOFF_RESULT_VARIABLE, HANDOFF_UNAVAILABLE_VARIABLE, handoff_gate,
    record_handoff_result, reset_epoch_state,
};
use super::reads::{ContextConfig, ObserverRead, ObserverReads, ReadDeadline, SessionRow};
use super::values::{Scratch, int_or_none, py_eq_int};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::segments::truthy;
use uuid::Uuid;

// observer_context_usage.py:21-30.
const DEFAULT_WARN_TOKENS: i64 = 200_000;
const DEFAULT_BLOCK_TOKENS: i64 = 256_000;
const DEFAULT_SMALL_WINDOW_TOKENS: i64 = 256_000;
const DEFAULT_SMALL_WINDOW_WARN_RATIO: f64 = 0.50;
const DEFAULT_SMALL_WINDOW_BLOCK_RATIO: f64 = 0.75;
const DEFAULT_EXTENDED_WINDOW_TOKENS: i64 = 500_000;
const DEFAULT_EXTENDED_WARN_TOKENS: i64 = 250_000;
const DEFAULT_EXTENDED_BLOCK_TOKENS: i64 = 300_000;
const DEFAULT_WARN_EVERY_TOOL_CALLS: i64 = 5;
const UNKNOWN_USAGE_TURN_FALLBACK: i64 = 10;

// observer_context_usage.py:33-36.
pub(super) const PRESSURE_BAND_VARIABLE: &str = "context_compact_mid_turn_pressure_band";
pub(super) const TOOL_CALLS_SINCE_NUDGE_VARIABLE: &str = "context_compact_tool_calls_since_nudge";
pub(super) const BLOCK_MESSAGE_VARIABLE: &str = "context_compact_block_message";
pub(super) const UNKNOWN_ANNOUNCED_VARIABLE: &str = "context_compact_unknown_announced";
const GUIDANCE_KIND_VARIABLE: &str = "context_compact_guidance_kind";
const GUIDANCE_MESSAGE_VARIABLE: &str = "context_compact_guidance_message";
/// hooks/compaction_ownership.py:50.
const HOLD_OPEN_FLAG: &str = "_compaction_hold_open";

/// observer_context_usage.py:38-48.
const NON_RETRYABLE_HANDOFF_ERROR_CODES: [&str; 7] = [
    "terminal_target_unavailable",
    "terminal_target_not_live",
    "unsupported_session_type",
    "web_chat_registry_unavailable",
    "no_compaction_command",
    "interrupt_observation_unavailable",
    "headless_agent_run",
];

/// observer_context_usage.py:50-54.
const UNKNOWN_USAGE_MESSAGE: &str = "Context usage has been unknown for 10 non-plan turns. \
Call `gobby-sessions:set_handoff` with `clear_session=false` and a concise structured \
handoff at the next clean boundary.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Band {
    None,
    Warn,
    Block,
}

impl Band {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Warn => "warn",
            Self::Block => "block",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Thresholds {
    warn: i64,
    block: i64,
    every: i64,
}

/// A failed session read: the caller keeps the session's prior pressure state
/// (observer_context_usage.py:357-377).
enum SessionReadFailed {
    Unavailable,
    Deadline,
}

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    let hold_open = matches!(event.metadata.get(HOLD_OPEN_FLAG), Some(Value::Bool(true)));
    let config = reads.context_config();
    let mut scratch = Scratch::new(variables);
    let guided = match event.event_type {
        HookEventType::BeforeAgent => {
            turn_start(reads, session_id, &mut scratch, config.as_ref(), hold_open).await
        }
        HookEventType::AfterTool => {
            mid_turn(
                reads,
                event,
                session_id,
                &mut scratch,
                config.as_ref(),
                hold_open,
            )
            .await
        }
        _ => return ObserverResult::Unchanged,
    };
    match guided {
        Ok(()) => scratch.finish(),
        Err(ReadDeadline) => ObserverResult::Deadline,
    }
}

/// `_load_session` (:357-373), by the verified driver session id.
async fn load_session(
    reads: &dyn ObserverReads,
    session_id: Uuid,
) -> Result<Option<SessionRow>, SessionReadFailed> {
    match reads.session(session_id).await {
        ObserverRead::Available(session) => Ok(Some(session)),
        ObserverRead::Missing => Ok(None),
        ObserverRead::Unavailable => Err(SessionReadFailed::Unavailable),
        ObserverRead::Deadline => Err(SessionReadFailed::Deadline),
    }
}

/// `detect_context_compact_guidance` (:83-161).
async fn turn_start(
    reads: &dyn ObserverReads,
    session_id: Uuid,
    scratch: &mut Scratch<'_>,
    config: Option<&ContextConfig>,
    hold_open: bool,
) -> Result<(), ReadDeadline> {
    let gate = handoff_gate(scratch);
    let turns_since_compact = turns_since_compact(scratch);
    let pending_reset = hold_open
        || (scratch.is_true("pending_context_reset")
            && !is_stale_pending_reset(scratch, turns_since_compact));
    if scratch.is_false("native_terminal_hosted") {
        scratch.set(GUIDANCE_KIND_VARIABLE, "");
        scratch.set(GUIDANCE_MESSAGE_VARIABLE, "");
        if gate == Some(Gate::Pending) || pending_reset {
            reset_epoch_state(scratch);
        }
        write_band(scratch, Band::None, None);
        return Ok(());
    }
    let skip_session_lookup = gate.is_some() || pending_reset || is_plan_mode(scratch);
    // A failed read leaves the previous guidance and turn counters intact (:108-112); nothing
    // has been written yet.
    let session = if skip_session_lookup {
        None
    } else {
        match load_session(reads, session_id).await {
            Ok(session) => session,
            Err(SessionReadFailed::Unavailable) => return Ok(()),
            Err(SessionReadFailed::Deadline) => return Err(ReadDeadline),
        }
    };
    scratch.set(GUIDANCE_KIND_VARIABLE, "");
    scratch.set(GUIDANCE_MESSAGE_VARIABLE, "");

    if gate == Some(Gate::Pending) || pending_reset {
        reset_epoch_state(scratch);
        return Ok(());
    }
    if gate == Some(Gate::Failed) {
        let result = scratch
            .get(HANDOFF_RESULT_VARIABLE)
            .and_then(Value::as_object)
            .cloned();
        if let Some(guidance) = result
            .as_ref()
            .and_then(|result| result.get("retry_guidance"))
            .and_then(Value::as_str)
        {
            scratch.set(GUIDANCE_KIND_VARIABLE, "failed");
            scratch.set(GUIDANCE_MESSAGE_VARIABLE, guidance);
        }
        if result
            .as_ref()
            .is_some_and(|result| matches!(result.get("delivery_failed"), Some(Value::Bool(true))))
        {
            return Ok(());
        }
        scratch.set(HANDOFF_RESULT_VARIABLE, Value::Null);
        return Ok(());
    }

    if is_plan_mode(scratch) {
        write_band(scratch, Band::None, None);
        return Ok(());
    }

    record_turn_seq(scratch);
    if is_stale_pending_reset(scratch, turns_since_compact) {
        scratch.set("pending_context_reset", false);
    }
    scratch.set("turns_since_compact", turns_since_compact);

    let Some(used) = used_tokens(session.as_ref()) else {
        write_band(scratch, Band::None, None);
        if turns_since_compact >= UNKNOWN_USAGE_TURN_FALLBACK
            && !scratch.is_true(UNKNOWN_ANNOUNCED_VARIABLE)
        {
            scratch.set(GUIDANCE_KIND_VARIABLE, "unknown");
            scratch.set(GUIDANCE_MESSAGE_VARIABLE, UNKNOWN_USAGE_MESSAGE);
            scratch.set(UNKNOWN_ANNOUNCED_VARIABLE, true);
        }
        return Ok(());
    };

    let window = session.as_ref().and_then(|session| session.context_window);
    let thresholds = thresholds(config, window);
    let mut band = pressure_band(used, thresholds);
    if scratch.is_true(HANDOFF_UNAVAILABLE_VARIABLE) && band == Band::Block {
        band = Band::Warn;
    }
    write_band(scratch, band, Some((used, thresholds)));
    if band == Band::None {
        return Ok(());
    }
    scratch.set(GUIDANCE_KIND_VARIABLE, band.as_str());
    scratch.set(
        GUIDANCE_MESSAGE_VARIABLE,
        guidance_message(band, used, thresholds),
    );
    Ok(())
}

/// `detect_mid_turn_context_compact_guidance` (:164-241). Python assigns the blank guidance and
/// the handoff result (:174-177) before the session read (:196-199), so a failed read keeps
/// those writes.
async fn mid_turn(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    session_id: Uuid,
    scratch: &mut Scratch<'_>,
    config: Option<&ContextConfig>,
    hold_open: bool,
) -> Result<(), ReadDeadline> {
    scratch.set(GUIDANCE_KIND_VARIABLE, "");
    scratch.set(GUIDANCE_MESSAGE_VARIABLE, "");
    record_handoff_result(event, session_id, scratch);

    if scratch.is_false("native_terminal_hosted") {
        write_band(scratch, Band::None, None);
        return Ok(());
    }
    let gate = handoff_gate(scratch);
    let stored_turns = int_or_none(scratch.get("turns_since_compact")).unwrap_or(0);
    let pending_reset = hold_open
        || (scratch.is_true("pending_context_reset")
            && !is_stale_pending_reset(scratch, stored_turns));
    if pending_reset || is_plan_mode(scratch) || gate == Some(Gate::Pending) {
        write_band(scratch, Band::None, None);
        scratch.set(TOOL_CALLS_SINCE_NUDGE_VARIABLE, 0);
        return Ok(());
    }

    let session = match load_session(reads, session_id).await {
        Ok(session) => session,
        Err(SessionReadFailed::Unavailable) => return Ok(()),
        Err(SessionReadFailed::Deadline) => return Err(ReadDeadline),
    };
    if is_stale_pending_reset(scratch, stored_turns) {
        scratch.set("pending_context_reset", false);
    }
    let Some(used) = used_tokens(session.as_ref()) else {
        write_band(scratch, Band::None, None);
        return Ok(());
    };

    let window = session.as_ref().and_then(|session| session.context_window);
    let thresholds = thresholds(config, window);
    let previous_band = match scratch.get(PRESSURE_BAND_VARIABLE) {
        Some(value) if truthy(value) => value.as_str().unwrap_or("").to_owned(),
        _ => "none".to_owned(),
    };
    let mut band = pressure_band(used, thresholds);
    let mut message: Option<String> = None;

    let result = scratch
        .get(HANDOFF_RESULT_VARIABLE)
        .and_then(Value::as_object)
        .cloned();
    let delivery_failed = result
        .as_ref()
        .is_some_and(|result| matches!(result.get("delivery_failed"), Some(Value::Bool(true))));
    if let Some(result) = result.as_ref().filter(|result| {
        gate == Some(Gate::Failed) && matches!(result.get("compacted"), Some(Value::Bool(false)))
    }) && !delivery_failed
    {
        if result
            .get("error_code")
            .and_then(Value::as_str)
            .is_some_and(|code| NON_RETRYABLE_HANDOFF_ERROR_CODES.contains(&code))
        {
            scratch.set(HANDOFF_UNAVAILABLE_VARIABLE, true);
            if band == Band::Block {
                band = Band::Warn;
            }
        }
        message = Some(failed_handoff_message(used, result));
        scratch.set(HANDOFF_RESULT_VARIABLE, Value::Null);
    }
    if scratch.is_true(HANDOFF_UNAVAILABLE_VARIABLE) && band == Band::Block {
        band = Band::Warn;
    }

    write_band(scratch, band, Some((used, thresholds)));
    if band == Band::None {
        scratch.set(TOOL_CALLS_SINCE_NUDGE_VARIABLE, 0);
        return Ok(());
    }
    let counter = int_or_none(scratch.get(TOOL_CALLS_SINCE_NUDGE_VARIABLE))
        .unwrap_or(0)
        .saturating_add(1);
    scratch.set(TOOL_CALLS_SINCE_NUDGE_VARIABLE, counter);
    let band_rose = matches!(
        (previous_band.as_str(), band),
        ("none", Band::Warn) | ("none", Band::Block) | ("warn", Band::Block)
    );
    let announce =
        band_rose || counter >= thresholds.every || band == Band::Block || message.is_some();
    if !announce {
        return Ok(());
    }
    scratch.set(TOOL_CALLS_SINCE_NUDGE_VARIABLE, 0);
    scratch.set(GUIDANCE_KIND_VARIABLE, band.as_str());
    let message = message.unwrap_or_else(|| guidance_message(band, used, thresholds));
    scratch.set(GUIDANCE_MESSAGE_VARIABLE, message);
    Ok(())
}

/// `_used_tokens_from_session` (:380-386).
fn used_tokens(session: Option<&SessionRow>) -> Option<i64> {
    session?.context_used_tokens.filter(|used| *used >= 0)
}

fn positive_int(value: Option<i64>, default: i64) -> i64 {
    value.filter(|value| *value > 0).unwrap_or(default)
}

fn positive_float(value: Option<f64>, default: f64) -> f64 {
    value.filter(|value| *value > 0.0).unwrap_or(default)
}

/// Python's `round()` of a float to an int: half to even.
fn py_round(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// `_thresholds` (:389-423).
fn thresholds(config: Option<&ContextConfig>, window: Option<i64>) -> Thresholds {
    let field = |read: fn(&ContextConfig) -> Option<i64>| config.and_then(read);
    let warn = positive_int(field(|config| config.warn_tokens), DEFAULT_WARN_TOKENS);
    let block = positive_int(field(|config| config.block_tokens), DEFAULT_BLOCK_TOKENS);
    let small_window = positive_int(
        field(|config| config.small_window_tokens),
        DEFAULT_SMALL_WINDOW_TOKENS,
    );
    let extended_window = positive_int(
        field(|config| config.extended_window_tokens),
        DEFAULT_EXTENDED_WINDOW_TOKENS,
    );
    let every = positive_int(
        field(|config| config.warn_every_tool_calls),
        DEFAULT_WARN_EVERY_TOOL_CALLS,
    );
    let Some(window) = window.filter(|window| *window > 0) else {
        return Thresholds { warn, block, every };
    };
    if window < small_window {
        let warn_ratio = positive_float(
            config.and_then(|config| config.small_window_warn_ratio),
            DEFAULT_SMALL_WINDOW_WARN_RATIO,
        );
        let block_ratio = positive_float(
            config.and_then(|config| config.small_window_block_ratio),
            DEFAULT_SMALL_WINDOW_BLOCK_RATIO,
        );
        return Thresholds {
            warn: py_round(window as f64 * warn_ratio),
            block: py_round(window as f64 * block_ratio),
            every,
        };
    }
    if window >= extended_window {
        return Thresholds {
            warn: positive_int(
                field(|config| config.extended_warn_tokens),
                DEFAULT_EXTENDED_WARN_TOKENS,
            ),
            block: positive_int(
                field(|config| config.extended_block_tokens),
                DEFAULT_EXTENDED_BLOCK_TOKENS,
            ),
            every,
        };
    }
    Thresholds { warn, block, every }
}

/// `_write_band` (:426-437): the block message is written on every band write, blank unless
/// the band is `block`.
fn write_band(scratch: &mut Scratch<'_>, band: Band, usage: Option<(i64, Thresholds)>) {
    scratch.set(PRESSURE_BAND_VARIABLE, band.as_str());
    let message = match usage {
        Some((used, thresholds)) if band == Band::Block => block_message(used, thresholds),
        _ => String::new(),
    };
    scratch.set(BLOCK_MESSAGE_VARIABLE, message);
}

/// `_is_plan_mode` (:440-445).
fn is_plan_mode(scratch: &Scratch<'_>) -> bool {
    scratch.truthy("plan_mode")
        || py_eq_int(scratch.get("mode_level"), 0)
        || scratch.get("chat_mode").and_then(Value::as_str) == Some("plan")
}

/// `_current_turn_seq` (:448-453).
fn current_turn_seq(scratch: &Scratch<'_>) -> i64 {
    match int_or_none(scratch.get("parent_turn_seq")) {
        Some(parent) => parent.saturating_add(1),
        None => int_or_none(scratch.get("_context_usage_turn_seq"))
            .unwrap_or(0)
            .saturating_add(1),
    }
}

/// `_record_turn_seq` (:456-459).
fn record_turn_seq(scratch: &mut Scratch<'_>) {
    if int_or_none(scratch.get("parent_turn_seq")).is_none() {
        let sequence = current_turn_seq(scratch);
        scratch.set("_context_usage_turn_seq", sequence);
    }
}

/// `_turns_since_compact` (:462-468).
fn turns_since_compact(scratch: &Scratch<'_>) -> i64 {
    match int_or_none(scratch.get("last_compacted_turn_seq")) {
        Some(last) => current_turn_seq(scratch).saturating_sub(last).max(0),
        None => int_or_none(scratch.get("turns_since_compact"))
            .unwrap_or(0)
            .saturating_add(1),
    }
}

/// `_is_stale_pending_reset` (:471-478).
fn is_stale_pending_reset(scratch: &Scratch<'_>, turns_since_compact: i64) -> bool {
    scratch.is_true("pending_context_reset") && turns_since_compact > 0
}

/// `_pressure_band` (:481-486).
fn pressure_band(used: i64, thresholds: Thresholds) -> Band {
    if used >= thresholds.block {
        Band::Block
    } else if used >= thresholds.warn {
        Band::Warn
    } else {
        Band::None
    }
}

/// `_format_tokens` (:520-521): `f"{round(used / 1000)}k"`.
fn format_tokens(tokens: i64) -> String {
    format!("{}k", py_round(tokens as f64 / 1000.0))
}

/// `_guidance_message` (:489-496).
fn guidance_message(band: Band, used: i64, thresholds: Thresholds) -> String {
    if band == Band::Block {
        return block_message(used, thresholds);
    }
    format!(
        "Context is {} tokens (warn {}; block {}). Prepare a concise structured handoff. \
         This warning repeats every turn and at the configured tool-call cadence.",
        format_tokens(used),
        format_tokens(thresholds.warn),
        format_tokens(thresholds.block),
    )
}

/// `_block_message` (:499-507).
fn block_message(used: i64, thresholds: Thresholds) -> String {
    format!(
        "Context is {} tokens (warn {}; block {}). Tool use is blocked until a handoff compacts \
         the session. Call get_tool_schema(server_name=\"gobby-sessions\", \
         tool_name=\"feedback\"), then gobby-sessions:feedback with \
         observations=[] when there is nothing to report. Then call set_handoff last \
         with a bounded handoff.",
        format_tokens(used),
        format_tokens(thresholds.warn),
        format_tokens(thresholds.block),
    )
}

/// `_failed_handoff_message` (:510-517), over the handoff result read before it is cleared.
fn failed_handoff_message(used: i64, result: &Map<String, Value>) -> String {
    let detail = result
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("unknown reason");
    format!(
        "Context is {} tokens. set_handoff could not compact ({detail}). \
         Hand off manually or run the CLI's own compact command.",
        format_tokens(used),
    )
}
