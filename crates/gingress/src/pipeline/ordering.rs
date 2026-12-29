//! Dormant dispatch boundaries; concrete bindings belong to composition.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::{
        driver::{
            AdmissionRelease, DriverError, DriverInput, PassProject, RuleDriver, SessionBinding,
        },
        receipt_effects::StagedEffects,
        tool_class::ToolClassPolicy,
    },
    event::{
        ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
        correlate_hook_lifecycle,
    },
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    DispatchError,
    compaction::{
        CompactionOwnership, CompactionReader, HookRoute, VerifiedPostCompact, claude_subagent,
    },
    health::{HealthMonitor, ensure_daemon_ready},
    project::{ProjectReads, ProjectResolution, ProjectSource, pin_project, resolve_project},
    receipt::{
        AgyTurnBudget, PreparedReceipt, ReceiptPreparation, ReceiptRequest,
        prepare_delivery_receipt,
    },
    response::complete_response,
    rules::{HookDiscovery, capture_first_turn_discovery, first_turn_listing},
};
use crate::{
    adapters::agy::{FORCE_CONTINUE_BUDGET, explicit_invocation_zero},
    seams::{GrokPendingContext, HandlerError, HookHandlers},
    sessions::{
        activation::{DeferredMaterialization, flush_deferred_session_materialization},
        preparation::CachedProjectSession,
    },
};

/// The later session-binding pair supplies this ordered preparation port.
pub trait SessionPreparation: Send + Sync {
    /// Each admission step sets its own `binding` to the session row it verified, and leaves it
    /// `None` when it binds none.
    fn prepare<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        cached_session: Option<&'a CachedProjectSession>,
        deadline: Instant,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn post_activation<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    /// For a SessionStart, also sets `binding` to the row its handler settled, once verified,
    /// and leaves it `None` when that row does not verify. Other events never set it.
    fn reconcile<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
    fn record_post_compact<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
        _verified: VerifiedPostCompact,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>>;
}

pub trait ResponseObservers: Send + Sync {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>>;
    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
}

pub trait Webhooks: Send + Sync {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>>;
}

pub struct DispatchPorts<'a> {
    pub route: HookRoute,
    pub project_reads: &'a dyn ProjectReads,
    pub hub_machine: &'a str,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub sessions: &'a dyn SessionPreparation,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    pub grok: &'a dyn GrokPendingContext,
    pub rules: &'a dyn RuleDriver,
    pub discovery: Option<&'a dyn HookDiscovery>,
    pub observers: &'a dyn ResponseObservers,
    pub webhooks: &'a dyn Webhooks,
}

/// Caller authority supplied by the admission owner before entering the manager.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookCallerScope {
    Operator,
    Project {
        caller_project: Uuid,
        admitted_project: Option<Uuid>,
    },
}

impl HookCallerScope {
    fn admitted_project(self, event: &HookEvent) -> Result<Option<Uuid>, DispatchError> {
        let Self::Project {
            caller_project,
            admitted_project,
        } = self
        else {
            return Ok(None);
        };
        if admitted_project != Some(caller_project) {
            return Err(DispatchError::CallerScopeRefused);
        }
        let matches_project = |id: &str| Uuid::try_parse(id).is_ok_and(|id| id == caller_project);
        if event
            .project_id
            .as_deref()
            .is_some_and(|id| !matches_project(id))
        {
            return Err(DispatchError::CallerScopeRefused);
        }
        match event.data.get("project_id") {
            None | Some(serde_json::Value::Null) => Ok(admitted_project),
            Some(serde_json::Value::String(id)) if matches_project(id) => Ok(admitted_project),
            Some(_) => Err(DispatchError::CallerScopeRefused),
        }
    }
}

pub struct AdmittedDelivery<'a> {
    pub event: &'a mut HookEvent,
    /// Delivery identity supplied by the admitted ingress owner.
    pub receipt_delivery_id: Option<&'a str>,
    pub scope: EpochScope,
    pub caller: Option<HookCallerScope>,
    pub received_at: OffsetDateTime,
    pub deadline: Instant,
    pub admission: &'a mut dyn AdmissionRelease,
}

#[derive(Default)]
pub struct HookManager {
    compaction: CompactionOwnership,
    receipt_preparation: Option<Arc<dyn ReceiptPreparation>>,
}

