use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_core::tool_outcomes::{classify_raw_tool_result, tool_outcome_from_data};
use gobby_sessions::step_instances::{compare_and_update_step, stored_step_policy};
use gobby_sessions::variables::StepInstanceMutation;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::engine::agent_tools::{inner_arguments, is_reserved};
use crate::engine::lifecycle::{gobby_proxy_suffix, is_gobby_call_tool};
use crate::engine::native_driver::RuleHelpers;
use crate::engine::receipt_effects::StepTransitionNotice;
use crate::engine::step_handlers::HandlerScope;
use crate::engine::step_reads::{Step, task_id, workflow};
use crate::engine::step_tools::handler_task_reference;

use super::{
    CheckoutHelpers, DriverError, EnforcementInput, PENDING_NOTICE, StepCompletion,
    direct_after_tool, read_error, truthy,
};

pub(super) async fn apply(
    pool: &Pool,
    input: EnforcementInput<'_>,
    checkout: Option<&mut dyn CheckoutHelpers>,
) -> Result<StepCompletion, DriverError> {
    let Some(session_id) = input.session_id else {
        return Ok(StepCompletion::default());
    };
    let lock = StepInstanceMutation::new(session_id);
    pool.transaction(Some(&lock), async |txn| {
        apply_locked(txn, session_id, input, checkout).await
    })
    .await
}

async fn apply_locked(
    txn: &Transaction<'_>,
    session_id: Uuid,
    input: EnforcementInput<'_>,
    checkout: Option<&mut dyn CheckoutHelpers>,
) -> Result<StepCompletion, DriverError> {
    let Some(stored) = stored_step_policy(txn, session_id).await? else {
        return Ok(StepCompletion::default());
    };
    let workflow = workflow(&stored, session_id)?;
    let find_step = |name: &str| workflow.steps.iter().find(|step| step.name == name);
    let Some(mut step) = stored.current_step.as_deref().and_then(find_step) else {
        return Ok(StepCompletion::default());
    };
    let Some(mut call) = CompletedCall::from_input(input)? else {
        return Ok(StepCompletion::default());
    };
    if !call.native_variable
        && let Some((reference, project)) =
            handler_task_reference(input.project, call.outer, &call.arguments)
        && let Some(id) = task_id(txn, reference, &project).await?
    {
        call.arguments.insert("task_id".into(), id.into());
    }

    let helpers = RuleHelpers::new();
    let mut scope = HandlerScope::completion(
        &helpers,
        checkout,
        input,
        &workflow.variables,
        call.arguments,
        call.output,
    );
    let exit = workflow
        .exit_condition
        .as_deref()
        .filter(|when| !when.is_empty());
    if let Some(when) = exit
        && scope.workflow_condition(when, Some(&step.name)).await?
    {
        tracing::debug!(%session_id, "Step exit awaits workflow run completion");
        return Ok(StepCompletion::default());
    }

    let mut changes = Map::new();
    let mut step_variables = workflow.variables;
    if call.native_variable
        && !call.failed
        && let Some((name, value)) = scope.successful_variable()
        && !step_variables.contains_key(&name)
        && !is_reserved(&name)
    {
        scope.set(name.clone(), value.clone());
        changes.insert(name, value);
    }
    let handlers = if call.failed {
        &step.on_mcp_error
    } else {
        &step.on_mcp_success
    };
    for handler in handlers {
        if handler.get("server").and_then(Value::as_str) != Some(call.server)
            || handler.get("tool").and_then(Value::as_str) != Some(call.tool)
        {
            continue;
        }
        let Some(action) = handler.get("action").and_then(Value::as_str) else {
            continue;
        };
        if let Some(when) = handler.get("when").filter(|when| truthy(Some(when)))
            && !scope.condition(when, false).await?
        {
            continue;
        }
        if action == "advance_seat" {
            tracing::debug!(%session_id, "Step completion awaits seat advancement");
            return Ok(StepCompletion::default());
        }
        if action == "set_variable"
            && let Some(name) = handler.get("variable").and_then(Value::as_str)
            && !is_reserved(name)
            && let Some(value) = scope.value(handler.get("value")).await?
        {
            scope.set(name.to_owned(), value.clone());
            step_variables.insert(name.to_owned(), value.clone());
            changes.insert(name.to_owned(), value);
        }
    }
    if call.failed && changes.is_empty() {
        return Ok(StepCompletion {
            processed: true,
            ..StepCompletion::default()
        });
    }

    let mut path = vec![step.name.as_str()];
    for _ in 0..=workflow.steps.len() {
        let mut next = None;
        for transition in &step.transitions {
            if (transition.when.is_empty()
                || scope.workflow_condition(&transition.when, None).await?)
                && let Some(target) = find_step(&transition.to)
            {
                next = Some(target);
                break;
            }
        }
        let Some(next) = next else { break };
        let reentered = step.name == next.name;
        step = next;
        path.push(&step.name);
        for (name, value) in [
            ("consecutive_tool_blocks", Value::from(0)),
            ("_last_blocked_tool", Value::from("")),
            ("tool_block_pending", Value::Bool(false)),
        ] {
            if !step_variables.contains_key(name) {
                scope.set(name.to_owned(), value.clone());
            }
            changes.insert(name.to_owned(), value);
        }
        if let Some(when) = exit
            && scope.workflow_condition(when, Some(&step.name)).await?
        {
            break;
        }
        if reentered {
            break;
        }
    }

    let entered = (path.len() > 1).then_some(step.name.as_str());
    if entered.is_none() && changes.is_empty() {
        return Ok(StepCompletion {
            processed: true,
            ..StepCompletion::default()
        });
    }
    if !compare_and_update_step(txn, session_id, &stored, entered, &step_variables).await? {
        tracing::debug!(%session_id, "Step completion lost its instance version");
        return Ok(StepCompletion::default());
    }
    let mut notice = entered.map(|_| transition_notice(&path, step));
    if direct_after_tool(input.event)
        && let Some(text) = notice.take()
    {
        mutate_in(txn, session_id, &[PENDING_NOTICE], false, |stored| {
            let mut queue = match stored.remove(PENDING_NOTICE) {
                Some(Value::Array(queue)) => queue,
                _ => Vec::new(),
            };
            queue.push(json!(StepTransitionNotice {
                id: Uuid::new_v4(),
                text
            }));
            stored.insert(PENDING_NOTICE.into(), Value::Array(queue));
            ((), true)
        })
        .await
        .map_err(notice_error)?;
    }
    Ok(StepCompletion {
        changes,
        notice,
        processed: true,
    })
}

