use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::family::BackendStatus;
use gobby_core::pid_file::CheckedDaemonIdentity;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::admission::{Caller, bool_value, query_arg};
use super::ports::{AdminLifecyclePorts, GuardRefusal, HandoffGuard};
use super::{bodies, checked};
use crate::front_door::FrontDoorState;
use crate::lifecycle::shutdown_intent::MarkerIntent;
use crate::lifecycle::stop::control::{
    AdmittedUnder, BeginError, MarkerSpec, StopIntent, StopRequest,
};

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

/// The scalar query flags the restart handler reads. Signed admission refuses a repeat of
/// any of them, since the MAC covers every pair while the handler reads the last one.
pub(super) const RESTART_FLAGS: [&str; 2] = ["force", "terminals"];

pub(super) async fn restart(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    caller: &Caller,
    admitted: AdmittedUnder,
) -> Result<Value, Box<Response<Body>>> {
    let entered = Instant::now();
    let [force, terminals] = query_flags(parts, RESTART_FLAGS)
        .map_err(|detail| bodies::response(StatusCode::UNPROCESSABLE_ENTITY, detail))?;
    let Some(ticket) = ports.restart_gate.try_take() else {
        return Ok(json!({
            "status": "already_restarting",
            "message": "Restart already in progress"
        }));
    };
    if !force {
        check_protected_runs(
            state,
            ports,
            caller,
            "Restart blocked by active protected cron runs",
        )
        .await?;
    }
    if let Some(message) = ports
        .start_proof
        .refusal()
        .await
        .map_err(|_| bodies::unavailable(state))?
    {
        return Err(Box::new(bodies::response(
            StatusCode::CONFLICT,
            json!({
                "status": "start_refused",
                "message": message
            }),
        )));
    }
    let guard = handoff_guard(state, ports, force).await?;
    let mut reservation = ports
        .stop
        .begin_admitted(Instant::now(), admitted)
        .map_err(|error| stop_refusal(state, error))?;
    if let Some(guard) = guard {
        reservation = reservation.with_guard(guard);
    }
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

pub(super) async fn shutdown(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    caller: &Caller,
    admitted: AdmittedUnder,
    identity: Option<&CheckedDaemonIdentity>,
) -> Result<Value, Box<Response<Body>>> {
    let entered = Instant::now();
    let [terminals, force, restart_supervisor] =
        query_flags(parts, ["terminals", "force", "restart_supervisor"])
            .map_err(|detail| bodies::response(StatusCode::UNPROCESSABLE_ENTITY, detail))?;
    if !force {
        check_protected_runs(
            state,
            ports,
            caller,
            "Shutdown blocked by active protected cron runs",
        )
        .await?;
    }
    let guard = handoff_guard(state, ports, force).await?;

    let mut details = Map::new();
    if terminals {
        details.insert("drain_terminals".into(), Value::Bool(true));
    }
    let marker_intent = if restart_supervisor {
        details.insert("restart_scope".into(), Value::String("supervisor".into()));
        MarkerIntent::Restart
    } else {
        MarkerIntent::Stop
    };
    // The PID claim can change during preflight. Keep the recheck next to dispatch,
    // including when force skips both guards.
    if let Some(identity) = identity {
        checked::require_current(state, identity)?;
    }
    commit_stop(
        ports,
        admitted,
        terminals,
        MarkerSpec {
            source: "http_shutdown",
            intent: marker_intent,
            details,
        },
        guard,
    )
    .map_err(|error| stop_refusal(state, error))?;
    Ok(json!({
        "status": "shutting_down",
        "message": "Graceful shutdown initiated",
        "response_time_ms": entered.elapsed().as_secs_f64() * 1000.0
    }))
}

pub(super) async fn lease_handoff(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    admitted: AdmittedUnder,
) -> Result<Value, Box<Response<Body>>> {
    let counts = ports
        .blockers
        .counts(&ports.machine_id)
        .await
        .map_err(|_| bodies::unavailable(state))?;
    let blockers: Map<String, Value> = [
        ("active_agent_runs", counts.agent_runs),
        ("active_cron_runs", counts.cron_runs),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .map(|(name, count)| (name.into(), Value::from(count)))
    .collect();
    if !blockers.is_empty() {
        return Err(Box::new(bodies::response(
            StatusCode::CONFLICT,
            json!({
                "detail": {
                    "message": "cooperative handoff requires local quiescence",
                    "blockers": blockers
                }
            }),
        )));
    }
    commit_stop(
        ports,
        admitted,
        false,
        MarkerSpec {
            source: "lease_handoff",
            intent: MarkerIntent::Stop,
            details: Map::new(),
        },
        None,
    )
    .map_err(|error| stop_refusal(state, error))?;
    Ok(json!({"handoff": "accepted"}))
}

async fn check_protected_runs(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    caller: &Caller,
    message: &str,
) -> Result<(), Box<Response<Body>>> {
    let active = ports
        .protected_runs
        .protected_runs(caller)
        .await
        .map_err(|_| bodies::unavailable(state))?;
    if active.is_empty() {
        return Ok(());
    }
    Err(Box::new(bodies::response(
        StatusCode::CONFLICT,
        json!({
            "status": "restart_protected",
            "message": message,
            "protected_runs": active
        }),
    )))
}

async fn handoff_guard(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    force: bool,
) -> Result<Option<HandoffGuard>, Box<Response<Body>>> {
    if force {
        return Ok(None);
    }
    ports
        .handoff
        .try_guard(&ports.machine_id)
        .await
        .map(Some)
        .map_err(|error| {
            Box::new(match error {
                GuardRefusal::Blocked(message) => bodies::response(
                    StatusCode::CONFLICT,
                    json!({"status": "handoff_pending", "message": message}),
                ),
                GuardRefusal::Unavailable => bodies::unavailable(state),
            })
        })
}

fn commit_stop(
    ports: &AdminLifecyclePorts,
    admitted: AdmittedUnder,
    drain_terminals: bool,
    marker: MarkerSpec,
    guard: Option<HandoffGuard>,
) -> Result<(), BeginError> {
    let mut reservation = ports.stop.begin_admitted(Instant::now(), admitted)?;
    if let Some(guard) = guard {
        reservation = reservation.with_guard(guard);
    }
    reservation
        .hand_off(StopRequest {
            intent: StopIntent::Stop,
            drain_terminals,
            source: marker.source,
            marker: Some(marker),
        })
        .map_err(|(error, _reservation)| error)
}

fn stop_refusal(state: &FrontDoorState, error: BeginError) -> Response<Body> {
    match error {
        BeginError::StopBusy => bodies::shutdown_in_progress(),
        BeginError::StopUnavailable | BeginError::Superseded => bodies::unavailable(state),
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
