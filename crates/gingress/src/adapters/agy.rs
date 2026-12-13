//! AGY hook adapter (Python `adapters/agy.py` over the ACP base).

use std::fmt;
use std::io::{self, Read, Seek};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::normalize_tool_outcome;
use gobby_sessions::transcripts::agy::read_current_user_prompt;
use gobby_workflows::event::{
    ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
    TurnDisposition, WaitKind, correlate_hook_lifecycle,
};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::acp::{self, AcpProvider};
use super::capabilities::provider_capabilities;
use super::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use super::degradation::{ContextEffect, ContextError, ContextPiece, page_context};
use super::help_routing::HelpRouting;
use super::system_message_has_session_banner;
use crate::envelope::{AdapterDelivery, truthy};

mod contract;

/// Startup claim admitted by the caller's preflight.
#[derive(Clone, Eq, PartialEq)]
pub struct AgyStartupClaim {
    pub session_id: Uuid,
    pub generation: i64,
    pub owner_token: String,
}

/// Trusted admission facts supplied by the caller, independently of the native body.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct AgyAdmission {
    pub startup_claim: Option<AgyStartupClaim>,
    pub hint_rejected: bool,
}

pub struct AgyDispatch {
    pub response: HookResponse,
    pub platform_session_id: Option<String>,
}

pub trait AgyStartEffects {
    fn stage_clear_help_deferred_activation(&mut self, platform_session_id: &str);
}

#[derive(Debug)]
pub enum AgyError {
    Io(io::Error),
    /// The response could not render without losing context. `response` is the complete
    /// response that failed to render, exactly as the success path would have rendered it:
    /// for a first PreInvocation, the merged start and original response with the
    /// original's decision. Effects already staged stay with the caller.
    Context {
        response: Box<HookResponse>,
        cause: ContextError,
    },
    Dispatch(String),
}

impl fmt::Display for AgyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Context { cause, .. } => write!(formatter, "{cause}"),
            Self::Dispatch(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AgyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Context { cause, .. } => Some(cause),
            Self::Dispatch(_) => None,
        }
    }
}

impl From<io::Error> for AgyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Render with no carried queue: context that does not fit whole fails with the typed error.
fn render_unqueued(
    hook_type: &str,
    response: &HookResponse,
) -> Result<Map<String, Value>, ContextError> {
    contract::render(
        hook_type,
        response,
        &mut |parts: &[ContextPart]| {
            page_context(parts, None, ADDITIONAL_CONTEXT_LIMIT, |_| Ok(()))
        },
        &|_| {},
    )
}

fn agy() -> AcpProvider {
    AcpProvider {
        source: SessionSource::Agy,
        capabilities: provider_capabilities(contract::PROVIDER)
            .expect("AGY capabilities are static"),
        tool_names: contract::TOOL_NAMES,
    }
}

/// The delivery's hook name, else the payload's `hook_event_name` or `hookEventName`.
fn native_hook_type<'d>(delivery: &'d AdapterDelivery<'_>) -> &'d str {
    if !delivery.hook_type.is_empty() {
        return delivery.hook_type;
    }
    delivery
        .input_data
        .as_object()
        .and_then(|input| {
            ["hook_event_name", "hookEventName"]
                .iter()
                .filter_map(|key| input.get(*key)?.as_str())
                .find(|name| !name.is_empty())
        })
        .unwrap_or_default()
}

/// Python's `invocation_num in (0, "0", None)`, with an absent field read as 0.
fn first_invocation(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::String(text)) => text == "0",
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        Some(_) => false,
    }
}

/// `_join_response_text`.
fn join_response_text(parts: [Option<String>; 2]) -> Option<String> {
    let values: Vec<_> = parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    (!values.is_empty()).then(|| values.join("\n\n"))
}

/// AGY hook translation for an admitted delivery origin. AGY starts a session from
/// SessionStart, or from a start synthesized ahead of the first PreInvocation.
pub struct AgyAdapter<'a> {
    origin: EpochScope,
    admission: AgyAdmission,
    help: &'a dyn HelpRouting,
}

impl<'a> AgyAdapter<'a> {
    /// HOOK-3 supplies `origin` and `admission` from its preflight and `help` from
    /// installed configuration; delivery JSON sets none of them.
    pub fn new(origin: EpochScope, admission: AgyAdmission, help: &'a dyn HelpRouting) -> Self {
        Self {
            origin,
            admission,
            help,
        }
    }

