//! AGY hook adapter (Python `adapters/agy.py` over the ACP base).

use std::fmt;
use std::io::{self, Read, Seek};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::redaction::redact_and_bound;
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
use super::degradation::{
    AdapterDegradation, ContextEffect, ContextError, ContextPiece, page_context,
};
use super::help_routing::HelpRouting;
use super::{ToolNormalizationError, system_message_has_session_banner};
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
    /// for a PreInvocation, the merged start and original response with the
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
    record: &dyn Fn(AdapterDegradation<'_>),
) -> Result<Map<String, Value>, ContextError> {
    contract::render(
        hook_type,
        response,
        &mut |parts: &[ContextPart]| {
            page_context(parts, None, ADDITIONAL_CONTEXT_LIMIT, |_| Ok(()))
        },
        record,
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

/// The CLI session id an AGY delivery's event carries, read after its payload aliases
/// (`conversationId` is AGY's session id).
pub fn session_external_id(input: &Value) -> Option<String> {
    let (aliased, _) = contract::apply_payload_aliases(input.as_object().cloned()?);
    acp::session_external_id(&aliased)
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
    recorder: Option<&'a dyn Fn(AdapterDegradation<'_>)>,
}

impl<'a> AgyAdapter<'a> {
    /// HOOK-3 supplies `origin` and `admission` from its preflight and `help` from
    /// installed configuration; delivery JSON sets none of them.
    pub fn new(origin: EpochScope, admission: AgyAdmission, help: &'a dyn HelpRouting) -> Self {
        Self {
            origin,
            admission,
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
            .map_err(|error| ToolNormalizationError {
                provider: "AGY",
                error,
            })
            .map_err(io::Error::other)?;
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
            // Path readers that use file_paths directly need the same complete target set.
            if name
                .as_str()
                .is_some_and(|name| contract::NATIVE_PATH_TOOLS.contains(&name))
                && let Some(paths) = event
                    .data
                    .get("canonical_file_paths")
                    .filter(|paths| paths.as_array().is_some_and(|paths| paths.len() > 1))
                    .cloned()
                && let Some(Value::Object(args)) = event.data.get_mut("tool_input")
                && args.get("Path").is_some_and(Value::is_string)
            {
                args.insert("file_paths".into(), paths);
            }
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
        render_unqueued(hook_type, &response, &|degradation| {
            self.record(degradation)
        })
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
            &|degradation| self.record(degradation),
        )
    }

    /// `AgyAdapter.handle_native`. SessionStart starts the session unless the prompt is a
    /// help route or admission rejected the session hint. A PreInvocation dispatches a
    /// synthesized start, then the original, and merges both responses; a first prompt that
    /// is a help route dispatches only the original. Every other hook dispatches its event once.
    /// `effects` stages the start's cleared deferred help activation.
    pub fn handle_invocation<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        delivery: &AdapterDelivery<'_>,
        checkout: &mut CheckoutReads<'_, B>,
        transcript: Option<&mut R>,
        mut dispatch: impl FnMut(HookEvent) -> Result<AgyDispatch, AgyError>,
        effects: Option<&mut dyn AgyStartEffects>,
    ) -> Result<Value, AgyError> {
        let Some(original) = self.translate_event(delivery, checkout, transcript)? else {
            return Ok(Value::Object(Map::new()));
        };
        let hook = render_hook(delivery);
        let render = |response: HookResponse| -> Result<Value, AgyError> {
            match render_unqueued(hook, &response, &|degradation| self.record(degradation)) {
                Ok(rendered) => Ok(Value::Object(rendered)),
                Err(cause) => Err(AgyError::Context {
                    response: Box::new(response),
                    cause,
                }),
            }
        };
        let (start, original) = match self.dispatches(delivery, original) {
            AgyDispatches::None => return Ok(Value::Object(Map::new())),
            AgyDispatches::One(event) => return render(dispatch(event)?.response),
            AgyDispatches::Pair { start, original } => (start, original),
        };
        let started = dispatch(*start)?;
        if let Some(session_id) = started
            .platform_session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            && start_clears_help_deferral(&started.response)
            && let Some(effects) = effects
        {
            effects.stage_clear_help_deferred_activation(session_id);
        }
        let original_response = dispatch(original)?.response;
        render(merge_start(started.response, original_response))
    }

    /// The passes `original` dispatches (`AgyAdapter.handle_native`). SessionStart starts the
    /// session unless the prompt is a help route or admission rejected the session hint. A
    /// PreInvocation dispatches a synthesized start and then itself, except a first one that
    /// is a help route. Every other hook dispatches itself once.
    pub fn dispatches(
        &self,
        delivery: &AdapterDelivery<'_>,
        mut original: HookEvent,
    ) -> AgyDispatches {
        let name = contract::hook(native_hook_type(delivery)).map(|hook| hook.hook_name);
        if !matches!(name, Some("SessionStart" | "PreInvocation")) {
            return AgyDispatches::One(original);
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
                return AgyDispatches::None;
            }
            return AgyDispatches::One(original);
        }
        if original.event_type == HookEventType::BeforeAgent && help {
            return AgyDispatches::One(original);
        }
        let mut start = original.clone();
        start.event_type = HookEventType::SessionStart;
        start
            .metadata
            .insert("_synthetic_session_start".into(), Value::Bool(true));
        AgyDispatches::Pair {
            start: Box::new(start),
            original,
        }
    }
}

