use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::{
    ActiveStepInstance, BindingCheck, StepMetadata, active_step_instance, release_lost_binding,
};
use gobby_sessions::variables::StepInstanceMutation;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::engine::receipt_effects::{
    PENDING_STEP_TRANSITION_NOTICE as PENDING_NOTICE, StepTransitionNotice,
};

use super::{
    ActiveStepRead, CheckoutHelpers, DriverError, EnforcementInput, HookEventType,
    LifecycleContext, PassRunner, State, StepCompletion, truthy,
};

mod completion;

/// Read the active step from the session owner on the hub.
pub struct HubActiveStepRead {
    pool: Arc<Pool>,
}

impl HubActiveStepRead {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl ActiveStepRead for HubActiveStepRead {
    fn complete<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepCompletion, DriverError>> {
        Box::pin(completion::apply(&self.pool, input, checkout))
    }

    fn pending_notices(
        self: Arc<Self>,
        session_id: Uuid,
    ) -> BoxFut<'static, Result<Vec<StepTransitionNotice>, DriverError>> {
        Box::pin(async move { completion::pending_notices(&self.pool, session_id).await })
    }

    fn read<'a>(
        &'a self,
        session_id: Uuid,
        session_variables: Option<&'a Map<String, Value>>,
    ) -> BoxFut<'a, Result<Option<ActiveStepInstance>, DriverError>> {
        Box::pin(async move {
            let lock = StepInstanceMutation::new(session_id);
            self.pool
                .transaction(session_variables.is_some().then_some(&lock), async |txn| {
                    if let Some(variables) = session_variables {
                        release_lost_binding(txn, session_id, variables, BindingCheck::Projected)
                            .await?;
                    }
                    active_step_instance(txn, session_id).await
                })
                .await
                .map_err(read_error)
        })
    }
}

pub(super) async fn complete(
    reader: Option<&dyn ActiveStepRead>,
    context: &LifecycleContext<'_>,
    data: &Map<String, Value>,
    state: &mut State,
    pass: &mut dyn PassRunner,
) -> Result<(Option<String>, bool), DriverError> {
    let event = context.event;
    let Some(reader) = reader.filter(|_| {
        context.is_spawned_agent
            && event.event_type == HookEventType::AfterTool
            && !truthy(event.metadata.get("_mcp_proxy_duplicate_after_tool"))
    }) else {
        return Ok((None, false));
    };
    let result = reader
        .complete(
            EnforcementInput::new(context, data, &state.vars),
            pass.checkout(),
        )
        .await?;
    state.absorb(result.changes);
    Ok((result.notice, result.processed))
}

pub(super) fn direct_after_tool(event: &super::HookEvent) -> bool {
    event.event_type == HookEventType::AfterTool
        && truthy(event.metadata.get("_mcp_proxy_direct_after_tool"))
}

pub(super) fn can_deliver_notice(context: &LifecycleContext<'_>) -> bool {
    context.supports_model_context
        && matches!(
            context.event.event_type,
            HookEventType::BeforeAgent | HookEventType::BeforeTool | HookEventType::AfterTool
        )
        && !direct_after_tool(context.event)
}

pub(in crate::engine) fn read_error(error: TransactionError) -> DriverError {
    match error {
        TransactionError::Pool(PoolError::AcquireTimeout) => DriverError::DeadlineExceeded,
        TransactionError::Server(error)
            if error.code().is_some_and(|code| code.code() == "57014") =>
        {
            DriverError::DeadlineExceeded
        }
        _ => DriverError::SeamUnavailable,
    }
}

pub(super) async fn inject(
    reader: &dyn ActiveStepRead,
    context: &LifecycleContext<'_>,
    state: &mut State,
) -> Result<(), DriverError> {
    if !context.is_spawned_agent {
        return Ok(());
    }
    let Some(session_id) = context.session_id else {
        return Ok(());
    };
    let event_type = context.event.event_type;
    let variables = (event_type != HookEventType::AfterTool).then_some(context.variables);
    let step = match reader.read(session_id, variables).await {
        Ok(instance) => instance.and_then(current_step),
        Err(DriverError::DeadlineExceeded) => return Err(DriverError::DeadlineExceeded),
        Err(error) => {
            tracing::warn!(%session_id, ?event_type, ?error, "Could not project current step");
            return Ok(());
        }
    };
    let (name, status, description, idle) = match step {
        Some(step) => (step.name, step.status_message, step.description, step.idle),
        None => (String::new(), None, None, false),
    };
    state.step_baseline = Map::from_iter([
        ("current_step".into(), Value::String(name)),
        (
            "current_step_status_message".into(),
            Value::String(status.unwrap_or_default()),
        ),
        (
            "current_step_description".into(),
            Value::String(description.unwrap_or_default()),
        ),
        ("current_step_idle".into(), Value::Bool(idle)),
    ]);
    state.vars.extend(state.step_baseline.clone());
    Ok(())
}

fn current_step(instance: ActiveStepInstance) -> Option<StepMetadata> {
    let name = instance.current_step.filter(|name| !name.is_empty())?;
    let installed = instance.installed.is_some();
    let metadata = instance.installed.unwrap_or(instance.snapshot);
    metadata
        .steps
        .into_iter()
        .find(|step| step.name == name)
        .or_else(|| {
            installed.then(|| StepMetadata {
                description: Some("The installed definition removed the active step.".into()),
                status_message: Some(format!(
                    "The installed definition removed step '{name}'. Tool access is restricted; \
                 handoff and memory access, plus end_agent_run with blockers, remain available. \
                 Coordinate recovery with the session's parent or operator."
                )),
                name,
                idle: false,
            })
        })
}