    /// `AgyAdapter.translate_to_hook_event`. `transcript` is a reader the caller opened on
    /// the session's admitted transcript; the adapter opens nothing itself and never derives
    /// a path from the delivery. It is read only for a local origin, and only to backfill a
    /// first invocation's missing prompt; a node origin reads nothing and keeps no prompt,
    /// as does a missing reader.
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
        let hook_type = native_hook_type(delivery);
        let provider = agy();
        let input = delivery.input_data.as_object();
        let (aliased, shares_args) =
            contract::apply_payload_aliases(input.cloned().unwrap_or_default());
        let aliased = AdapterDelivery {
            source: delivery.source,
            hook_type: delivery.hook_type,
            key: delivery.key.clone(),
            platform_session_id: delivery.platform_session_id.clone(),
            enqueued_at: delivery.enqueued_at.clone(),
            input_data: Value::Object(aliased),
        };
        // Python's acp_hook_adapter.py:201 classifies by the exact native spelling, so an
        // alias classifies as a Notification here.
        let mut event = acp::translate_event(&provider, hook_type, &aliased, checkout, |_| {})
            .map_err(|error| {
                io::Error::other(format!("AGY tool normalization failed: {error:?}"))
            })?;
        event
            .metadata
            .insert("_native_hook_type".into(), Value::from(hook_type));
        if let Some(name) = input
            .and_then(|input| input.get("toolCall")?.get("name"))
            .filter(|name| name.is_string())
        {
            event
                .metadata
                .insert("original_tool_name".into(), name.clone());
        }
        // Python's tool_input is the toolCall's own args dict, so normalization writes
        // show in both places.
        if shares_args
            && let Some(normalized @ Value::Object(_)) = event.data.get("tool_input").cloned()
            && let Some(Value::Object(call)) = event.data.get_mut("toolCall")
        {
            call.insert("args".into(), normalized);
        }
        if event.event_type == HookEventType::BeforeAgent
            && !first_invocation(event.data.get("invocation_num"))
        {
            event.event_type = HookEventType::BeforeModel;
        }
        if event.event_type == HookEventType::BeforeAgent
            && !event.data.get("prompt").is_some_and(truthy)
            && let Some(reader) = transcript.filter(|_| self.origin == EpochScope::Local)
            && let Some(prompt) = read_current_user_prompt(reader)
        {
            event.data.insert("prompt".into(), Value::String(prompt));
        }
        if event.event_type == HookEventType::AfterTool {
            event.data.remove("is_error");
            normalize_tool_outcome(&event.data, Some(true), Some("agy.hook:PostToolUse"))
                .writes
                .apply(&mut event.data);
            event
                .data
                .insert("_tool_outcome_locked".into(), Value::Bool(true));
        }
        correlate_hook_lifecycle(&mut event);
        match event.event_type {
            HookEventType::Stop => {
                let reason = event.data.get("termination_reason").and_then(Value::as_str);
                event.lifecycle.turn_disposition =
                    if matches!(reason, Some("error" | "failure" | "cancelled")) {
                        TurnDisposition::EndedNonUser
                    } else {
                        TurnDisposition::Completed
                    };
            }
            HookEventType::BeforeTool
                if event
                    .lifecycle
                    .wait_token
                    .as_deref()
                    .is_some_and(|token| !token.is_empty())
                    && event.data.get("tool_name").and_then(Value::as_str)
                        == Some("ask_question") =>
            {
                event.lifecycle.wait_kind = Some(WaitKind::Input);
            }
            _ => {}
        }
        Ok(Some(event))
    }

    /// The response without a carried context queue. Context that does not fit whole is
    /// never shortened: the typed error is returned and nothing renders, so the caller
    /// keeps the decision. HOOK-3 binds [`Self::render_with_context`] instead.
    pub fn translate_response(
        &self,
        hook_type: &str,
        response: HookResponse,
    ) -> Result<Map<String, Value>, ContextError> {
        render_unqueued(hook_type, &response)
    }

    /// The response for callers holding the session's carried context queue. `pending` is
    /// that queue, absent when it cannot be read; `effect` reports paging and stages the
    /// remainder. A failure means no context can ship without losing some.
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
            &|_| {},
        )
    }

    /// `AgyAdapter.handle_native`. SessionStart starts the session unless the prompt is a
    /// help route or admission rejected the session hint. A first PreInvocation dispatches
    /// a synthesized start, then the original, and merges both responses; a help route
    /// dispatches only the original. Every other hook dispatches its event once.
    /// `effects` stages the start's cleared deferred help activation.
    pub fn handle_invocation<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        delivery: &AdapterDelivery<'_>,
        checkout: &mut CheckoutReads<'_, B>,
        transcript: Option<&mut R>,
        mut dispatch: impl FnMut(HookEvent) -> Result<AgyDispatch, AgyError>,
        effects: Option<&mut dyn AgyStartEffects>,
    ) -> Result<Value, AgyError> {
        let hook_type = native_hook_type(delivery);
        let Some(mut original) = self.translate_event(delivery, checkout, transcript)? else {
            return Ok(Value::Object(Map::new()));
        };
        let render = |hook: &str, response: HookResponse| -> Result<Value, AgyError> {
            match render_unqueued(hook, &response) {
                Ok(rendered) => Ok(Value::Object(rendered)),
                Err(cause) => Err(AgyError::Context {
                    response: Box::new(response),
                    cause,
                }),
            }
        };
        let name = contract::hook(hook_type).map(|hook| hook.hook_name);
        if !matches!(name, Some("SessionStart" | "PreInvocation")) {
            return render(hook_type, dispatch(original)?.response);
        }
        if let Some(claim) = &self.admission.startup_claim {
            original.metadata.insert(
                "_gobby_startup_claim".into(),
                json!({
                    "session_id": claim.session_id.to_string(),
                    "generation": claim.generation,
                    "owner_token": claim.owner_token,
                }),
            );
        }
        let help = original
            .data
            .get("prompt")
            .and_then(Value::as_str)
            .and_then(|prompt| self.help.help_prefix(prompt))
            .is_some_and(|prefix| !prefix.is_empty());
        if name == Some("SessionStart") {
            // A help first prompt starts nothing here; its PreInvocation answers the help.
            // A rejected hint starts nothing either: PreInvocation registers the
            // conversation's own row instead.
            if self.admission.hint_rejected || help {
                return Ok(Value::Object(Map::new()));
            }
            return render("SessionStart", dispatch(original)?.response);
        }
        if original.event_type == HookEventType::BeforeAgent && help {
            return render("PreInvocation", dispatch(original)?.response);
        }
        let mut start = original.clone();
        start.event_type = HookEventType::SessionStart;
        start
            .metadata
            .insert("_synthetic_session_start".into(), Value::Bool(true));
        let started = dispatch(start)?;
        if let Some(session_id) = started
            .platform_session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            && started
                .response
                .context
                .as_deref()
                .is_some_and(|context| !context.is_empty())
            && started.response.decision == HookDecision::Allow
            && let Some(effects) = effects
        {
            effects.stage_clear_help_deferred_activation(session_id);
        }
        let original_response = dispatch(original)?.response;
        let start_response = started.response;
        let mut start_message = start_response.system_message.clone();
        if start_response.metadata.get("_first_hook_for_session") == Some(&Value::Bool(false))
            && system_message_has_session_banner(start_message.as_deref())
        {
            start_message = None;
        }
        let parts: Vec<ContextPart> = start_response
            .context_contributors()
            .into_iter()
            .chain(original_response.context_contributors())
            .collect();
        let system_message =
            join_response_text([start_message, original_response.system_message.clone()]);
        let mut merged = HookResponse {
            context: None,
            context_parts: Vec::new(),
            system_message,
            ..original_response
        };
        merged.add_context(parts, false);
        render("PreInvocation", merged)
    }
}