impl HookManager {
    /// Bind a receipt preparation owner for admitted deliveries.
    pub fn with_receipt_preparation(mut self, owner: Arc<dyn ReceiptPreparation>) -> Self {
        self.receipt_preparation = Some(owner);
        self
    }

    /// A local session of `project` went on from the conversation `from` to `to` in a compact, so
    /// what is held for the old one now waits under the new one.
    pub fn carry_compaction(&self, from: &str, to: &str, project: Uuid) {
        self.compaction
            .carry(from, to, project, OffsetDateTime::now_utc());
    }

    /// Dispatch for a caller that prepares the delivery's one receipt itself. With no receipt
    /// route, the effects the delivery would have settled under its receipt are handed to
    /// `startup_out` instead of refusing the delivery; a held replay still hands its effects on
    /// to the delivery and never to `startup_out`.
    pub fn dispatch_carrying<'a>(
        &'a self,
        ports: &'a DispatchPorts<'a>,
        delivery: AdmittedDelivery<'a>,
        startup_out: &'a mut StagedEffects,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        self.dispatch_into(ports, delivery, Some(startup_out))
    }

    pub fn dispatch<'a>(
        &'a self,
        ports: &'a DispatchPorts<'a>,
        delivery: AdmittedDelivery<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        self.dispatch_into(ports, delivery, None)
    }

    fn dispatch_into<'a>(
        &'a self,
        ports: &'a DispatchPorts<'a>,
        delivery: AdmittedDelivery<'a>,
        startup_out: Option<&'a mut StagedEffects>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        Box::pin(async move {
            let AdmittedDelivery {
                event,
                receipt_delivery_id,
                scope,
                caller,
                received_at,
                deadline,
                admission,
            } = delivery;
            let project = caller
                .ok_or(DispatchError::CallerScopeRefused)?
                .admitted_project(event)?;
            if let Some(project) = project {
                pin_project(event, project);
            }
            // The shared M7 producer runs at the admitted boundary, before any
            // session preparation or collaborator sees this event.
            correlate_hook_lifecycle(event);
            let (route, verified_post) = match ports.route {
                HookRoute::Chat => Default::default(),
                HookRoute::Terminal => {
                    self.compaction
                        .route_in_project(event, scope, project, received_at, ports.transcript)
                        .await?
                }
            };
            if route.held {
                return Ok(HookResponse::default());
            }
            let mut replayed_context = Vec::new();
            let mut replayed_startup = StagedEffects::default();
            for mut replay in route.replays {
                // The replay cannot spend the current delivery's receipt identity.
                let effect = match (replay.event_type, verified_post) {
                    (HookEventType::PostCompact, Some(verified)) => {
                        RoutedEffect::PostCompact(verified)
                    }
                    _ => RoutedEffect::None,
                };
                match dispatch_routed(
                    ports,
                    &mut replay,
                    scope,
                    project,
                    deadline,
                    admission,
                    effect,
                    StartupCarry::Replay(&mut replayed_startup),
                )
                .await
                {
                    Ok((response, _)) if replay.event_type == HookEventType::SessionStart => {
                        replayed_context.extend(response.context_contributors());
                    }
                    Ok(_) => {}
                    Err(error) => error.warn_held_replay(
                        replay.event_type.as_str(),
                        session_id(&replay),
                        &replay.session_id,
                    ),
                }
            }
            let effect = self
                .receipt_preparation
                .as_deref()
                .zip(receipt_delivery_id.filter(|id| !id.is_empty()))
                .map_or(
                    if startup_out.is_some() {
                        RoutedEffect::Carried
                    } else {
                        RoutedEffect::None
                    },
                    |(owner, id)| RoutedEffect::Receipt(owner, id),
                );
            let (mut response, prepared) = match dispatch_routed(
                ports,
                event,
                scope,
                project,
                deadline,
                admission,
                effect,
                StartupCarry::Delivery(&mut replayed_startup),
            )
            .await
            {
                Err(DispatchError::Handler(HandlerError::Ingress { reason })) => {
                    let response = HookResponse {
                        decision: HookDecision::Block,
                        reason: Some(reason),
                        ..Default::default()
                    };
                    // The refused delivery still settles what it carried, or refuses.
                    let prepared =
                        settle_startup(event, &response, scope, effect, &mut replayed_startup)
                            .await?;
                    (response, prepared)
                }
                Ok((mut response, prepared)) => {
                    response.add_context(replayed_context, true);
                    (response, prepared)
                }
                Err(error) => return Err(error),
            };
            // Only the delivery's own carried exit hands out; on any failure nothing does.
            if let (RoutedEffect::Carried, Some(out)) = (effect, startup_out) {
                *out = std::mem::take(&mut replayed_startup);
            }
            if self.receipt_preparation.is_some() {
                response.metadata.remove("_gobby_delivery_receipt");
                response.metadata.remove(FORCE_CONTINUE_BUDGET);
                if requests_force_continue(event, &response) {
                    let count = prepared
                        .as_ref()
                        .and_then(|receipt| receipt.force_continue_count);
                    response
                        .metadata
                        .insert(FORCE_CONTINUE_BUDGET.into(), json!(count));
                }
                if let Some(receipt) = prepared {
                    response.metadata.insert(
                        "_gobby_delivery_receipt".into(),
                        json!({
                            "receipt_id": receipt.receipt_id,
                            "original_envelope_id": receipt.original_envelope_id,
                            "delivery_generation": receipt.delivery_generation,
                        }),
                    );
                }
            }
            Ok(response)
        })
    }

    pub fn close<'a>(
        &'a self,
        webhooks: &'a dyn Webhooks,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        webhooks.close(Duration::from_secs(5))
    }
}

