//! Transactional workspace binding for hub and node sessions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_agents::activation::ActivationError;
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::{AgentWorkspaceBinding, lock_persistent, project_name, unavailable, valid_component};
use crate::node_commands::workspace_bind::{
    WorkspaceBindCommand, WorkspaceBindName, WorkspaceBindPayload,
};
use crate::node_commands::{CONTRACT_VERSION, CommandFrame, CommandTag, ReplyFrame, ReplyResult};
use crate::nodes::{HubNodes, internal_api::dispatch};

/// Hub-wide source of persistent workspace fences.
#[derive(Default)]
pub struct FenceClock(AtomicU64);

impl FenceClock {
    pub fn seeded(last_issued: u64) -> Self {
        Self(AtomicU64::new(last_issued))
    }

    /// Returns the next fence. The routing layer refuses the exhaustion sentinel.
    pub fn issue(&self) -> u64 {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
            });
        let mut previous = self.0.load(Ordering::Relaxed);
        loop {
            let next = wall.max(previous.saturating_add(1));
            match self
                .0
                .compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(observed) => previous = observed,
            }
        }
    }
}

type GuardKey = (Uuid, String);

/// Shared routing state for one hub.
#[derive(Default)]
pub struct WorkspaceRouteState {
    clock: FenceClock,
    guards: Mutex<HashMap<GuardKey, Weak<AsyncMutex<()>>>>,
}

impl WorkspaceRouteState {
    fn guard(
        &self,
        payload: &WorkspaceBindPayload,
    ) -> Result<Arc<AsyncMutex<()>>, WorkspaceUnavailable> {
        let mut guards = self.guards.lock().map_err(|_| unavailable())?;
        let key = (payload.project_id, payload.definition.clone());
        if let Some(guard) = guards.get(&key).and_then(Weak::upgrade) {
            return Ok(guard);
        }
        guards.retain(|_, guard| guard.strong_count() > 0);
        let guard = Arc::new(AsyncMutex::new(()));
        guards.insert(key, Arc::downgrade(&guard));
        Ok(guard)
    }
}

#[derive(PartialEq, Eq)]
struct NodeBind {
    request: DefinitionBindingRequest,
    machine: Uuid,
    payload: WorkspaceBindPayload,
}

enum Phase {
    Preflight {
        expected: Option<Box<NodeBind>>,
        next: Mutex<Option<NodeBind>>,
    },
    Answer {
        sent: NodeBind,
        path: String,
    },
}

/// Definition binder for a single activation.
pub struct RoutedWorkspaceBinding<'hub> {
    hub_machine: Uuid,
    hub: &'hub AgentWorkspaceBinding,
    state: &'hub WorkspaceRouteState,
    phase: Phase,
}

impl<'hub> RoutedWorkspaceBinding<'hub> {
    pub fn new(
        hub_machine: Uuid,
        hub: &'hub AgentWorkspaceBinding,
        state: &'hub WorkspaceRouteState,
    ) -> Self {
        Self {
            hub_machine,
            hub,
            state,
            phase: Phase::Preflight {
                expected: None,
                next: Mutex::new(None),
            },
        }
    }

    fn with_phase(&self, phase: Phase) -> Self {
        Self {
            hub_machine: self.hub_machine,
            hub: self.hub,
            state: self.state,
            phase,
        }
    }

    fn take_need(&self) -> Result<Option<NodeBind>, WorkspaceUnavailable> {
        match &self.phase {
            Phase::Preflight { next, .. } => Ok(next.lock().map_err(|_| unavailable())?.take()),
            Phase::Answer { .. } => Ok(None),
        }
    }

    async fn bind(
        &self,
        tx: &Transaction<'_>,
        request: &DefinitionBindingRequest,
    ) -> Result<String, WorkspaceUnavailable> {
        let machine =
            Uuid::parse_str(&request.machine_id).map_err(|_| refusal("invalid_machine_id"))?;
        if machine == self.hub_machine {
            return match &self.phase {
                Phase::Preflight { expected: None, .. } => self.hub.bind(tx, request).await,
                _ => Err(refusal("reply_refused")),
            };
        }
        let project_id = Uuid::parse_str(&request.project_id).map_err(|_| unavailable())?;
        let session_id = Uuid::parse_str(&request.session_id).map_err(|_| unavailable())?;
        let session_seq = u64::try_from(request.seq_num)
            .ok()
            .filter(|seq| *seq > 0)
            .ok_or_else(unavailable)?;
        let definition = request
            .definition
            .as_ref()
            .map(|pin| pin.identity.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        if !valid_component(definition, false) || (request.persistent && definition == "default") {
            return Err(unavailable());
        }
        let name = project_name(tx, project_id).await?;
        let fence = match &self.phase {
            Phase::Answer { sent, .. } => sent.payload.fence,
            Phase::Preflight { .. } => None,
        };
        let mut need = NodeBind {
            request: request.clone(),
            machine,
            payload: WorkspaceBindPayload {
                project_id,
                project_name: name,
                definition: definition.to_owned(),
                session_id,
                session_seq,
                persistent: request.persistent,
                fence,
            },
        };
        let current = match &self.phase {
            Phase::Answer { sent, path } if *sent == need => Some(path.as_str()),
            Phase::Preflight { expected, .. }
                if expected.as_deref().is_none_or(|sent| *sent == need) =>
            {
                None
            }
            _ => return Err(refusal("reply_refused")),
        };
        if request.persistent {
            lock_persistent(tx, request, project_id, definition, current, Some(machine)).await?;
        }
        if let Some(path) = current {
            return Ok(path.to_owned());
        }
        if let Phase::Preflight { expected, next } = &self.phase {
            let mut next = next.lock().map_err(|_| unavailable())?;
            if next.is_some() {
                return Err(refusal("reply_refused"));
            }
            if expected.is_some() {
                let fence = self.state.clock.issue();
                if fence == u64::MAX {
                    return Err(unavailable());
                }
                need.payload.fence = Some(fence);
            }
            *next = Some(need);
        }
        Err(unavailable())
    }
}

impl DefinitionWorkspaceBinding for RoutedWorkspaceBinding<'_> {
    type Receipt = ();

