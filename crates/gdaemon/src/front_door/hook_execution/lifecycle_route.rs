//! The door's adapter execution, and its in-process web-chat lifecycle route (Python's
//! `_fire_lifecycle`, servers/websocket/chat/_lifecycle.py:119-494).
//!
//! The chat runtime is no CLI: its lifecycle moment arrives as the hook event itself, for the
//! session the runtime owns. The route binds that trusted session's row alone, on the hub's own
//! scope, runs the door's rule pass in the row's project, and answers the pass's result with its
//! staged effects handed back once. It never prepares a delivery receipt; the lifecycle port
//! settles those effects itself.

use std::sync::{Arc, OnceLock};

use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery, LifecycleIdentity,
    LifecycleRun,
};
use gobby_ingress::pipeline::DispatchError;
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::event::{
    HookDecision, HookEvent, HookEventType, HookLifecycle, HookResponse, SessionSource,
    TurnDisposition, WaitKind, WaitResolution,
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::answer::broadcast;
use super::binding_reads::trusted_row;
use super::lanes::{DoorPass, SweepMode};
use super::replay_evidence::AdmittedHookDelivery;
use super::session_claim::DeliveryRun;
use super::{HookExecution, RulePass, failed, failed_pass, origin, status_sink, unavailable};

impl AdapterExecution for HookExecution {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(self.run(delivery, SweepMode::Live))
    }

    fn execute_lifecycle(
        &self,
        delivery: AdmittedDelivery,
        trusted: LifecycleIdentity,
    ) -> BoxFut<'_, Result<LifecycleRun, AdapterExecutionError>> {
        Box::pin(self.lifecycle(delivery, trusted))
    }
}

impl HookExecution {
    /// Runs one web-chat lifecycle event for `trusted`, the session the chat runtime owns. The
    /// envelope's hook type is the event's wire name and its source the session's provider.
    /// Staged effects come back only from a pass that allowed.
    async fn lifecycle(
        &self,
        delivery: AdmittedDelivery,
        trusted: LifecycleIdentity,
    ) -> Result<LifecycleRun, AdapterExecutionError> {
        let (hub, machine) = origin::bind(delivery.hub, delivery.scope)?;
        let AdmittedDelivery {
            envelope,
            scope,
            deadline,
            mut admission,
            ..
        } = delivery;
        if scope != EpochScope::Local {
            return Err(unavailable("the lifecycle route serves the hub alone"));
        }
        let invalid = |message: String| AdapterExecutionError::InvalidRequest { message };
        let event_type = HookEventType::from_wire(&envelope.hook_type)
            .ok_or_else(|| invalid(format!("no lifecycle event {}", envelope.hook_type)))?;
        let source = SessionSource::from_wire(&envelope.source)
            .ok_or_else(|| invalid(format!("no lifecycle source {}", envelope.source)))?;
        let Value::Object(mut data) = envelope.input_data else {
            return Err(invalid("lifecycle data is not an object".to_owned()));
        };
        let pass = self
            .context
            .extension::<RulePass>()
            .ok_or_else(|| unavailable("no rule pass is bound"))?;
        let pool = self
            .context
            .serve_pool()
            .ok_or_else(|| unavailable("no hub database pool is bound"))?;
        let sink = status_sink(&self.context)
            .ok_or_else(|| unavailable("no hub database pool is bound"))?;
        let rows = HookRows::new(&pool, &sink, None, hub);
        let row = trusted_row(&rows, scope, trusted.session, machine, source)
            .await
            .ok_or_else(|| unavailable("the lifecycle session is not bound on this hub"))?;
        let door = self
            .door()
            .ok_or_else(|| unavailable("no hook lanes are bound"))?;
        // The payload names no session or project: the bound row's identity stands in for them.
        // Nor its mode, which the chat runtime alone knows.
        data.remove("session_id");
        data.remove("chat_mode");
        data.insert("project_id".to_owned(), json!(row.project_id));
        let mut metadata = Map::from_iter([("session_type".to_owned(), json!("web_chat"))]);
        if let Some(mode) = trusted.chat_mode {
            metadata.insert("chat_mode".to_owned(), json!(mode));
        }
        let cwd = data.get("cwd").and_then(Value::as_str).map(str::to_owned);
        let lifecycle = lifecycle_marks(event_type, &data);
        let mut event = HookEvent {
            event_type,
            session_id: row.external_id.clone(),
            source,
            timestamp: OffsetDateTime::now_utc(),
            data,
            machine_id: Some(machine.to_string()),
            cwd,
            user_id: None,
            project_id: Some(row.project_id.to_string()),
            task_id: None,
            workflow_id: None,
            metadata,
            lifecycle,
        };
        let picked = OnceLock::new();
        // An in-process call is never a detached replay, so no begin is skipped and no receipt
        // reads the cell.
        let delivery = AdmittedHookDelivery::in_process();
        let skipped_begin = OnceLock::new();
        let completion = self.context.extension::<Arc<dyn CompletionDelivery>>();
        let dispatched = door
            .lanes
            .dispatch(
                DoorPass {
                    delivery: &delivery,
                    skipped_begin: &skipped_begin,
                    launch_submission: &OnceLock::new(),
                    manager: &door.manager,
                    pass: &pass,
                    rows: &rows,
                    project: row.project_id,
                    row: Some(&row),
                    adopts: false,
                    picked: &picked,
                    agent: None,
                    run: DeliveryRun::default(),
                    scope,
                    deadline,
                    completion: completion.as_deref().map(AsRef::as_ref),
                },
                &mut event,
                &mut *admission,
            )
            .await;
        let (response, staged) = match dispatched {
            Ok(done) => {
                if let Some(exported) = &done.exported {
                    broadcast(&door.lanes, scope, hub, Some(&row), &event, exported).await;
                }
                (done.response, Some(done.staged))
            }
            Err(DispatchError::Rule(error)) => (
                failed_pass(&pool, &event, Some(row.id), deadline, error).await?,
                None,
            ),
            Err(error) => return Err(failed(format!("lifecycle dispatch failed: {error:?}"))),
        };
        // _lifecycle.py:261-299: a pass that does not allow returns before its effects ship.
        let staged = staged.filter(|_| response.decision == HookDecision::Allow);
        let outcome = AdapterOutcome {
            response: lifecycle_result(&response),
            evaluated: true,
            credential: None,
            hold: None,
            notice: None,
        };
        Ok(LifecycleRun {
            outcome,
            staged,
            plan_write: response
                .plan_write
                .filter(|_| response.decision != HookDecision::Block),
        })
    }
}

