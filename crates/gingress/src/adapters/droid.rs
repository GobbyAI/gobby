//! Droid hook adapter (Python `adapters/droid.py`).

use std::io::{self, Read, Seek};

use gobby_core::casefold::casefold;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::normalize_tool_outcome;
use gobby_sessions::transcripts::droid::{
    droid_transcript_confirms_turn_cancellation, droid_transcript_has_tool_id,
};
use gobby_workflows::event::{
    ContextPart, HookEvent, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitKind,
    correlate_hook_lifecycle,
};
use gobby_workflows::normalize::normalize_tool_fields;
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};
use time::{OffsetDateTime, UtcOffset};

use super::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use super::degradation::{
    AdapterDegradation, ContextEffect, ContextError, ContextPiece, page_context,
};
use super::help_routing::{HelpRouting, SkillExpansion};
use super::{ToolNormalizationError, copy_platform_session_metadata, hook_event_timestamp};
use crate::envelope::{AdapterDelivery, python_strip, truthy};

mod contract;

const FIELD_ALIASES: &[(&str, &str)] = &[
    ("transcriptPath", "transcript_path"),
    ("notificationType", "notification_type"),
    ("turnId", "turn_id"),
    ("promptId", "prompt_id"),
    ("toolCallId", "tool_call_id"),
];

/// Droid hook translation for an admitted delivery origin.
pub struct DroidAdapter<'a> {
    origin: EpochScope,
    help: &'a dyn HelpRouting,
    recorder: Option<&'a dyn Fn(AdapterDegradation<'_>)>,
}

impl<'a> DroidAdapter<'a> {
    /// HOOK-3 supplies `origin` from admission and `help` from installed configuration;
    /// delivery JSON sets neither.
    pub fn new(origin: EpochScope, help: &'a dyn HelpRouting) -> Self {
        Self {
            origin,
            help,
            recorder: None,
        }
    }