/// Continuation markers one AGY execution may emit (Python `AGY_FORCE_CONTINUE_LIMIT`).
pub const FORCE_CONTINUE_LIMIT: u32 = 10;

/// Remove a force-continue marker unless the caller confirms a durable budget slot.
pub fn strip_unbudgeted_force_continue(
    mut response: Map<String, Value>,
    confirmed_count: Option<u32>,
) -> Map<String, Value> {
    if confirmed_count.is_some_and(|count| (1..=FORCE_CONTINUE_LIMIT).contains(&count)) {
        return response;
    }
    if response.get("terminationBehavior").and_then(Value::as_str) == Some("force_continue") {
        response.remove("terminationBehavior");
    }
    response
}

#[cfg(test)]
mod force_continue_tests {
    use super::strip_unbudgeted_force_continue;
    use serde_json::{Map, Value, json};

    fn response() -> Map<String, Value> {
        Map::from_iter([
            ("terminationBehavior".into(), json!("force_continue")),
            (
                "injectSteps".into(),
                json!([{"ephemeralMessage":"Review incomplete."}]),
            ),
        ])
    }

    #[test]
    fn confirmed_budget_preserves_complete_response() {
        for count in [1, 10] {
            let original = response();
            assert_eq!(
                strip_unbudgeted_force_continue(original.clone(), Some(count)),
                original
            );
        }
    }

    #[test]
    fn absent_or_exhausted_budget_preserves_context() {
        let mut expected = response();
        expected.remove("terminationBehavior");
        for count in [None, Some(0), Some(11)] {
            assert_eq!(strip_unbudgeted_force_continue(response(), count), expected);
        }
    }

    #[test]
    fn unrelated_response_is_unchanged() {
        let original = Map::from_iter([(
            "injectSteps".into(),
            json!([{"userMessage":"Review complete."}]),
        )]);
        assert_eq!(
            strip_unbudgeted_force_continue(original.clone(), None),
            original
        );
    }
}