/// What one AGY delivery dispatches, in order.
pub enum AgyDispatches {
    /// A SessionStart that starts nothing: a help first prompt or a rejected session hint.
    None,
    One(HookEvent),
    /// A PreInvocation: the synthesized start, then the original.
    Pair {
        start: Box<HookEvent>,
        original: HookEvent,
    },
}

/// The hook a delivery's answer renders as: SessionStart and PreInvocation by their own
/// names, any other hook as delivered.
pub fn render_hook<'d>(delivery: &'d AdapterDelivery<'_>) -> &'d str {
    let hook_type = native_hook_type(delivery);
    match contract::hook(hook_type).map(|hook| hook.hook_name) {
        Some(name @ ("SessionStart" | "PreInvocation")) => name,
        _ => hook_type,
    }
}

/// agy.py:178-182: an allowed start that shows context clears the session's deferred help
/// activation. The caller also needs the start's own session.
pub fn start_clears_help_deferral(start: &HookResponse) -> bool {
    start.decision == HookDecision::Allow
        && start
            .context
            .as_deref()
            .is_some_and(|context| !context.is_empty())
}

/// agy.py:188-204: one answer from both passes, with the original's decision. The start's
/// session banner goes when its session had already seen a hook.
pub fn merge_start(start: HookResponse, original: HookResponse) -> HookResponse {
    let mut start_message = start.system_message.clone();
    if start.metadata.get("_first_hook_for_session") == Some(&Value::Bool(false))
        && system_message_has_session_banner(start_message.as_deref())
    {
        start_message = None;
    }
    let parts: Vec<ContextPart> = start
        .context_contributors()
        .into_iter()
        .chain(original.context_contributors())
        .collect();
    let system_message = join_response_text([start_message, original.system_message.clone()]);
    let mut merged = HookResponse {
        context: None,
        context_parts: Vec::new(),
        system_message,
        ..original
    };
    merged.add_context(parts, false);
    merged
}

/// Only an explicit JSON integer zero marks a new AGY user turn for budgeting.
pub fn explicit_invocation_zero(input: &Map<String, Value>) -> bool {
    input
        .get("invocation_num")
        .or_else(|| input.get("invocationNum"))
        .and_then(Value::as_i64)
        == Some(0)
}

/// AGY's own number of a Stop within its turn, from 0. Only a JSON integer counts.
fn stop_execution_number(input: &Map<String, Value>) -> Option<u64> {
    input
        .get("execution_num")
        .or_else(|| input.get("executionNum"))
        .and_then(Value::as_u64)
}

/// Continuation markers one AGY user turn may emit.
pub const FORCE_CONTINUE_LIMIT: u32 = 10;

/// The longest logged refusal reason, in characters.
const LOGGED_REASON_MAX_CHARS: usize = 512;

/// Internal typed-dispatch metadata. Null means a budget was required but unconfirmed.
pub(crate) const FORCE_CONTINUE_BUDGET: &str = "_gobby_force_continue_budget";

/// Remove a force-continue marker unless the caller confirms a durable budget slot. A fresh
/// answer whose count is unknown (`None`) keeps a refused Stop, as Python does. A replayed
/// answer goes through [`strip_force_continue`] instead.
pub fn strip_unbudgeted_force_continue(
    mut response: Map<String, Value>,
    confirmed_count: Option<u32>,
) -> Map<String, Value> {
    match confirmed_count {
        Some(1..=FORCE_CONTINUE_LIMIT) => response,
        Some(_) => strip_force_continue(response),
        None => {
            strip_marker(&mut response);
            response
        }
    }
}

/// End a refused Stop whose continuation count is unknown once AGY's own number of it reaches
/// [`FORCE_CONTINUE_LIMIT`]. Without a readable number the refusal stands.
pub fn end_uncounted_stop(
    response: Map<String, Value>,
    input: &Map<String, Value>,
    session: Option<&str>,
) -> Map<String, Value> {
    if response.get("decision").and_then(Value::as_str) != Some("continue") {
        return response;
    }
    let reason = logged_reason(&response);
    match stop_execution_number(input) {
        Some(execution_num) if execution_num >= u64::from(FORCE_CONTINUE_LIMIT) => {
            tracing::warn!(
                target: "gobby.hooks",
                session,
                execution_num,
                reason,
                "a refused AGY Stop passed at its execution number"
            );
            strip_force_continue(response)
        }
        Some(_) => response,
        None => {
            tracing::warn!(
                target: "gobby.hooks",
                session,
                reason,
                "a refused AGY Stop has no readable execution number"
            );
            response
        }
    }
}

