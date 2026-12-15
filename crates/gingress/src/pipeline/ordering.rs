//! Dormant dispatch boundaries; concrete bindings belong to composition.

use std::time::{Duration, Instant};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::{
        driver::{AdmissionRelease, DriverError, DriverInput, PassProject, RuleDriver},
        tool_class::ToolClassPolicy,
    },
    event::{
        ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
        correlate_hook_lifecycle,
    },
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    DispatchError,
    compaction::{CompactionOwnership, CompactionReader, claude_subagent},
    health::{HealthMonitor, ensure_daemon_ready},
    project::{ProjectReads, ProjectResolution, ProjectSource, pin_project, resolve_project},
    response::complete_response,
};
use crate::{
    seams::{GrokPendingContext, HandlerError, HookHandlers},
    sessions::activation::{DeferredMaterialization, flush_deferred_session_materialization},
};

/// The later session-binding pair supplies this ordered preparation port.
pub trait SessionPreparation: Send + Sync {
    fn prepare<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn post_activation<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn reconcile<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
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
    pub project_reads: &'a dyn ProjectReads,
    pub hub_machine: &'a str,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub sessions: &'a dyn SessionPreparation,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    pub grok: &'a dyn GrokPendingContext,
    pub rules: &'a dyn RuleDriver,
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
}

impl HookManager {
    /// Bind a receipt preparation owner for admitted deliveries.
    pub fn with_receipt_preparation(
        self,
        _owner: std::sync::Arc<dyn super::receipt::ReceiptPreparation>,
    ) -> Self {
        self
    }

    pub fn dispatch<'a>(
        &'a mut self,
        ports: &'a DispatchPorts<'a>,
        delivery: AdmittedDelivery<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        Box::pin(async move {
            let AdmittedDelivery {
                event,
                receipt_delivery_id: _,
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
            let route = self
                .compaction
                .route_in_project(event, scope, project, received_at, ports.transcript)
                .await?;
            if route.held {
                return Ok(HookResponse::default());
            }
            let mut replayed_context = Vec::new();
            for mut replay in route.replays {
                match dispatch_routed(ports, &mut replay, scope, project, deadline, admission).await
                {
                    Ok(response) if replay.event_type == HookEventType::SessionStart => {
                        replayed_context.extend(response.context_contributors());
                    }
                    Ok(_) => {}
                    Err(_) => tracing::warn!(
                        event_type = replay.event_type.as_str(),
                        "held hook replay failed"
                    ),
                }
            }
            let mut response =
                match dispatch_routed(ports, event, scope, project, deadline, admission).await {
                    Err(DispatchError::Handler(HandlerError::Ingress { reason })) => {
                        return Ok(HookResponse {
                            decision: HookDecision::Block,
                            reason: Some(reason),
                            ..Default::default()
                        });
                    }
                    result => result?,
                };
            response.add_context(replayed_context, true);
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

async fn dispatch_routed(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    scope: EpochScope,
    admitted_project: Option<Uuid>,
    deadline: Instant,
    admission: &mut dyn AdmissionRelease,
) -> Result<HookResponse, DispatchError> {
    if let Some(response) = ensure_daemon_ready(ports.health, event.event_type).await? {
        return Ok(response);
    }
    if matches!(
        event.event_type,
        HookEventType::SessionStart | HookEventType::PreCompact | HookEventType::PostCompact
    ) && claude_subagent(event)
    {
        return Ok(HookResponse::default());
    }
    let start = event.event_type == HookEventType::SessionStart;
    if start && let Some(response) = ports.sessions.prepare(event, scope, deadline).await? {
        return Ok(response);
    }
    let project = match admitted_project {
        Some(project) => ProjectResolution {
            project: pin_project(event, project),
            source: ProjectSource::Explicit,
        },
        None => resolve_project(event, scope, ports.hub_machine, ports.project_reads).await?,
    };
    if project.source == ProjectSource::Skipped {
        return Ok(HookResponse::default());
    }
    if !start {
        if let Some(response) = ports.sessions.prepare(event, scope, deadline).await? {
            return Ok(response);
        }
        if let Some(response) =
            flush_deferred_session_materialization(ports.deferred, event, deadline, ports.grok)
                .await
                .map_err(DispatchError::Handler)?
        {
            return Ok(response);
        }
    }
    if let Some(response) = ports.sessions.post_activation(event, scope).await? {
        return Ok(response);
    }
    if !ports.handlers.has_handler(event.event_type) {
        return Ok(HookResponse::default());
    }
    if ports.grok.mark_briefing_turn(event).await.is_err() {
        tracing::warn!("Grok prompt classification failed");
    }
    let handler_first = start
        || (event.event_type == HookEventType::PostCompact && event.source == SessionSource::Grok);
    let handled = if handler_first {
        let response = match invoke_handler(ports.handlers, event).await {
            Ok(response) => response,
            Err(error) => return handler_failure(error, start),
        };
        if start
            && (matches!(response.decision, HookDecision::Block | HookDecision::Deny)
                || session_id(event).is_none())
        {
            return complete_response(ports, event, response, None, true, true).await;
        }
        Some(response)
    } else {
        None
    };
    if start
        || matches!(
            event.event_type,
            HookEventType::BeforeAgent | HookEventType::BeforeTool
        )
    {
        ports.sessions.reconcile(event, scope).await?;
    }
    let rule = evaluate_rules(ports, event, project.project, scope, deadline, admission).await?;
    if rule.decision != HookDecision::Allow {
        return complete_response(ports, event, rule, None, true, false).await;
    }
    if let Some(response) = ports.webhooks.blocking(event, deadline).await? {
        return complete_response(ports, event, response, Some(rule), true, false).await;
    }
    let response = match handled {
        Some(response) => response,
        None => match invoke_handler(ports.handlers, event).await {
            Ok(response) => response,
            Err(error) => return handler_failure(error, start),
        },
    };
    complete_response(ports, event, response, Some(rule), false, false).await
}

fn session_id(event: &HookEvent) -> Option<&str> {
    event
        .metadata
        .get("_platform_session_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
}

async fn evaluate_rules(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    project: PassProject,
    checkout_origin: EpochScope,
    deadline: Instant,
    admission: &mut dyn AdmissionRelease,
) -> Result<HookResponse, DispatchError> {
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
            session_id,
            project,
            checkout_origin,
            tool_classes: &tool_classes,
            deadline,
            admission,
            ownership: None,
            session_queries: None,
        })
        .await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(DriverError::DeadlineExceeded)
            if matches!(kind, HookEventType::Stop | HookEventType::StopFailure) =>
        {
            return Ok(HookResponse::default());
        }
        Err(error) => return Err(DispatchError::Rule(error)),
    };
    // Native receipt finalization is not bound in this dormant pair. Refuse
    // any effect-bearing outcome rather than silently discarding its effects.
    if !outcome.eager_changes.is_empty() || outcome.staged_effects != Default::default() {
        return Err(DispatchError::Rule(DriverError::SeamUnavailable));
    }
    Ok(outcome.response)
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
