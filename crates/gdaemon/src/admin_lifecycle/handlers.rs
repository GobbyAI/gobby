use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::family::BackendStatus;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::admission::{Caller, bool_value, query_arg};
use super::bodies;
use super::ports::{AdminLifecyclePorts, GuardRefusal};
use crate::front_door::FrontDoorState;
use crate::lifecycle::shutdown_intent::MarkerIntent;
use crate::lifecycle::stop::control::{BeginError, MarkerSpec, StopIntent, StopRequest};

#[derive(Debug, Default)]
pub struct RestartGate(Arc<AtomicBool>);

#[derive(Debug)]
pub struct RestartTicket(Arc<AtomicBool>);

impl RestartGate {
    pub fn try_take(&self) -> Option<RestartTicket> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| RestartTicket(self.0.clone()))
    }
}

impl Drop for RestartTicket {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) async fn restart(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    caller: &Caller,
) -> Response<Body> {
    match try_restart(state, ports, parts, caller).await {
        Ok(body) => bodies::response(StatusCode::OK, body),
        Err(response) => response,
    }
}

async fn try_restart(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    caller: &Caller,
) -> Result<Value, Response<Body>> {
    let entered = Instant::now();
    let [force, terminals] = query_flags(parts, ["force", "terminals"])
        .map_err(|detail| bodies::response(StatusCode::UNPROCESSABLE_ENTITY, detail))?;
    let Some(ticket) = ports.restart_gate.try_take() else {
        return Ok(json!({
            "status": "already_restarting",
            "message": "Restart already in progress"
        }));
    };
    if !force {
        let active = ports
            .protected_runs
            .protected_runs(caller)
            .await
            .map_err(|_| bodies::unavailable(state))?;
        if !active.is_empty() {
            return Err(bodies::response(
                StatusCode::CONFLICT,
                json!({
                    "status": "restart_protected",
                    "message": "Restart blocked by active protected cron runs",
                    "protected_runs": active
                }),
            ));
        }
    }
    if let Some(message) = ports
        .start_proof
        .refusal()
        .await
        .map_err(|_| bodies::unavailable(state))?
    {
        return Err(bodies::response(
            StatusCode::CONFLICT,
            json!({
                "status": "start_refused",
                "message": message
            }),
        ));
    }
    let _guard = if force {
        None
    } else {
        Some(
            ports
                .handoff
                .try_guard(&ports.machine_id)
                .await
                .map_err(|error| match error {
                    GuardRefusal::Blocked(message) => bodies::response(
                        StatusCode::CONFLICT,
                        json!({
                            "status": "handoff_pending",
                            "message": message
                        }),
                    ),
                    GuardRefusal::Unavailable => bodies::unavailable(state),
                })?,
        )
    };
    let reservation = ports
        .stop
        .begin(Instant::now())
        .map_err(|error| stop_refusal(state, error))?;
    let backend_pid = match state.context.backend_status() {
        Some(BackendStatus::Starting { pid }) if state.client.forwards() => Some(pid),
        _ => None,
    };
    let mut details = Map::new();
    if terminals {
        details.insert("drain_terminals".into(), Value::Bool(true));
    }
    reservation
        .with_ticket(ticket)
        .hand_off(StopRequest {
            intent: StopIntent::Restart,
            drain_terminals: terminals,
            source: "http_restart",
            marker: Some(MarkerSpec {
                source: "http_restart",
                intent: MarkerIntent::Restart,
                details,
            }),
        })
        .map_err(|(error, _reservation)| stop_refusal(state, error))?;
    Ok(json!({
        "status": "restarting",
        "message": "Daemon restart initiated",
        "backend_pid": backend_pid,
        "response_time_ms": entered.elapsed().as_secs_f64() * 1000.0
    }))
}

fn stop_refusal(state: &FrontDoorState, error: BeginError) -> Response<Body> {
    match error {
        BeginError::StopBusy => bodies::shutdown_in_progress(),
        BeginError::StopUnavailable => bodies::unavailable(state),
    }
}

fn query_flags<const N: usize>(parts: &Parts, names: [&str; N]) -> Result<[bool; N], Value> {
    let mut flags = [false; N];
    let mut errors = Vec::new();
    for (flag, name) in flags.iter_mut().zip(names) {
        if let Some(input) = query_arg(parts, name) {
            match bool_value(&input) {
                Some(value) => *flag = value,
                None => errors.push(json!({
                    "type": "bool_parsing",
                    "loc": ["query", name],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": input
                })),
            }
        }
    }
    if errors.is_empty() {
        Ok(flags)
    } else {
        Err(json!({"detail": errors}))
    }
}