#[derive(Clone, Copy)]
enum RoutedEffect<'a> {
    None,
    Receipt(&'a dyn ReceiptPreparation, &'a str),
    /// The caller prepares the delivery's one receipt itself: unsettled startup and staged
    /// effects are handed to it instead of refusing the delivery.
    Carried,
    PostCompact(VerifiedPostCompact),
}

/// Where a routed event's unsettled startup staged effects go: a delivery carries the held
/// replays' effects in and settles them under its own receipt; a replay, which cannot spend the
/// delivery's receipt identity, hands its effects on to the delivery.
enum StartupCarry<'a> {
    Delivery(&'a mut StagedEffects),
    Replay(&'a mut StagedEffects),
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_routed(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    scope: EpochScope,
    admitted_project: Option<Uuid>,
    deadline: Instant,
    admission: &mut dyn AdmissionRelease,
    effect: RoutedEffect<'_>,
    carry: StartupCarry<'_>,
) -> Result<(HookResponse, Option<PreparedReceipt>), DispatchError> {
    match carry {
        StartupCarry::Replay(handed_on) => {
            let mut startup = StagedEffects::default();
            let result = route_unsettled(
                ports,
                event,
                scope,
                admitted_project,
                deadline,
                admission,
                effect,
                &mut startup,
                true,
            )
            .await;
            // Hand on before any failure is reported: the replay's startup pass still ran.
            *handed_on = handed_on.merge(&startup);
            result
        }
        StartupCarry::Delivery(startup) => {
            // Unsettled effects stay in `startup` on every exit, a failed one included.
            let (response, prepared) = route_unsettled(
                ports,
                event,
                scope,
                admitted_project,
                deadline,
                admission,
                effect,
                startup,
                false,
            )
            .await?;
            let settled = settle_startup(event, &response, scope, effect, startup).await?;
            Ok((response, prepared.or(settled)))
        }
    }
}

/// Settle the startup staged effects a delivery left unsettled under its own receipt, or refuse.
async fn settle_startup(
    event: &HookEvent,
    response: &HookResponse,
    scope: EpochScope,
    effect: RoutedEffect<'_>,
    startup: &mut StagedEffects,
) -> Result<Option<PreparedReceipt>, DispatchError> {
    if *startup == StagedEffects::default() || matches!(effect, RoutedEffect::Carried) {
        return Ok(None);
    }
    let session = session_id(event)
        .map(str::parse::<Uuid>)
        .transpose()
        .map_err(|_| DispatchError::Rule(DriverError::InputUnavailable))?
        .map(|session| session.to_string());
    let prepared = match (effect, session) {
        (RoutedEffect::Receipt(owner, envelope_id), Some(session_id)) => {
            owner
                .prepare(receipt_request(
                    event,
                    response,
                    scope,
                    &session_id,
                    envelope_id,
                    startup,
                ))
                .await?
        }
        _ => None,
    };
    if prepared.is_none() {
        return Err(DispatchError::Rule(DriverError::SeamUnavailable));
    }
    *startup = StagedEffects::default();
    Ok(prepared)
}

/// Route one event. Startup staged effects it does not settle under the delivery's own receipt
/// are left in `startup` for the caller.
#[allow(clippy::too_many_arguments)]
async fn route_unsettled(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    scope: EpochScope,
    admitted_project: Option<Uuid>,
    deadline: Instant,
    admission: &mut dyn AdmissionRelease,
    effect: RoutedEffect<'_>,
    startup: &mut StagedEffects,
    replay: bool,
) -> Result<(HookResponse, Option<PreparedReceipt>), DispatchError> {
    // Only the in-process deferred activation may leave startup effects for the receipt.
    event.metadata.remove(STARTUP_STAGED_EFFECTS);
    if let Some(response) = ensure_daemon_ready(ports.health, event.event_type).await? {
        return Ok((response, None));
    }
    if matches!(
        event.event_type,
        HookEventType::SessionStart | HookEventType::PreCompact | HookEventType::PostCompact
    ) && claude_subagent(event)
    {
        return Ok((HookResponse::default(), None));
    }
    let start = event.event_type == HookEventType::SessionStart;
    if start
        && let Some(response) = ports
            .sessions
            .prepare(event, scope, None, deadline, &mut None)
            .await?
    {
        return Ok((response, None));
    }
    let project = match admitted_project {
        Some(project) => ProjectResolution {
            project: pin_project(event, project),
            source: ProjectSource::Explicit,
            cached_session: None,
        },
        None => resolve_project(event, scope, ports.hub_machine, ports.project_reads).await?,
    };
    if project.source == ProjectSource::Skipped {
        return Ok((HookResponse::default(), None));
    }
    if !start {
        let mut prepared = None;
        if let Some(response) = ports
            .sessions
            .prepare(
                event,
                scope,
                project.cached_session.as_ref(),
                deadline,
                &mut prepared,
            )
            .await?
        {
            return Ok((response, None));
        }
        let activated = flush_deferred_session_materialization(
            ports.deferred,
            event,
            prepared.as_ref(),
            deadline,
            ports.grok,
        )
        .await;
        // Take what the pass staged before any activation failure propagates.
        *startup = startup.merge(&take_startup_staged_effects(event)?);
        if let Some(response) = activated.map_err(DispatchError::Handler)? {
            // A blocked start still records what its pass staged: the caller settles it.
            return Ok((response, None));
        }
    }
    let mut admitted = None;
    if let Some(response) = ports
        .sessions
        .post_activation(event, scope, &mut admitted)
        .await?
    {
        return Ok((response, None));
    }
    if !ports.handlers.has_handler(event.event_type) {
        return Ok((HookResponse::default(), None));
    }
    if ports.grok.mark_briefing_turn(event).await.is_err() {
        tracing::warn!("Grok prompt classification failed");
    }
    let handler_first = start
        || (event.event_type == HookEventType::PostCompact && event.source == SessionSource::Grok);
    // The provider session the delivery was admitted for, read before the handler can rewrite
    // the event; an empty id names no session.
    let admitted_identity =
        (start && !event.session_id.is_empty()).then(|| (event.source, event.session_id.clone()));
    let handled = if handler_first {
        let mut response = match invoke_handler(ports.handlers, event).await {
            Ok(response) => response,
            Err(error) => return Ok((handler_failure(error, start)?, None)),
        };
        if start
            && (matches!(response.decision, HookDecision::Block | HookDecision::Deny)
                || session_id(event).is_none())
        {
            // A refused or unbound start ships nothing its handler staged; only Grok's pending
            // owner keeps the key (see the merge below).
            if event.source != SessionSource::Grok {
                take_handler_staged_effects(&mut response)?;
            }
            let response = complete_response(ports, event, response, None, true, true).await?;
            return Ok((response, None));
        }
        Some(response)
    } else {
        None
    };
    let mut reconciled = None;
    if start
        || matches!(
            event.event_type,
            HookEventType::BeforeAgent | HookEventType::BeforeTool
        )
    {
        ports
            .sessions
            .reconcile(event, scope, &mut reconciled)
            .await?;
    }
    // A start's row is settled by its handler, after the admission steps, so only the reconcile
    // after the handler vouches for it, and only for the row the handler's own response settled
    // for the identity admitted before it ran.
    let binding = if start {
        reconciled
            .filter(|row| settled_by_handler(row, handled.as_ref(), admitted_identity.as_ref()))
    } else {
        admitted
    };
    let RuleEvaluation {
        response: rule,
        session_id,
        admitted_session,
        mut staged_effects,
        has_eager_changes,
    } = evaluate_rules(
        ports,
        event,
        binding,
        project.project,
        scope,
        deadline,
        admission,
    )
    .await?;
    let receipt = match effect {
        RoutedEffect::Receipt(owner, id) => session_id.map(|session| ((owner, id), session)),
        _ => None,
    };
    let discovery_context = if event.event_type == HookEventType::BeforeAgent
        && let Some(session_id) = session_id
    {
        let context =
            capture_first_turn_discovery(&rule, project.project, ports.discovery, deadline).await?;
        // Queuing the listing marks the session, with or without a proxy to answer it.
        if first_turn_listing(&rule).is_some() {
            staged_effects = staged_effects.merge(&StagedEffects {
                session_id: Some(json!(session_id)),
                session_variables: Some(json!({"servers_listed": true})),
                ..Default::default()
            });
        }
        context
    } else {
        Vec::new()
    };
    // The startup pass staged first; the delivery's own effects win. A replay hands its
    // startup effects on instead, since it has no receipt of its own. `startup` keeps them
    // until the receipt is prepared.
    let mut staged_effects = if replay {
        staged_effects
    } else {
        startup.merge(&staged_effects)
    };
    let mut has_staged_effects = staged_effects != StagedEffects::default();
    let carried = !replay && matches!(effect, RoutedEffect::Carried);
    if receipt.is_none() && (has_eager_changes || (has_staged_effects && !carried)) {
        return Err(DispatchError::Rule(DriverError::SeamUnavailable));
    }
    if carried {
        // The caller settles the whole set, startup first, under the receipt it prepares.
        *startup = staged_effects.clone();
    }
    let (mut response, rule, preserve_original) = if rule.decision != HookDecision::Allow {
        (rule, None, true)
    } else if let Some(response) = ports.webhooks.blocking(event, deadline).await? {
        (response, Some(rule), true)
    } else {
        match handled {
            Some(response) => (response, Some(rule), false),
            None => match invoke_handler(ports.handlers, event).await {
                Ok(response) => (response, Some(rule), false),
                Err(error) => {
                    let response = handler_failure(error, start)?;
                    if has_staged_effects {
                        return Err(DispatchError::Rule(DriverError::SeamUnavailable));
                    }
                    return Ok((response, None));
                }
            },
        }
    };
    // _agent.py:373-377: an allowed handler's own staged effects ship with the delivery's,
    // after them so the handler's keys win, under the same receipt and carry rules. Grok's
    // pending owner stashes and flushes its own in `complete_response`, so a Grok delivery keeps
    // the key; every other delivery consumes it, so it is never exported.
    if event.source != SessionSource::Grok {
        let handler = take_handler_staged_effects(&mut response)?;
        if !preserve_original
            && response.decision == HookDecision::Allow
            && handler != StagedEffects::default()
            && let Some(session) = admitted_session
        {
            owned_by(&handler, session)?;
            if receipt.is_none() && !carried {
                return Err(DispatchError::Rule(DriverError::SeamUnavailable));
            }
            staged_effects = staged_effects.merge(&handler);
            has_staged_effects = true;
            if carried {
                *startup = staged_effects.clone();
            }
        }
    }

    if let RoutedEffect::PostCompact(verified) = effect
        && !preserve_original
        && response.decision == HookDecision::Allow
    {
        ports
            .sessions
            .record_post_compact(event, scope, verified)
            .await?;
    }

    let prepared = match receipt {
        Some(((owner, envelope_id), session_id)) => {
            let session_id = session_id.to_string();
            let request = receipt_request(
                event,
                &response,
                scope,
                &session_id,
                envelope_id,
                &staged_effects,
            );
            if has_staged_effects {
                owner.prepare(request).await?
            } else {
                prepare_delivery_receipt(owner, Some(request)).await
            }
        }
        None => None,
    };
    if has_staged_effects && prepared.is_none() && !carried {
        return Err(DispatchError::Rule(DriverError::SeamUnavailable));
    }
    if prepared.is_some() {
        *startup = StagedEffects::default();
    }

    response.add_context(discovery_context, false);
    let grok_carrier = admitted_session
        .filter(|_| carried && !preserve_original && event.source == SessionSource::Grok);
    // The Grok owner's completed payload includes the handler's staged effects.
    // Carry it when the owner updates the key with represented context.
    let before_completion = grok_carrier
        .and_then(|_| response.metadata.get(HANDLER_STAGED_EFFECTS))
        .cloned();
    let mut response =
        complete_response(ports, event, response, rule, preserve_original, false).await?;
    if let Some(session) = grok_carrier
        && response.decision == HookDecision::Allow
        && let Some(effects) = response.metadata.get(HANDLER_STAGED_EFFECTS)
        && Some(effects) != before_completion.as_ref()
        && effects
            .get("grok_context_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| !ids.is_empty())
    {
        let mut owner = take_handler_staged_effects(&mut response)?;
        owned_by(&owner, session)?;
        let mut seen = HashSet::new();
        let ids = startup
            .grok_context_ids
            .iter()
            .chain(owner.grok_context_ids.iter())
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| seen.insert(*id))
            .collect::<Vec<_>>();
        owner.grok_context_ids = Some(json!(ids));
        *startup = startup.merge(&owner);
    }
    Ok((response, prepared))
}

/// The event metadata key the deferred activation leaves its synthetic start pass's staged
/// effects under, for the delivery's receipt.
pub const STARTUP_STAGED_EFFECTS: &str = "_startup_staged_effects";

/// Take the startup pass's staged effects off the event. A value that does not read as staged
/// effects refuses the delivery rather than losing them.
fn take_startup_staged_effects(event: &mut HookEvent) -> Result<StagedEffects, DispatchError> {
    event
        .metadata
        .remove(STARTUP_STAGED_EFFECTS)
        .map(serde_json::from_value)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|_| DispatchError::Rule(DriverError::InputUnavailable))
}

/// The response metadata key a native handler stages its own effects under
/// (receipt_effects.py:15 `STAGED_EFFECTS_FIELD`).
const HANDLER_STAGED_EFFECTS: &str = "_gobby_staged_effects";

/// Take a handler's staged effects off its response. A value that does not read as staged
/// effects refuses the delivery rather than losing them.
fn take_handler_staged_effects(
    response: &mut HookResponse,
) -> Result<StagedEffects, DispatchError> {
    response
        .metadata
        .remove(HANDLER_STAGED_EFFECTS)
        .map(serde_json::from_value)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|_| DispatchError::Rule(DriverError::InputUnavailable))
}