pub(super) async fn pending_notices(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Vec<StepTransitionNotice>, DriverError> {
    pool.transaction(None, async |txn| {
        mutate_in(txn, session_id, &[PENDING_NOTICE], false, |stored| {
            let notices = match stored.remove(PENDING_NOTICE) {
                Some(Value::Array(queue)) => queue
                    .into_iter()
                    .filter_map(|notice| {
                        serde_json::from_value::<StepTransitionNotice>(notice).ok()
                    })
                    .filter(|notice| !notice.text.trim().is_empty())
                    .collect(),
                _ => Vec::new(),
            };
            (notices, false)
        })
        .await
    })
    .await
    .map_err(notice_error)
}

fn notice_error(error: SessionVariableError) -> DriverError {
    match error {
        SessionVariableError::Transaction(error) => read_error(error),
        _ => DriverError::SeamUnavailable,
    }
}

fn transition_notice(path: &[&str], step: &Step) -> String {
    let mut notice = format!("Step transition: {}", path.join(" -> "));
    if let Some(status) = step
        .status_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        notice.push('\n');
        notice.push_str(status);
    }
    notice
}

struct CompletedCall<'a> {
    server: &'a str,
    tool: &'a str,
    outer: &'a Map<String, Value>,
    arguments: Map<String, Value>,
    output: Option<&'a Value>,
    failed: bool,
    native_variable: bool,
}

impl<'a> CompletedCall<'a> {
    fn from_input(input: EnforcementInput<'a>) -> Result<Option<Self>, DriverError> {
        let Some(name) = input.data.get("tool_name").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Some(arguments) = input.data.get("tool_input").and_then(Value::as_object) else {
            return Ok(None);
        };
        let outer = arguments;
        let native_variable = gobby_proxy_suffix(name) == Some("set_variable");
        let (server, tool, arguments) = if native_variable {
            ("gobby-workflows", "set_variable", arguments.clone())
        } else if is_gobby_call_tool(name) {
            let server = arguments
                .get("server_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let tool = arguments
                .get("tool_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let (Some(server), Some(tool)) = (server, tool) else {
                return Ok(None);
            };
            (
                server,
                tool,
                inner_arguments(arguments)?.map_or_else(Map::new, std::borrow::Cow::into_owned),
            )
        } else {
            return Ok(None);
        };
        let output = input.data.get("tool_output");
        let failed = truthy(input.event.metadata.get("is_failure"))
            || tool_outcome_from_data(&Value::Object(input.data.clone())).succeeded()
                == Some(false)
            || output
                .is_some_and(|output| classify_raw_tool_result(output).succeeded() == Some(false));
        Ok(Some(Self {
            server,
            tool,
            outer,
            arguments,
            output,
            failed,
            native_variable,
        }))
    }
}
