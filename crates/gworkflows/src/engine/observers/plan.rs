//! Plan mode resolution and reconciliation (workflows/observer_plan_mode.py). Turn start
//! resolves the mode from its authoritative source (:64-145); tool and turn-end events apply
//! the provider-stamped native mode (:148-184), as observer_dispatch.py:104-120 and :168-178
//! dispatch them.

use serde_json::{Map, Value};

use super::ObserverResult;
use super::plan_markers::detect_plan_mode_from_context;
use super::reads::{ObserverRead, ObserverReads, ReadDeadline, SessionRow};
use super::values::{Scratch, json_object, py_eq_int};
use crate::event::{HookEvent, HookEventType, SessionSource};
use crate::normalize::pyre::py_isspace;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Plan,
    Normal,
    Bypass,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Normal => "normal",
            Self::Bypass => "bypass",
        }
    }

    /// `compute_mode_level` (:48-56) over a normalized mode.
    pub(super) fn level(self) -> i64 {
        match self {
            Self::Plan => 0,
            Self::Normal => 1,
            Self::Bypass => 2,
        }
    }
}

/// `_normalize_mode` (:201-205): strip whitespace, `_` and `-`, lowercase, then the alias
/// table (:30-43).
pub(super) fn normalize_mode(value: Option<&Value>) -> Option<Mode> {
    let key: String = value?
        .as_str()?
        .chars()
        .filter(|ch| !(py_isspace(*ch) || *ch == '_' || *ch == '-'))
        .collect::<String>()
        .to_lowercase();
    match key.as_str() {
        "plan" | "planning" => Some(Mode::Plan),
        "normal" | "act" | "acceptedits" | "default" | "execute" => Some(Mode::Normal),
        "bypass" | "bypasspermissions" | "auto" | "fullauto" | "yolo" => Some(Mode::Bypass),
        _ => None,
    }
}

/// `_provider_native_mode` (:208-221).
fn provider_native_mode(data: &Map<String, Value>) -> Option<Mode> {
    [
        "permission_mode",
        "permissionMode",
        "approval_mode",
        "approvalMode",
        "current_mode",
        "currentMode",
        "mode",
    ]
    .into_iter()
    .find_map(|key| normalize_mode(data.get(key)))
}

/// `_apply_resolved_mode` (:224-261) with `_set_plan_mode` (:264-273). Every assignment is a
/// write, so leaving plan mode writes `chat_mode` even when it already holds the mode
/// (:241-242).
pub(super) fn apply_resolved_mode(scratch: &mut Scratch<'_>, mode: Mode, persist_plan_mode: bool) {
    let level = mode.level();
    let persist_mode = mode != Mode::Plan || persist_plan_mode;
    let level_changed = !py_eq_int(scratch.get("mode_level"), level);
    let is_plan = level == 0;
    let plan_changed = scratch.truthy("plan_mode") != is_plan;
    if plan_changed {
        if is_plan && !scratch.truthy("plan_mode") {
            scratch.set("plan_memory_write_nudge_fired", false);
        }
        if !is_plan {
            scratch.set("plan_skill_directive_delivered", false);
        }
        scratch.set("plan_mode", is_plan);
    }
    if persist_mode {
        scratch.set("chat_mode", mode.as_str());
    }
    if level_changed {
        scratch.set("mode_level", level);
    }
    if !is_plan && scratch.truthy("plan_skill_loaded") {
        scratch.set("plan_skill_loaded", false);
    }
}

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    match event.event_type {
        HookEventType::BeforeAgent => resolve_plan_mode(reads, event, variables, session_id).await,
        HookEventType::BeforeTool
        | HookEventType::AfterTool
        | HookEventType::AfterAgent
        | HookEventType::Stop => reconcile_native_mode(event, variables),
        _ => ObserverResult::Unchanged,
    }
}

/// `reconcile_native_mode` (:148-184). It reads nothing outside the event. Python leaves a web
/// chat at the mode its turn began with; a native chat names its mode with every tool event,
/// because it can change inside a turn.
fn reconcile_native_mode(event: &HookEvent, variables: &Map<String, Value>) -> ObserverResult {
    let metadata = &event.metadata;
    let data = &event.data;
    if metadata.get("session_type").and_then(Value::as_str) == Some("web_chat") {
        let Some(mode) = normalize_mode(metadata.get("chat_mode")) else {
            return ObserverResult::Unchanged;
        };
        let mut scratch = Scratch::new(variables);
        apply_resolved_mode(&mut scratch, mode, false);
        return scratch.finish();
    }
    if event.source == SessionSource::Codex
        || normalize_mode(metadata.get("chat_mode")).is_some()
        || normalize_mode(data.get("chat_mode")).is_some()
    {
        return ObserverResult::Unchanged;
    }
    let Some(mode) = provider_native_mode(data) else {
        return ObserverResult::Unchanged;
    };
    let mut scratch = Scratch::new(variables);
    apply_resolved_mode(&mut scratch, mode, false);
    scratch.finish()
}