/// Refuse handler effects that name a session other than the one the delivery bound, so a
/// merge never re-owns the delivery's set. A nested startup context's owner counts too, as at
/// settlement (receipt_settlement.rs `acknowledge_locked`).
fn owned_by(effects: &StagedEffects, session: Uuid) -> Result<(), DispatchError> {
    let bound = json!(session.to_string());
    let startup = effects
        .startup_context
        .as_ref()
        .and_then(|context| context.get("session_id"));
    let foreign = [
        effects.session_id.as_ref(),
        effects.pending_message_session_id.as_ref(),
        startup,
    ]
    .into_iter()
    .flatten()
    .any(|owner| *owner != bound);
    if foreign {
        return Err(DispatchError::Rule(DriverError::InputUnavailable));
    }
    Ok(())
}

fn receipt_request<'a>(
    event: &HookEvent,
    response: &HookResponse,
    scope: EpochScope,
    session_id: &'a str,
    envelope_id: &'a str,
    staged_effects: &'a StagedEffects,
) -> ReceiptRequest<'a> {
    ReceiptRequest {
        scope,
        session_id,
        envelope_id,
        agy_turn_budget: if scope != EpochScope::Local || event.source != SessionSource::Agy {
            None
        } else if event.event_type == HookEventType::BeforeAgent
            && event
                .metadata
                .get("_native_hook_type")
                .and_then(Value::as_str)
                == Some("PreInvocation")
            && explicit_invocation_zero(&event.data)
        {
            Some(AgyTurnBudget::Start)
        } else {
            requests_force_continue(event, response).then_some(AgyTurnBudget::Continue)
        },
        staged_effects,
        skip_empty_receipt: matches!(
            event.event_type,
            HookEventType::BeforeTool | HookEventType::PermissionRequest
        ),
        finished_start: None,
    }
}