    /// Attach the caller-owned diagnostic sink without taking a logging dependency.
    pub fn with_degradation_recorder(
        mut self,
        recorder: &'a dyn Fn(AdapterDegradation<'_>),
    ) -> Self {
        self.recorder = Some(recorder);
        self
    }

    fn record(&self, degradation: AdapterDegradation<'_>) {
        if let Some(recorder) = self.recorder {
            recorder(degradation);
        }
    }

    /// `DroidAdapter.translate_to_hook_event`. `transcript` is a reader the caller opened
    /// on the session's admitted transcript; the adapter opens nothing itself and never
    /// derives a path from the delivery. It is read only for a local origin, and only to
    /// confirm a Notification wait or a cancellation; a node origin reads nothing and takes
    /// the no-file outcome, as does a missing reader.
    pub fn translate_event<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        delivery: &AdapterDelivery<'_>,
        checkout: &mut CheckoutReads<'_, B>,
        transcript: Option<&mut R>,
    ) -> io::Result<Option<HookEvent>> {
        if checkout.node_origin() != matches!(self.origin, EpochScope::Remote(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkout origin does not match admitted delivery",
            ));
        }
        let mut transcript = transcript.filter(|_| self.origin == EpochScope::Local);
        let input = delivery.input_data.as_object().cloned().unwrap_or_default();
        let hook_type = if delivery.hook_type.is_empty() {
            input
                .get("hook_event_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
        } else {
            delivery.hook_type
        };
        let event_type = contract::hook(hook_type)
            .and_then(|hook| HookEventType::from_wire(hook.event_type))
            .unwrap_or(HookEventType::Notification);
        let mut data = normalize_event_data(&input, checkout)?;
        match event_type {
            HookEventType::BeforeAgent => {
                if let Some(Value::String(prompt)) = data.get_mut("prompt")
                    && let Some(replacement) = rewrite_skill_expansion(self.help, prompt)
                {
                    *prompt = replacement;
                }
            }
            // Droid emits PreCompact only for /compress, a manual compaction into a new
            // session; its native trigger reads "auto" whenever no instructions were given.
            HookEventType::PreCompact => {
                data.insert("trigger".into(), Value::from("manual"));
            }
            _ => {}
        }
        let mut session_id = session_external_id(&input).unwrap_or_default();
        match data
            .get("session_id")
            .and_then(Value::as_str)
            .map(python_strip)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        {
            Some(id) => {
                data.insert("session_id".into(), Value::from(id.clone()));
                session_id = id;
            }
            None if !session_id.is_empty() => {
                data.insert("session_id".into(), Value::from(session_id.clone()));
            }
            None => {}
        }

        let mut metadata = Map::new();
        metadata.insert("_native_hook_type".into(), Value::from(hook_type));
        let is_error = data.get("is_error");
        let failure = match hook_type {
            "PostToolUse" => Some(is_error.and_then(Value::as_bool).unwrap_or(false)),
            "PostToolUseFailure" => Some(true),
            _ => (is_error == Some(&Value::Bool(true))).then_some(true),
        };
        if let Some(failure) = failure {
            metadata.insert("is_failure".into(), Value::Bool(failure));
            normalize_tool_outcome(
                &data,
                Some(!failure),
                Some(&format!("droid.hook:{hook_type}")),
            )
            .writes
            .apply(&mut data);
        }
        let native = serde_json::json!({
            "_platform_session_id": delivery.platform_session_id,
            "_enqueued_at": delivery.enqueued_at,
        });
        copy_platform_session_metadata(&native, &mut metadata);

        let mut event = HookEvent {
            event_type,
            session_id,
            source: SessionSource::Droid,
            timestamp: event_timestamp(&native)?,
            machine_id: text_field(&input, &["machine_id", "machineId"]),
            cwd: text_field(&input, &["cwd"]),
            data,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata,
            lifecycle: Default::default(),
        };
        correlate_hook_lifecycle(&mut event);
        if hook_type == "Stop" {
            event.lifecycle.turn_disposition = TurnDisposition::Completed;
        } else if hook_type == "Notification" {
            let kind = notification_kind(&event.data);
            match event
                .lifecycle
                .wait_token
                .as_deref()
                .filter(|t| !t.is_empty())
            {
                Some(token) => {
                    let wait = kind.and_then(|kind| match casefold(kind).as_str() {
                        "ask_user_question" | "elicitation" | "question" => Some(WaitKind::Input),
                        "permission_prompt" | "permission_request" | "approval" => {
                            Some(WaitKind::Approval)
                        }
                        _ => None,
                    });
                    if let Some(wait) = wait
                        && transcript.as_mut().is_some_and(|reader| {
                            droid_transcript_has_tool_id(&mut **reader, token)
                        })
                    {
                        event.lifecycle.wait_kind = Some(wait);
                    }
                }
                None => {
                    let data = &event.data;
                    let reason = data.get("reason").and_then(Value::as_str).map(casefold);
                    let stopped_by_user = data
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|message| casefold(message).contains("stopped by user"));
                    let message_id = data.get("message_id").and_then(Value::as_str);
                    if kind == Some("idle_prompt")
                        && (matches!(
                            reason.as_deref(),
                            Some("cancelled" | "canceled" | "user_interrupt")
                        ) || stopped_by_user)
                        && transcript.as_mut().is_some_and(|reader| {
                            droid_transcript_confirms_turn_cancellation(
                                &mut **reader,
                                event.lifecycle.provider_turn_key.as_deref(),
                                message_id,
                            )
                        })
                    {
                        event.event_type = HookEventType::Interrupt;
                        event.lifecycle.turn_disposition = TurnDisposition::UserInterrupted;
                    }
                }
            }
        }
        Ok(Some(event))
    }

    /// The channel whose carried context queue [`Self::render_with_context`] pages for
    /// `hook_type`, if any: `additionalContext`, or `permissionDecisionReason` for a
    /// PreToolUse denial that carries context.
    pub fn context_channel(hook_type: &str) -> Option<&'static str> {
        contract::context_channel(hook_type)
    }

    /// The response for callers holding the session's carried queue for
    /// [`Self::context_channel`]. `pending` is that queue, absent when it cannot be read;
    /// `effect` reports paging and stages the remainder. A failure means no context can
    /// ship without losing some.
    pub fn render_with_context(
        &self,
        hook_type: &str,
        response: &HookResponse,
        pending: Option<Vec<ContextPiece>>,
        limit: usize,
        mut effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, ContextError> {
        let mut pending = Some(pending);
        contract::render(
            hook_type,
            response,
            &mut |parts: &[ContextPart]| {
                page_context(parts, pending.take().flatten(), limit, &mut effect)
            },
            &|degradation| self.record(degradation),
        )
    }

    /// The response without a carried context queue. Context that does not fit whole is
    /// never shortened: the typed error is returned and nothing renders, so the caller
    /// keeps the decision. HOOK-3 binds [`Self::render_with_context`] instead.
    pub fn translate_response(
        &self,
        hook_type: &str,
        response: HookResponse,
    ) -> Result<Map<String, Value>, ContextError> {
        contract::render(
            hook_type,
            &response,
            &mut |parts: &[ContextPart]| {
                page_context(parts, None, ADDITIONAL_CONTEXT_LIMIT, |_| Ok(()))
            },
            &|degradation| self.record(degradation),
        )
    }
}