    fn bind_unchanged<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>> {
        Box::pin(self.bind(tx, request))
    }

    fn rebind<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>> {
        Box::pin(async {
            Ok(WorkspaceRebind {
                dir: self.bind(tx, request).await?,
                receipt: (),
            })
        })
    }

    fn rollback(&self, (): Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        self.hub.rollback(())
    }
}

/// Runs each database attempt to completion before waiting on the node or a guard.
pub async fn bind_through_node<T>(
    binding: &RoutedWorkspaceBinding<'_>,
    nodes: Option<&HubNodes>,
    deadline: Instant,
    mut attempt: impl AsyncFnMut(&RoutedWorkspaceBinding<'_>) -> Result<T, ActivationError>,
) -> Result<T, ActivationError> {
    let first = attempt(binding).await;
    let Some(mut need) = binding.take_need().map_err(ActivationError::Workspace)? else {
        return first;
    };
    if !matches!(first, Err(ActivationError::Workspace(_))) {
        return first;
    }

    let guard = need
        .payload
        .persistent
        .then(|| binding.state.guard(&need.payload))
        .transpose()
        .map_err(ActivationError::Workspace)?;
    let _guard = if let Some(guard) = &guard {
        let held = timeout_at(deadline, guard.lock())
            .await
            .map_err(|_| ActivationError::Workspace(refusal("node_timeout")))?;
        let guarded = binding.with_phase(Phase::Preflight {
            expected: Some(Box::new(need)),
            next: Mutex::new(None),
        });
        let result = attempt(&guarded).await;
        let Some(preflight) = guarded.take_need().map_err(ActivationError::Workspace)? else {
            return result;
        };
        if !matches!(result, Err(ActivationError::Workspace(_))) {
            return result;
        }
        need = preflight;
        Some(held)
    } else {
        None
    };

    let path = node_path(nodes, deadline, &need)
        .await
        .map_err(ActivationError::Workspace)?;
    let answered = binding.with_phase(Phase::Answer { sent: need, path });
    attempt(&answered).await
}

async fn node_path(
    nodes: Option<&HubNodes>,
    deadline: Instant,
    need: &NodeBind,
) -> Result<String, WorkspaceUnavailable> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(refusal("node_timeout"));
    }
    let timeout_ms = u64::try_from(remaining.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX);
    let id = Uuid::new_v4();
    let frame = CommandFrame::WorkspaceBind(WorkspaceBindCommand {
        frame_type: CommandTag,
        v: CONTRACT_VERSION,
        request_id: id,
        command: WorkspaceBindName,
        payload: need.payload.clone(),
    });
    let reply = timeout_at(
        deadline,
        dispatch(nodes, need.machine, id, frame, timeout_ms),
    )
    .await
    .map_err(|_| refusal("node_timeout"))?;
    match reply {
        ReplyFrame::Ok(reply) if reply.v == CONTRACT_VERSION => match reply.result {
            ReplyResult::WorkspaceBind(result) if valid_reply_path(&result.path, &need.payload) => {
                Ok(result.path)
            }
            _ => Err(refusal("reply_refused")),
        },
        ReplyFrame::Err(reply) => Err(refusal(match reply.error.code.as_str() {
            "node_offline" => "node_offline",
            "channel_closed" => "channel_closed",
            "node_timeout" => "node_timeout",
            "unknown_command" => "unknown_command",
            "unsupported_version" => "unsupported_version",
            "workspace_stale" => "workspace_stale",
            "workspace_unavailable" => "workspace_unavailable",
            "invalid_payload" => "invalid_payload",
            _ => "reply_refused",
        })),
        ReplyFrame::Ok(_) => Err(refusal("reply_refused")),
    }
}

fn refusal(code: &'static str) -> WorkspaceUnavailable {
    WorkspaceUnavailable {
        reason: code.to_owned(),
    }
}

fn valid_reply_path(path: &str, payload: &WorkspaceBindPayload) -> bool {
    if path.len() > 4096 || path.chars().any(char::is_control) {
        return false;
    }
    let (body, unc) = match path.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => (&path[3..], false),
        [b'/' | b'\\', b'/' | b'\\', ..] => (&path[2..], true),
        [b'/', ..] => (&path[1..], false),
        _ => return false,
    };
    let parts = body.split(['/', '\\']).collect::<Vec<_>>();
    if parts.iter().any(|part| matches!(*part, "." | ".."))
        || (unc
            && (parts.len() < 6 || parts[0].is_empty() || parts[0] == "?" || parts[1].is_empty()))
    {
        return false;
    }
    let leaf = if payload.persistent {
        "current".to_owned()
    } else {
        format!("session-{}", payload.session_seq)
    };
    parts.ends_with(&[
        "agents_workspaces",
        &payload.project_name,
        &payload.definition,
        &leaf,
    ])
}