fn requests_force_continue(event: &HookEvent, response: &HookResponse) -> bool {
    event.source == SessionSource::Agy
        && matches!(
            event.event_type,
            HookEventType::AfterAgent | HookEventType::Stop
        )
        && matches!(response.decision, HookDecision::Block | HookDecision::Deny)
}

fn session_id(event: &HookEvent) -> Option<&str> {
    event
        .metadata
        .get("_platform_session_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
}

#[derive(Default)]
struct RuleEvaluation {
    response: HookResponse,
    session_id: Option<Uuid>,
    /// The session the rule driver kept. A driver that runs the pass for no session (the door's
    /// admission) clears the event's binding; only a kept session owns handler effects.
    admitted_session: Option<Uuid>,
    staged_effects: StagedEffects,
    has_eager_changes: bool,
}

async fn evaluate_rules(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    session_binding: Option<SessionBinding>,
    project: PassProject,
    checkout_origin: EpochScope,
    deadline: Instant,
    admission: &mut dyn AdmissionRelease,
) -> Result<RuleEvaluation, DispatchError> {
    let tool_classes = ports.sessions.tool_classes(event).await?;
    let session_id = session_id(event)
        .map(str::parse)
        .transpose()
        .map_err(|_| DispatchError::Rule(DriverError::InputUnavailable))?;
    let kind = event.event_type;
    let result = ports
        .rules
        .evaluate(DriverInput {
            event,
            supports_model_context: false,
            session_id,
            session_binding,
            project,
            checkout_origin,
            tool_classes: &tool_classes,
            deadline,
            admission,
            ownership: None,
            session_queries: None,
            task_queries: None,
        })
        .await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(DriverError::DeadlineExceeded)
            if matches!(kind, HookEventType::Stop | HookEventType::StopFailure) =>
        {
            return Ok(RuleEvaluation::default());
        }
        Err(error) => return Err(DispatchError::Rule(error)),
    };
    let kept = self::session_id(event).and_then(|id| id.parse::<Uuid>().ok());
    Ok(RuleEvaluation {
        response: outcome.response,
        session_id,
        admitted_session: session_id.filter(|session| kept == Some(*session)),
        staged_effects: outcome.staged_effects,
        // The bound native driver already persists eager changes.
        has_eager_changes: !outcome.eager_changes.is_empty(),
    })
}