/// `_normalize_event_data`.
fn normalize_event_data<B: NodeCheckoutBackend>(
    input: &Map<String, Value>,
    checkout: &mut CheckoutReads<'_, B>,
) -> io::Result<Map<String, Value>> {
    let explicit_is_error = input.get("is_error").is_some_and(Value::is_boolean);
    let mut data = input.clone();
    for (native, canonical) in FIELD_ALIASES {
        if !data.contains_key(*canonical)
            && let Some(value) = data.get(*native).cloned()
        {
            data.insert((*canonical).into(), value);
        }
    }
    if data.get("tool_name").and_then(Value::as_str) == Some("Execute") {
        data.insert("tool_name".into(), Value::from("Bash"));
    }
    normalize_tool_fields(checkout, &mut data, false)
        .map_err(|error| ToolNormalizationError {
            provider: "Droid",
            error,
        })
        .map_err(io::Error::other)?;
    if !explicit_is_error {
        data.remove("is_error");
    }
    if !data.get("prompt").is_some_and(truthy)
        && let Some(prompt) = data
            .get("user_prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !prompt.is_empty())
            .map(str::to_owned)
    {
        data.insert("prompt".into(), Value::from(prompt));
    }
    Ok(data)
}

/// The CLI session id a Droid delivery's event carries: the first stripped nonempty
/// `session_id` or `sessionId` of its input.
pub fn session_external_id(input: &Map<String, Value>) -> Option<String> {
    text_field(input, &["session_id", "sessionId"])
}

/// `_resolve_text_field` over the delivery's input: the first stripped nonempty string.
fn text_field(input: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| input.get(*key)?.as_str())
        .map(python_strip)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `notification_type`, else `type`, else `kind`, as Python's nested `dict.get` defaults:
/// a present key wins even when its value is not a string.
fn notification_kind(data: &Map<String, Value>) -> Option<&str> {
    ["notification_type", "type", "kind"]
        .iter()
        .find_map(|key| data.get(*key))?
        .as_str()
}

fn event_timestamp(native: &Value) -> io::Result<OffsetDateTime> {
    let now = OffsetDateTime::now_utc();
    let chrono_now = chrono::DateTime::from_timestamp(now.unix_timestamp(), now.nanosecond())
        .expect("current timestamp is representable")
        .fixed_offset();
    let timestamp = hook_event_timestamp(native, chrono_now);
    let nanos = i128::from(timestamp.timestamp()) * 1_000_000_000
        + i128::from(timestamp.timestamp_subsec_nanos());
    let offset = UtcOffset::from_whole_seconds(timestamp.offset().local_minus_utc())
        .map_err(io::Error::other)?;
    Ok(OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .map_err(io::Error::other)?
        .to_offset(offset))
}

/// Parse Droid's native skill expansion envelope and ask `help` for a replacement:
/// `<system-notification>`, an optional preamble line, `<skill filePath="…">`, `<name>`,
/// `<description>`, the body up to `</skill>` and `</system-notification>`, then trailing
/// text. It names no skill; anything else keeps the prompt.
fn rewrite_skill_expansion(help: &dyn HelpRouting, prompt: &str) -> Option<String> {
    const END: &str = "\n</skill>\n</system-notification>";
    const SKILL: &str = "<skill filePath=\"";
    let rest = prompt.strip_prefix("<system-notification>\n")?;
    let rest = match rest.strip_prefix(SKILL) {
        Some(rest) => rest,
        None => {
            let (preamble, rest) = rest.split_once('\n')?;
            if preamble.starts_with('<') {
                return None;
            }
            rest.strip_prefix(SKILL)?
        }
    };
    let (file_path, rest) = rest.split_once("\">\n")?;
    let (name, rest) = rest.strip_prefix("<name>")?.split_once("</name>\n")?;
    let (description, rest) = rest
        .strip_prefix("<description>")?
        .split_once("</description>")?;
    if file_path.is_empty()
        || file_path.contains(['"', '\n'])
        || name.is_empty()
        || name.contains('\n')
        || description.contains('\n')
        || !rest.starts_with('\n')
    {
        return None;
    }
    let end = rest.find(END)?;
    let body = rest[..end].strip_prefix('\n').unwrap_or_default();
    help.rewrite_skill_expansion(&SkillExpansion {
        file_path,
        name,
        description,
        body,
        trailing: &rest[end + END.len()..],
    })
}