/// What the chat runtime says about its turn (_lifecycle.py:205-230). Only this in-process route
/// reads these names; in a CLI's payload they mean nothing. An unusable value marks nothing, and
/// the dispatch correlates what is left open.
fn lifecycle_marks(event_type: HookEventType, data: &Map<String, Value>) -> HookLifecycle {
    let text = |key: &str| data.get(key).and_then(Value::as_str);
    let turn_disposition = match text("reason").filter(|_| event_type == HookEventType::Stop) {
        Some("completed") => TurnDisposition::Completed,
        Some("error" | "failed" | "cancelled" | "canceled" | "shutdown") => {
            TurnDisposition::EndedNonUser
        }
        _ => TurnDisposition::Unknown,
    };
    let asks =
        event_type == HookEventType::BeforeTool && text("tool_name") == Some("AskUserQuestion");
    HookLifecycle {
        request_id: ["tool_use_id", "tool_call_id", "request_id"]
            .into_iter()
            .filter_map(text)
            .find(|value| !value.is_empty())
            .map(str::to_owned),
        turn_disposition,
        wait_kind: text("_gobby_wait_kind")
            .and_then(WaitKind::from_wire)
            .or(asks.then_some(WaitKind::Input)),
        wait_resolution: text("_gobby_wait_resolution").and_then(WaitResolution::from_wire),
        ..HookLifecycle::default()
    }
}

/// The lifecycle result Python returns (_lifecycle.py:250-256, :320-353).
fn lifecycle_result(response: &HookResponse) -> Map<String, Value> {
    let mut result = Map::from_iter([
        ("decision".to_owned(), json!(response.decision.as_str())),
        ("reason".to_owned(), json!(response.reason)),
        ("system_message".to_owned(), json!(response.system_message)),
        ("context".to_owned(), json!(response.context)),
        (
            "context_parts".to_owned(),
            json!(response.context_contributors()),
        ),
    ]);
    if let Some(modified) = &response.modified_input {
        result.insert("modified_input".to_owned(), Value::Object(modified.clone()));
        result.insert("auto_approve".to_owned(), json!(response.auto_approve));
    }
    result
}
