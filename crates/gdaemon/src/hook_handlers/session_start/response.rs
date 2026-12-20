use gobby_core::route_family::BoxFut;
use gobby_ingress::handlers::responses::{SessionStartResponseInput, compose_session_response};
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse};
use serde_json::{Value, json};

use super::admission::StartMode;
use super::materialize::{LifecycleRow, LifecycleScope, MaterializedStart};

pub mod context_variables;
pub mod native;
pub mod reported_model;
pub mod startup_claim;

pub type StartEffect<'a, T = ()> = BoxFut<'a, Result<T, HandlerError>>;

#[derive(Debug, Eq, PartialEq)]
pub struct StartupClaim {
    pub generation: i32,
    pub owner: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextMode {
    Live,
    Full { commit: Option<StartupClaim> },
}

pub struct StartupContext {
    pub session_ref: Option<String>,
    pub task_id: Option<String>,
    pub mode: ContextMode,
    pub parts: Vec<(String, String)>,
}

pub trait SessionStartResponsePorts: Sync {
    fn context<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        mode: &'a StartMode,
        pre_created: bool,
    ) -> StartEffect<'a, StartupContext>;

    fn stamp_compact_notification<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a>;

    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a>;

    fn before_response<'a>(&'a self, row: Option<&'a LifecycleRow>) -> StartEffect<'a>;

    fn commit_context<'a>(
        &'a self,
        row: &'a LifecycleRow,
        claim: &'a StartupClaim,
    ) -> StartEffect<'a>;

    fn observe_model<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a LifecycleRow>,
    ) -> StartEffect<'a>;

    fn broadcast<'a>(&'a self, event: &'a HookEvent, response: &'a HookResponse)
    -> StartEffect<'a>;
}

pub async fn session_start(
    event: &mut HookEvent,
    scope: &LifecycleScope,
    start: MaterializedStart,
    ports: &impl SessionStartResponsePorts,
) -> Result<HookResponse, HandlerError> {
    let response = handle_session_start(event, scope, start, ports).await?;
    log_effect(
        "broadcast response",
        ports.broadcast(event, &response).await,
    );
    Ok(response)
}

/// Prepare a native SessionStart response for the outer pipeline's observer.
pub async fn handle_session_start(
    event: &mut HookEvent,
    scope: &LifecycleScope,
    start: MaterializedStart,
    ports: &impl SessionStartResponsePorts,
) -> Result<HookResponse, HandlerError> {
    let machine = scope.machine.to_string();
    let mut project = scope.project.to_string();
    let mut observed_row = None;
    let mut observed_task = None;
    let response = match start {
        MaterializedStart::Ready {
            row,
            mode,
            pre_created,
        } => {
            let identity = &row.identity;
            let verified_owner = pre_created && scope.verified_precreated == Some(identity.id);
            if identity.machine_id != scope.machine
                || identity.source != event.source
                || (identity.project_id != scope.project && !verified_owner)
            {
                return Err(HandlerError::SeamUnavailable {
                    message: "settled SessionStart row is outside admitted scope".into(),
                });
            }
            let session_id = identity.id.to_string();
            project = identity.project_id.to_string();
            event.session_id.clone_from(&identity.external_id);
            event.machine_id = Some(machine.clone());
            event.project_id = Some(project.clone());
            event
                .metadata
                .insert("_platform_session_id".into(), json!(session_id));
            let context = ports.context(event, &row, &mode, pre_created).await?;
            if mode == StartMode::Compact {
                log_effect(
                    "record compact notification time",
                    ports.stamp_compact_notification(&row).await,
                );
                log_effect(
                    "schedule compact continuation",
                    ports.schedule_compact_continuation(&row).await,
                );
            }
            log_effect("prepare response", ports.before_response(Some(&row)).await);
            let parent = row.parent_id.map(|id| id.to_string());
            let response = compose_session_response(SessionStartResponseInput {
                session_id: Some(&session_id),
                session_ref: context.session_ref.as_deref(),
                external_id: &identity.external_id,
                parent_session_id: parent.as_deref(),
                machine_id: &machine,
                project_id: Some(&project),
                task_id: context.task_id.as_deref(),
                additional_context: &context.parts,
                is_pre_created: pre_created,
                terminal_context: row.terminal_context.as_ref(),
            });
            if let ContextMode::Full {
                commit: Some(claim),
            } = &context.mode
            {
                log_effect(
                    "commit startup context",
                    ports.commit_context(&row, claim).await,
                );
            }
            observed_task = context.task_id;
            observed_row = Some(row);
            response
        }
        MaterializedStart::WithoutRow => {
            log_effect("prepare response", ports.before_response(None).await);
            compose_session_response(SessionStartResponseInput {
                session_id: None,
                session_ref: None,
                external_id: &event.session_id,
                parent_session_id: None,
                machine_id: &machine,
                project_id: Some(&project),
                task_id: None,
                additional_context: &[],
                is_pre_created: false,
                terminal_context: None,
            })
        }
        MaterializedStart::Refuse(reason) => HookResponse {
            decision: HookDecision::Block,
            reason: Some(reason),
            ..HookResponse::default()
        },
        MaterializedStart::Skip | MaterializedStart::Defer => HookResponse::default(),
    };

    let row = observed_row.as_deref();
    let mut observation = event.clone();
    observation.machine_id = Some(machine);
    observation.project_id = Some(project);
    observation.task_id.clone_from(&observed_task);
    for key in [
        "external_id",
        "sessionId",
        "session_id",
        "terminal_context",
        "gobby_terminal_id",
        "gobby_session_id",
        "parent_session_id",
        "machine_id",
        "project_id",
        "task_id",
        "metadata",
    ] {
        observation.data.remove(key);
    }
    observation.metadata.remove("_external_id");
    if let Some(row) = row {
        if let Some(terminal) = &row.terminal_context {
            observation
                .data
                .insert("terminal_context".into(), Value::Object(terminal.clone()));
        }
        if let Some(task_id) = observed_task {
            observation.data.insert("task_id".into(), json!(task_id));
        }
    } else {
        observation.metadata.remove("_platform_session_id");
    }
    log_effect(
        "record reported model",
        ports.observe_model(&observation, row).await,
    );
    *event = observation;
    Ok(response)
}

fn log_effect(step: &'static str, result: Result<(), HandlerError>) {
    if let Err(error) = result {
        tracing::warn!(step, ?error, "SessionStart effect failed");
    }
}

#[cfg(test)]
#[path = "response/tests.rs"]
mod tests;