/// `resolve_plan_mode` (:64-145). The session is always loaded first (:71); a failed or absent
/// row is `None`, as `_load_session` swallows non-timeout errors (:187-198).
async fn resolve_plan_mode(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    let session = match reads.session(session_id).await {
        ObserverRead::Available(session) => Some(session),
        ObserverRead::Missing | ObserverRead::Unavailable => None,
        ObserverRead::Deadline => return ObserverResult::Deadline,
    };
    let metadata = &event.metadata;
    let data = &event.data;
    let mut scratch = Scratch::new(variables);

    // `metadata.get("session_type") or getattr(session, "session_type", None)` (:74).
    let web_chat = match metadata.get("session_type") {
        Some(value) if crate::normalize::segments::truthy(value) => {
            value.as_str() == Some("web_chat")
        }
        _ => session
            .as_ref()
            .is_some_and(|session| session.session_type == "web_chat"),
    };
    if web_chat {
        let mode = normalize_mode(metadata.get("chat_mode")).or_else(|| {
            let stored = session.as_ref()?.chat_mode.clone()?;
            normalize_mode(Some(&Value::String(stored)))
        });
        if let Some(mode) = mode {
            apply_resolved_mode(&mut scratch, mode, true);
        }
        return scratch.finish();
    }

    let structured =
        normalize_mode(metadata.get("chat_mode")).or_else(|| normalize_mode(data.get("chat_mode")));
    if let Some(mode) = structured {
        apply_resolved_mode(&mut scratch, mode, false);
        return scratch.finish();
    }

    if event.source == SessionSource::Codex {
        match latest_codex_collaboration_mode(reads, session_id, session.as_ref()).await {
            Ok(Some(mode)) => {
                apply_resolved_mode(&mut scratch, mode, false);
                return scratch.finish();
            }
            Ok(None) => {}
            Err(ReadDeadline) => return ObserverResult::Deadline,
        }
    }

    if let Some(mode) = provider_native_mode(data) {
        apply_resolved_mode(&mut scratch, mode, false);
        return scratch.finish();
    }

    // Workflow variables (:129-139) apply and fall through to the prompt markers.
    let workflow = normalize_mode(scratch.get("chat_mode")).or_else(|| {
        (py_eq_int(scratch.get("mode_level"), 0) || scratch.truthy("plan_mode"))
            .then_some(Mode::Plan)
    });
    if let Some(mode) = workflow {
        apply_resolved_mode(&mut scratch, mode, true);
    }
    detect_plan_mode_from_context(data.get("prompt").and_then(Value::as_str), &mut scratch);
    scratch.finish()
}

/// `_latest_codex_collaboration_mode` (:276-297): the newest `turn_context` record whose
/// `payload.collaboration_mode.mode` normalizes wins. The transcript is read only for a
/// non-empty stored path (:277), whole and as stored. A missing or unreadable file is no mode.
async fn latest_codex_collaboration_mode(
    reads: &dyn ObserverReads,
    session_id: Uuid,
    session: Option<&SessionRow>,
) -> Result<Option<Mode>, ReadDeadline> {
    let Some(path) = session
        .and_then(|row| row.transcript_path.as_deref())
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    let text = match reads.transcript(session_id, path, None).await {
        ObserverRead::Available(text) => text,
        ObserverRead::Missing | ObserverRead::Unavailable => return Ok(None),
        ObserverRead::Deadline => return Err(ReadDeadline),
    };
    // `_reverse_jsonl_lines` (:300-317): `\n`-separated, newest first, blank lines skipped.
    Ok(text
        .split('\n')
        .rev()
        .filter(|line| {
            !line
                .trim_matches(|ch: char| ch.is_ascii_whitespace() || ch == '\x0b')
                .is_empty()
        })
        .filter_map(json_object)
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("turn_context"))
        .find_map(|record| {
            let mode = record
                .get("payload")?
                .as_object()?
                .get("collaboration_mode")?
                .as_object()?
                .get("mode");
            normalize_mode(mode)
        }))
}
