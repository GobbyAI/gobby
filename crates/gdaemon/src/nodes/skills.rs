//! Skills requests and effect ownership on the authenticated node channel.

use std::{
    collections::HashMap,
    future::pending,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::future::BoxFuture;
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};
use uuid::Uuid;

use super::{agents::NodeAgents, registry::Registry};
use crate::node_commands::{
    CONTRACT_VERSION, CommandFrame, CommandTag, ErrReply, ErrorBody, FalseFlag, OkReply,
    ReplyFrame, ReplyResult, ReplyTag, Stage, TrueFlag,
    skills::{
        CheckoutId, MAX_RUN_MS, SkillsCancelCommand, SkillsCancelName, SkillsCancelPayload,
        SkillsCancelResult, SkillsLocalCommand, SkillsLocalName, SkillsLocalPayload,
        SkillsLocalResult, SkillsOperation, SkillsScope, encoded_fits,
    },
};

pub(crate) const LOCAL: &str = "skills.local";
pub(crate) const CANCEL: &str = "skills.cancel";

/// An admitted local root. The effect adapter pins filesystem identity before use.
#[derive(Debug)]
pub struct SelectedCheckout {
    pub project_id: Uuid,
    pub root: PathBuf,
}

/// Implementations start work in the returned future, only while its
/// cancellation watch is false, and finish any owned teardown before returning.
/// They must not detach effect work.
pub trait SkillsEffect: Send + Sync + 'static {
    fn execute(
        &self,
        checkout: SelectedCheckout,
        operation: SkillsOperation,
        cancelled: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<SkillsLocalResult, SkillsEffectFailure>>;
}

#[derive(Clone, Copy, Debug)]
pub enum SkillsEffectFailure {
    InvalidInput,
    Conflict,
    Unavailable,
    Io,
}

impl SkillsEffectFailure {
    fn reply(self, id: Uuid) -> ReplyFrame {
        let (code, message) = match self {
            Self::InvalidInput => ("invalid_payload", "invalid local Skills operation"),
            Self::Conflict => ("conflict", "the selected Skills content changed"),
            Self::Unavailable => ("unavailable", "local Skills effects are unavailable"),
            Self::Io => ("effect_failed", "the local Skills effect failed"),
        };
        error(id, code, message, Stage::Partial)
    }
}

#[derive(Debug)]
pub enum SkillsRequestError {
    Unavailable,
    InvalidRequest,
    Deadline,
    Cancelled,
    CleanupUnconfirmed,
    UnexpectedReply,
    Remote(ErrorBody),
}