/// Whether a start's re-read `row` is the one its handler settled: the handler's own response
/// names the row (`metadata.session_id`, set only on a settled start), and the row belongs to
/// the provider session admitted before the handler ran.
fn settled_by_handler(
    row: &SessionBinding,
    response: Option<&HookResponse>,
    admitted: Option<&(SessionSource, String)>,
) -> bool {
    let settled = response
        .and_then(|response| response.metadata.get("session_id"))
        .and_then(serde_json::Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    settled == Some(row.session_id)
        && admitted.is_some_and(|(source, external)| {
            row.source == source.as_str() && row.external_id == *external
        })
}

async fn invoke_handler(
    handlers: &dyn HookHandlers,
    event: &mut HookEvent,
) -> Result<HookResponse, HandlerError> {
    match event.event_type {
        HookEventType::SessionStart => handlers.handle_session_start(event).await,
        HookEventType::SessionEnd => handlers.handle_session_end(event).await,
        _ => handlers.handle_event(event).await,
    }
}

fn handler_failure(error: HandlerError, start: bool) -> Result<HookResponse, DispatchError> {
    let message = match error {
        HandlerError::Handler { message } => message,
        HandlerError::Ingress { reason } if !start => reason,
        HandlerError::Ingress { .. } | HandlerError::SeamUnavailable { .. } => {
            return Err(DispatchError::Handler(error));
        }
    };
    Ok(HookResponse {
        reason: Some(format!("Handler error: {message}")),
        ..Default::default()
    })
}