/// The refusal's reason for one log line. A rule can render it from hook input, so secrets
/// are scrubbed and the text is cut.
fn logged_reason(response: &Map<String, Value>) -> String {
    let reason = response
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    redact_and_bound(reason, LOGGED_REASON_MAX_CHARS)
        .unwrap_or_else(|_| "reason withheld".to_owned())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Remove every continuation: the marker, and a refused Stop's decision and reason.
pub fn strip_force_continue(mut response: Map<String, Value>) -> Map<String, Value> {
    strip_marker(&mut response);
    if response.get("decision").and_then(Value::as_str) == Some("continue") {
        response.remove("decision");
        response.remove("reason");
    }
    response
}

fn strip_marker(response: &mut Map<String, Value>) {
    if response.get("terminationBehavior").and_then(Value::as_str) == Some("force_continue") {
        response.remove("terminationBehavior");
    }
}

#[cfg(test)]
mod force_continue_tests {
    use super::{
        FORCE_CONTINUE_BUDGET, LOGGED_REASON_MAX_CHARS, end_uncounted_stop, logged_reason,
        render_unqueued, strip_unbudgeted_force_continue,
    };
    use gobby_workflows::event::{HookDecision, HookResponse};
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
    fn a_refused_stop_ends_only_at_a_confirmed_limit() {
        let refused = || {
            Map::from_iter([
                ("decision".into(), json!("continue")),
                ("reason".into(), json!("Review incomplete.")),
            ])
        };
        for count in [None, Some(1), Some(10)] {
            assert_eq!(strip_unbudgeted_force_continue(refused(), count), refused());
        }
        for count in [Some(0), Some(11)] {
            assert_eq!(
                strip_unbudgeted_force_continue(refused(), count),
                Map::new()
            );
        }
    }

    #[test]
    fn an_uncounted_stop_ends_at_a_whole_execution_number_of_ten() {
        let refused = Map::from_iter([
            ("decision".into(), json!("continue")),
            ("reason".into(), json!("Review incomplete.")),
        ]);
        let ended = Map::new();
        for (input, want) in [
            (json!({"executionNum": 9}), &refused),
            (json!({"executionNum": 10}), &ended),
            (json!({"execution_num": 10}), &ended),
            (json!({"executionNum": u64::MAX}), &ended),
            (json!({}), &refused),
            (json!({"executionNum": "10"}), &refused),
            (json!({"executionNum": -1}), &refused),
            (json!({"executionNum": 10.0}), &refused),
            (json!({"executionNum": null}), &refused),
        ] {
            let fields = input.as_object().cloned().unwrap_or_default();
            assert_eq!(
                &end_uncounted_stop(refused.clone(), &fields, None),
                want,
                "{input}"
            );
        }
        let unrelated = response();
        let ten = Map::from_iter([("executionNum".into(), json!(10))]);
        assert_eq!(end_uncounted_stop(unrelated.clone(), &ten, None), unrelated);
    }

    #[test]
    fn a_logged_reason_is_one_bounded_line() {
        let reason = |text: String| Map::from_iter([("reason".into(), json!(text))]);
        assert_eq!(
            logged_reason(&reason("Review\nincomplete.\r\n\tRun it.".into())),
            "Review incomplete. Run it."
        );
        let long = logged_reason(&reason("x".repeat(LOGGED_REASON_MAX_CHARS * 2)));
        assert!(long.starts_with('x'), "{long}");
        assert!(long.chars().count() <= LOGGED_REASON_MAX_CHARS, "{long}");
        assert_eq!(logged_reason(&Map::new()), "");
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

    #[test]
    fn typed_dispatch_force_continue_uses_only_a_confirmed_budget() {
        let mut typed_response = HookResponse {
            decision: HookDecision::Block,
            reason: Some("Review incomplete.".into()),
            ..Default::default()
        };
        assert_eq!(
            render_unqueued("PostInvocation", &typed_response, &|_| {}).unwrap(),
            response()
        );

        typed_response
            .metadata
            .insert(FORCE_CONTINUE_BUDGET.into(), Value::Null);
        let mut expected = response();
        expected.remove("terminationBehavior");
        assert_eq!(
            render_unqueued("PostInvocation", &typed_response, &|_| {}).unwrap(),
            expected
        );

        typed_response
            .metadata
            .insert(FORCE_CONTINUE_BUDGET.into(), json!(1));
        assert_eq!(
            render_unqueued("PostInvocation", &typed_response, &|_| {}).unwrap(),
            response()
        );
    }
}