/// Dispatch on an already-authorized hub selection. `budget` comes from the
/// caller's trusted remaining request budget, never the command input.
/// The supervisor retains cleanup ownership when the caller's future is dropped.
pub async fn request_local(
    registry: &Registry,
    scope: SkillsScope,
    operation: SkillsOperation,
    budget: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<SkillsLocalResult, SkillsRequestError> {
    let sender = registry
        .command_sender(scope.machine_id)
        .filter(|sender| sender.admits_skills(scope.machine_id))
        .ok_or(SkillsRequestError::Unavailable)?;
    let budget = budget.min(Duration::from_millis(MAX_RUN_MS));
    let max_run_ms = u64::try_from(budget.as_millis()).unwrap_or(MAX_RUN_MS);
    if max_run_ms == 0 || !operation_is_relative(&operation) {
        return Err(SkillsRequestError::InvalidRequest);
    }
    if *shutdown.borrow() {
        return Err(SkillsRequestError::Cancelled);
    }
    let now = unix_ms().ok_or(SkillsRequestError::Unavailable)?;
    let deadline = Instant::now() + budget;
    let request_id = Uuid::new_v4();
    let frame = CommandFrame::SkillsLocal(SkillsLocalCommand {
        frame_type: CommandTag,
        v: CONTRACT_VERSION,
        request_id,
        command: SkillsLocalName,
        payload: SkillsLocalPayload {
            scope: scope.clone(),
            deadline_unix_ms: now.saturating_add(max_run_ms),
            max_run_ms,
            operation,
        },
    });
    if !encoded_fits(&frame) {
        return Err(SkillsRequestError::InvalidRequest);
    }

    let (mut reply, outcome) = oneshot::channel();
    tokio::spawn(async move {
        let request = sender.request(request_id, frame);
        tokio::pin!(request);
        let reason = tokio::select! {
            biased;
            result = &mut request => {
                let _ = reply.send(local_result(result));
                return;
            }
            _ = reply.closed() => SkillsRequestError::Cancelled,
            _ = shutdown.wait_for(|value| *value) => SkillsRequestError::Cancelled,
            _ = sleep_until(deadline) => SkillsRequestError::Deadline,
        };
        let cancel_id = Uuid::new_v4();
        let cancel = CommandFrame::SkillsCancel(SkillsCancelCommand {
            frame_type: CommandTag,
            v: CONTRACT_VERSION,
            request_id: cancel_id,
            command: SkillsCancelName,
            payload: SkillsCancelPayload {
                scope,
                original_request_id: request_id,
            },
        });
        // Keep polling the original send/reply on this same connection. Its
        // queue reservation was created before the cancel's reservation.
        let cleanup = async {
            let (terminal, acknowledgement) =
                tokio::join!(&mut request, sender.request(cancel_id, cancel));
            let terminal_seen = matches!(
                terminal,
                Some(
                    ReplyFrame::Ok(OkReply {
                        v: CONTRACT_VERSION,
                        result: ReplyResult::SkillsLocal(_),
                        ..
                    }) | ReplyFrame::Err(ErrReply {
                        v: CONTRACT_VERSION,
                        ..
                    })
                )
            );
            let drained = matches!(
                acknowledgement,
                Some(ReplyFrame::Ok(OkReply {
                    v: CONTRACT_VERSION,
                    result: ReplyResult::SkillsCancel(SkillsCancelResult::Cancelled),
                    ..
                }))
            );
            terminal_seen && drained
        };
        // Cleanup has the same upper bound as effect lifetime. Timing out here
        // leaves the node's independent deadline and teardown owner in force.
        let cleanup_deadline = Instant::now() + Duration::from_millis(MAX_RUN_MS);
        let confirmed = matches!(timeout_at(cleanup_deadline, cleanup).await, Ok(true));
        let result = if confirmed {
            reason
        } else {
            SkillsRequestError::CleanupUnconfirmed
        };
        if reply.send(Err(result)).is_err() && !confirmed {
            tracing::warn!(target: "gobby.nodes.skills", %request_id, "Skills effect cleanup unconfirmed after caller cancellation");
        }
    });
    outcome
        .await
        .unwrap_or(Err(SkillsRequestError::CleanupUnconfirmed))
}

fn local_result(reply: Option<ReplyFrame>) -> Result<SkillsLocalResult, SkillsRequestError> {
    match reply {
        Some(ReplyFrame::Ok(OkReply {
            v: CONTRACT_VERSION,
            result: ReplyResult::SkillsLocal(result),
            ..
        })) => Ok(result),
        Some(ReplyFrame::Err(ErrReply {
            v: CONTRACT_VERSION,
            error,
            ..
        })) => Err(SkillsRequestError::Remote(error)),
        Some(_) => Err(SkillsRequestError::UnexpectedReply),
        None => Err(SkillsRequestError::CleanupUnconfirmed),
    }
}

#[derive(Clone, Copy)]
enum CancelReason {
    Cancelled,
    Deadline,
}

struct InFlight {
    scope: SkillsScope,
    cancellation: watch::Sender<bool>,
    cancel_requests: Vec<Uuid>,
}

pub(crate) type CorrelatedReply = (Uuid, ReplyFrame);

/// One receiver and request ID namespace per authenticated socket. Effects run
/// independently of socket I/O and drain before reconnect or graceful shutdown.
pub(crate) struct Connection {
    machine_id: Uuid,
    agents: Arc<NodeAgents>,
    effect: Arc<dyn SkillsEffect>,
    active: HashMap<Uuid, InFlight>,
    tasks: JoinSet<CorrelatedReply>,
}

impl Connection {
    pub(crate) fn new(
        machine_id: Uuid,
        agents: Arc<NodeAgents>,
        effect: Arc<dyn SkillsEffect>,
    ) -> Self {
        Self {
            machine_id,
            agents,
            effect,
            active: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    pub(crate) fn handle(&mut self, command: &str, text: &str, id: Uuid) -> Option<ReplyFrame> {
        match command {
            LOCAL => match serde_json::from_str(text) {
                Ok(frame) => self.admit(frame),
                Err(_) => Some(invalid(id)),
            },
            CANCEL => match serde_json::from_str(text) {
                Ok(frame) => self.cancel(frame),
                Err(_) => Some(invalid(id)),
            },
            _ => Some(invalid(id)),
        }
    }

    fn admit(&mut self, frame: SkillsLocalCommand) -> Option<ReplyFrame> {
        let id = frame.request_id;
        let payload = frame.payload;
        if self.machine_id != payload.scope.machine_id {
            return Some(wrong_scope(id));
        }
        if !operation_is_relative(&payload.operation) {
            return Some(invalid(id));
        }
        let deadline = match remaining_time(&payload) {
            Some(remaining) => Instant::now() + remaining,
            None => return Some(cancelled(id, CancelReason::Deadline, Stage::None)),
        };
        let (cancellation, cancelled) = watch::channel(false);
        self.active.insert(
            id,
            InFlight {
                scope: payload.scope.clone(),
                cancellation: cancellation.clone(),
                cancel_requests: Vec::new(),
            },
        );
        let agents = self.agents.clone();
        let effect = self.effect.clone();
        self.tasks.spawn(async move {
            let reply = execute(
                id,
                payload,
                deadline,
                agents,
                effect,
                cancellation,
                cancelled,
            )
            .await;
            (id, reply)
        });
        None
    }

    fn cancel(&mut self, frame: SkillsCancelCommand) -> Option<ReplyFrame> {
        let id = frame.request_id;
        if self.machine_id != frame.payload.scope.machine_id {
            return Some(wrong_scope(id));
        }
        let Some(active) = self.active.get_mut(&frame.payload.original_request_id) else {
            return Some(cancel_ack(id));
        };
        if active.scope != frame.payload.scope {
            return Some(wrong_scope(id));
        }
        active.cancel_requests.push(id);
        active.cancellation.send_replace(true);
        None
    }

    async fn completed(&mut self) -> Option<Vec<CorrelatedReply>> {
        let Some(completion) = self.tasks.join_next().await else {
            return pending().await;
        };
        // A panicking adapter cannot certify its effect or teardown. Close the
        // channel so the caller observes unconfirmed cleanup.
        let (id, reply) = completion.ok()?;
        let mut replies = vec![(id, reply)];
        if let Some(active) = self.active.remove(&id) {
            replies.extend(
                active
                    .cancel_requests
                    .into_iter()
                    .map(|id| (id, cancel_ack(id))),
            );
        }
        Some(replies)
    }

    pub(crate) async fn drain(&mut self) {
        for active in self.active.values() {
            active.cancellation.send_replace(true);
        }
        while self.tasks.join_next().await.is_some() {}
        self.active.clear();
    }
}

pub(crate) async fn next_replies(
    connection: Option<&mut Connection>,
) -> Option<Vec<CorrelatedReply>> {
    match connection {
        Some(connection) => connection.completed().await,
        None => pending().await,
    }
}

pub(crate) fn unavailable(id: Uuid) -> ReplyFrame {
    error(
        id,
        "unavailable",
        "local Skills effects are unavailable",
        Stage::None,
    )
}

pub(crate) fn oversized(id: Uuid) -> ReplyFrame {
    error(
        id,
        "payload_too_large",
        "Skills command exceeds the node frame budget",
        Stage::None,
    )
}

async fn execute(
    id: Uuid,
    payload: SkillsLocalPayload,
    deadline: Instant,
    agents: Arc<NodeAgents>,
    effect: Arc<dyn SkillsEffect>,
    cancellation: watch::Sender<bool>,
    mut cancel: watch::Receiver<bool>,
) -> ReplyFrame {
    let selection = tokio::select! {
        biased;
        _ = cancel.wait_for(|value| *value) => return cancelled(id, CancelReason::Cancelled, Stage::None),
        _ = sleep_until(deadline) => return cancelled(id, CancelReason::Deadline, Stage::None),
        selection = resolve_checkout(agents, payload.scope) => selection,
    };
    let Some(selection) = selection else {
        return wrong_scope(id);
    };
    if *cancel.borrow() {
        return cancelled(id, CancelReason::Cancelled, Stage::None);
    }
    if Instant::now() >= deadline {
        return cancelled(id, CancelReason::Deadline, Stage::None);
    }
    let effect_result = effect.execute(selection, payload.operation, cancel.clone());
    tokio::pin!(effect_result);
    let reason = tokio::select! {
        biased;
        _ = cancel.wait_for(|value| *value) => CancelReason::Cancelled,
        _ = sleep_until(deadline) => CancelReason::Deadline,
        result = &mut effect_result => return effect_reply(id, result),
    };
    cancellation.send_replace(true);
    let _ = effect_result.await;
    cancelled(id, reason, Stage::Partial)
}

async fn resolve_checkout(agents: Arc<NodeAgents>, scope: SkillsScope) -> Option<SelectedCheckout> {
    let root = agents
        .registered
        .lock()
        .await
        .iter()
        .find(|root| {
            CheckoutId::for_checkout(scope.project_id, root).as_ref() == Some(&scope.checkout_id)
        })
        .cloned()?;
    let home = agents.home.clone();
    tokio::task::spawn_blocking(move || {
        let (found_root, found_project) = super::agents::checkouts::checkout_at(&home, &root)?;
        (found_root == root && found_project.parse::<Uuid>().ok()? == scope.project_id).then_some(
            SelectedCheckout {
                project_id: scope.project_id,
                root,
            },
        )
    })
    .await
    .ok()
    .flatten()
}

fn effect_reply(id: Uuid, result: Result<SkillsLocalResult, SkillsEffectFailure>) -> ReplyFrame {
    let result = match result {
        Ok(result) => result,
        Err(failure) => return failure.reply(id),
    };
    let valid = match &result {
        SkillsLocalResult::Snapshot { files } => {
            files.iter().all(|file| relative(&file.relative_path))
                && files
                    .windows(2)
                    .all(|pair| pair[0].relative_path < pair[1].relative_path)
        }
        SkillsLocalResult::Scaffolded { relative_path } => relative(relative_path),
        SkillsLocalResult::Written => true,
    };
    if !valid {
        return SkillsEffectFailure::InvalidInput.reply(id);
    }
    let frame = ok(id, ReplyResult::SkillsLocal(result));
    if encoded_fits(&frame) {
        frame
    } else {
        error(
            id,
            "payload_too_large",
            "Skills result exceeds the node frame budget",
            Stage::Partial,
        )
    }
}

fn remaining_time(payload: &SkillsLocalPayload) -> Option<Duration> {
    let remaining = payload
        .deadline_unix_ms
        .checked_sub(unix_ms()?)?
        .min(payload.max_run_ms);
    (remaining > 0).then_some(Duration::from_millis(remaining))
}

fn unix_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn operation_is_relative(operation: &SkillsOperation) -> bool {
    match operation {
        SkillsOperation::ReadSnapshot { relative_root } => {
            relative_root == "." || relative(relative_root)
        }
        SkillsOperation::Scaffold {
            relative_base,
            name,
            ..
        } => {
            (relative_base == "." || relative(relative_base))
                && relative(name)
                && !name.contains('/')
        }
        SkillsOperation::WriteDocument { relative_path, .. } => relative(relative_path),
    }
}

fn relative(path: &str) -> bool {
    !path.contains(['\\', '\0']) && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn cancel_ack(id: Uuid) -> ReplyFrame {
    ok(id, ReplyResult::SkillsCancel(SkillsCancelResult::Cancelled))
}

fn cancelled(id: Uuid, reason: CancelReason, stage: Stage) -> ReplyFrame {
    match reason {
        CancelReason::Cancelled => error(id, "cancelled", "Skills command was cancelled", stage),
        CancelReason::Deadline => error(id, "timeout", "Skills command deadline elapsed", stage),
    }
}

fn wrong_scope(id: Uuid) -> ReplyFrame {
    error(
        id,
        "scope_mismatch",
        "Skills command selection is unavailable",
        Stage::None,
    )
}

fn invalid(id: Uuid) -> ReplyFrame {
    error(
        id,
        "invalid_payload",
        "invalid Skills command payload",
        Stage::None,
    )
}

fn ok(id: Uuid, result: ReplyResult) -> ReplyFrame {
    ReplyFrame::Ok(OkReply {
        frame_type: ReplyTag,
        v: CONTRACT_VERSION,
        request_id: id.to_string(),
        ok: TrueFlag,
        result,
    })
}

fn error(id: Uuid, code: &str, message: &str, stage: Stage) -> ReplyFrame {
    ReplyFrame::Err(ErrReply {
        frame_type: ReplyTag,
        v: CONTRACT_VERSION,
        request_id: id.to_string(),
        ok: FalseFlag,
        error: ErrorBody {
            code: code.to_owned(),
            message: message.to_owned(),
            stage: Some(stage),
        },
    })
}
