//! Lifetime machine slots fence channel publication and bookkeeping.
use crate::node_commands::{
    CONTRACT_VERSION, CommandFrame, ErrReply, ErrorBody, FalseFlag, MergeCommand, OkReply,
    ReplyFrame, ReplyResult, ReplyTag, Stage, skills::encoded_fits,
};
use crate::nodes::release_frames::Refusal;
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

pub mod release_target_cache;

#[cfg(test)]
mod tests;

pub struct OutboundCommand {
    pub frame: CommandFrame,
    pub reply: oneshot::Sender<ReplyFrame>,
}

struct PendingReply {
    sender: oneshot::Sender<ReplyFrame>,
    checkout_read: bool,
}

// None inside the map reserves a request before its send or after its reply has
// been resolved. The guard releases the ID when request() exits. The outer None
// fences a closed connection, including senders cloned before a replacement.
type Pending = Arc<Mutex<Option<HashMap<Uuid, Option<PendingReply>>>>>;

#[derive(Clone)]
pub struct CommandSender {
    sender: mpsc::Sender<OutboundCommand>,
    pending: Pending,
    skills_machine: Option<Uuid>,
}

pub struct CommandReceiver {
    receiver: mpsc::Receiver<OutboundCommand>,
    pending: Pending,
}

struct PendingGuard {
    id: Uuid,
    pending: Pending,
}

pub(crate) enum FencedRequestError {
    NotQueued,
    QueueTimedOut,
    AuthorityLost,
    ReplyLost,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Some(entries) = self
            .pending
            .lock()
            .expect("pending mutex poisoned")
            .as_mut()
        {
            entries.remove(&self.id);
        }
    }
}

impl CommandSender {
    pub(crate) fn admits_skills(&self, machine: Uuid) -> bool {
        self.skills_machine == Some(machine)
    }

    pub async fn request(&self, id: Uuid, frame: CommandFrame) -> Option<ReplyFrame> {
        let skills_scope = match &frame {
            CommandFrame::SkillsLocal(frame) => Some((frame.request_id, &frame.payload.scope)),
            CommandFrame::SkillsCancel(frame) => Some((frame.request_id, &frame.payload.scope)),
            _ => None,
        };
        if skills_scope.is_some_and(|(request, scope)| {
            request != id || !self.admits_skills(scope.machine_id) || !encoded_fits(&frame)
        }) {
            return None;
        }
        if let CommandFrame::Read(read) = &frame
            && (read.request_id.parse::<Uuid>().ok() != Some(id)
                || read.v != CONTRACT_VERSION
                || !encoded_fits(&frame))
        {
            return None;
        }
        let _guard = self.reserve_request(id)?;
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(OutboundCommand { frame, reply })
            .await
            .ok()?;
        receiver.await.ok()
    }

    /// Wait for queue capacity without holding the fence, then check and enqueue atomically.
    pub(crate) async fn request_merge(
        &self,
        id: Uuid,
        frame: MergeCommand,
        pool: &Pool,
        fence: &FenceCapture,
        deadline: Instant,
    ) -> Result<ReplyFrame, FencedRequestError> {
        let _guard = self
            .reserve_request(id)
            .ok_or(FencedRequestError::NotQueued)?;
        let permit = timeout_at(deadline, self.sender.reserve()).await;
        let (reply, receiver) = oneshot::channel();
        fence
            .with_current_binding(pool, || -> Result<(), FencedRequestError> {
                let permit = permit
                    .map_err(|_| FencedRequestError::QueueTimedOut)?
                    .map_err(|_| FencedRequestError::NotQueued)?;
                permit.send(OutboundCommand {
                    frame: CommandFrame::Merge(frame),
                    reply,
                });
                Ok(())
            })
            .map_err(|_| FencedRequestError::AuthorityLost)??;
        timeout_at(deadline, receiver)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(FencedRequestError::ReplyLost)
    }

    fn reserve_request(&self, id: Uuid) -> Option<PendingGuard> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self
            .pending
            .lock()
            .expect("pending mutex poisoned")
            .as_mut()?
            .entry(id)
        {
            entry.insert(None);
        } else {
            return None;
        }
        Some(PendingGuard {
            id,
            pending: self.pending.clone(),
        })
    }

    fn close(&self) {
        // Dropping the senders wakes every HTTP waiter as channel_closed.
        self.pending.lock().expect("pending mutex poisoned").take();
    }
}

impl CommandReceiver {
    pub async fn recv(&mut self) -> Option<CommandFrame> {
        loop {
            let command = self.receiver.recv().await?;
            let id = match &command.frame {
                CommandFrame::Spawn(frame) => frame.request_id.parse(),
                CommandFrame::Cancel(frame) => frame.request_id.parse(),
                CommandFrame::StopExact(frame) => frame.request_id.parse(),
                CommandFrame::Write(frame) => frame.request_id.parse(),
                CommandFrame::Merge(frame) => frame.request_id.parse(),
                CommandFrame::Remove(frame) => frame.request_id.parse(),
                CommandFrame::Status(frame) => frame.request_id.parse(),
                CommandFrame::Read(frame) => frame.request_id.parse(),
                CommandFrame::SkillsLocal(frame) => Ok(frame.request_id),
                CommandFrame::SkillsCancel(frame) => Ok(frame.request_id),
                CommandFrame::WorkspaceBind(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptRead(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptWindow(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptSearch(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptStatus(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptRestore(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptCompactBoundary(frame) => Ok(frame.request_id),
                CommandFrame::TranscriptProcess(frame) => Ok(frame.request_id),
            };
            let Ok(id) = id else {
                continue;
            };
            let mut pending = self.pending.lock().expect("pending mutex poisoned");
            let Some(entry) = pending.as_mut().and_then(|entries| entries.get_mut(&id)) else {
                continue;
            };
            if command.reply.is_closed() {
                continue;
            }
            *entry = Some(PendingReply {
                sender: command.reply,
                checkout_read: matches!(&command.frame, CommandFrame::Read(_)),
            });
            return Some(command.frame);
        }
    }

    pub fn resolve(&self, reply: ReplyFrame) {
        let id = match &reply {
            ReplyFrame::Ok(frame) => &frame.request_id,
            ReplyFrame::Err(frame) => &frame.request_id,
        };
        let sender = id.parse::<Uuid>().ok().and_then(|id| {
            self.pending
                .lock()
                .expect("pending mutex poisoned")
                .as_mut()?
                .get_mut(&id)
                .and_then(Option::take)
        });
        match sender {
            Some(pending) => {
                let reply = if pending.checkout_read {
                    validate_checkout_reply(reply)
                } else {
                    reply
                };
                let _ = pending.sender.send(reply);
            }
            None => tracing::warn!(
                target: "gobby.nodes.registry",
                "dropping node reply without a pending request: {id}"
            ),
        }
    }
}

fn validate_checkout_reply(reply: ReplyFrame) -> ReplyFrame {
    let request_id = match &reply {
        ReplyFrame::Ok(OkReply {
            v: CONTRACT_VERSION,
            result: ReplyResult::CheckoutRead(_),
            ..
        })
        | ReplyFrame::Err(ErrReply {
            v: CONTRACT_VERSION,
            error:
                ErrorBody {
                    stage: Some(Stage::None),
                    ..
                },
            ..
        }) => return reply,
        ReplyFrame::Ok(frame) => &frame.request_id,
        ReplyFrame::Err(frame) => &frame.request_id,
    };
    ReplyFrame::Err(ErrReply {
        frame_type: ReplyTag,
        v: CONTRACT_VERSION,
        request_id: request_id.clone(),
        ok: FalseFlag,
        error: ErrorBody {
            code: "invalid_reply".into(),
            message: "Invalid checkout read reply".into(),
            stage: Some(Stage::None),
        },
    })
}

impl Drop for CommandReceiver {
    fn drop(&mut self) {
        self.pending.lock().expect("pending mutex poisoned").take();
    }
}

#[derive(Default)]
pub struct Registry {
    slots: Mutex<HashMap<Uuid, Slot>>,
    release_target_cache: release_target_cache::ReleaseTargetCache,
}

/// The last contract refusal for a machine awaiting an admitted channel.
#[derive(Clone, Debug)]
pub struct MachineRefusal {
    pub refusal: Refusal,
    pub node_version: String,
    pub at: DateTime<Utc>,
}

/// Connection and refusal state captured under the same registry lock.
#[derive(Debug, Default)]
pub struct MachineReadiness {
    pub connected: bool,
    pub refusal: Option<MachineRefusal>,
}

#[derive(Default)]
struct Slot {
    current: Option<ChannelHandle>,
    gate: Arc<AsyncMutex<()>>,
    refusal: Option<MachineRefusal>,
}

impl Slot {
    fn is_live(&self) -> bool {
        self.current.as_ref().is_some_and(|entry| entry.live)
    }
}

struct ChannelHandle {
    connection_id: Uuid,
    close: oneshot::Sender<(u16, &'static str)>,
    live: bool,
    commands: CommandSender,
}

#[derive(Debug)]
pub enum PersistOutcome<T> {
    Written(T),
    Skipped,
}

impl Registry {
    /// The release target cache shared by this hub's channel and machine views.
    pub fn release_target_cache(&self) -> &release_target_cache::ReleaseTargetCache {
        &self.release_target_cache
    }

    pub fn register(
        &self,
        machine: Uuid,
    ) -> (
        Uuid,
        oneshot::Receiver<(u16, &'static str)>,
        CommandReceiver,
    ) {
        self.register_with_capabilities(machine, false)
    }

    pub(crate) fn register_with_capabilities(
        &self,
        machine: Uuid,
        skills_local: bool,
    ) -> (
        Uuid,
        oneshot::Receiver<(u16, &'static str)>,
        CommandReceiver,
    ) {
        let connection_id = Uuid::new_v4();
        let (close, receiver) = oneshot::channel();
        let (sender, commands) = mpsc::channel(64);
        let pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let mut slots = self.slots.lock().expect("registry mutex poisoned");
        let old = slots
            .entry(machine)
            .or_default()
            .current
            .replace(ChannelHandle {
                connection_id,
                close,
                live: false,
                commands: CommandSender {
                    sender,
                    pending: pending.clone(),
                    skills_machine: skills_local.then_some(machine),
                },
            });
        if let Some(old) = old {
            // Publish replacement and its signal under the same lock.
            old.commands.close();
            let _ = old.close.send((4409, "replaced"));
        }
        (
            connection_id,
            receiver,
            CommandReceiver {
                receiver: commands,
                pending,
            },
        )
    }
    pub fn remove(&self, machine: Uuid, connection: Uuid) {
        let mut slots = self.slots.lock().expect("registry mutex poisoned");
        if let Some(slot) = slots.get_mut(&machine)
            && slot
                .current
                .as_ref()
                .is_some_and(|entry| entry.connection_id == connection)
        {
            if let Some(current) = &slot.current {
                current.commands.close();
            }
            slot.current = None;
        }
    }
    pub fn mark_live(&self, machine: Uuid, connection: Uuid) -> bool {
        let mut slots = self.slots.lock().expect("registry mutex poisoned");
        if let Some(slot) = slots.get_mut(&machine)
            && let Some(entry) = slot.current.as_mut()
            && entry.connection_id == connection
        {
            entry.live = true;
            slot.refusal = None;
            return true;
        }
        false
    }

    /// Remember an authenticated rejected hello while the machine is disconnected.
    pub fn record_refusal(
        &self,
        machine: Uuid,
        refusal: Refusal,
        node_version: String,
        at: DateTime<Utc>,
    ) {
        let mut slots = self.slots.lock().expect("registry mutex poisoned");
        let slot = slots.entry(machine).or_default();
        if !slot.is_live() {
            slot.refusal = Some(MachineRefusal {
                refusal,
                node_version,
                at,
            });
        }
    }

    /// Read the connection and refusal state for a single machine consistently.
    pub fn readiness(&self, machine: Uuid) -> MachineReadiness {
        let slots = self.slots.lock().expect("registry mutex poisoned");
        slots
            .get(&machine)
            .map_or_else(MachineReadiness::default, |slot| MachineReadiness {
                connected: slot.is_live(),
                refusal: slot.refusal.clone(),
            })
    }

    pub fn is_connected(&self, machine: Uuid) -> bool {
        self.slots
            .lock()
            .expect("registry mutex poisoned")
            .get(&machine)
            .is_some_and(Slot::is_live)
    }
    pub fn command_sender(&self, machine: Uuid) -> Option<CommandSender> {
        self.slots
            .lock()
            .expect("registry mutex poisoned")
            .get(&machine)?
            .current
            .as_ref()
            .filter(|entry| entry.live)
            .map(|entry| entry.commands.clone())
    }
    pub fn connected_ids(&self) -> Vec<Uuid> {
        self.slots
            .lock()
            .expect("registry mutex poisoned")
            .iter()
            .filter_map(|(id, slot)| {
                slot.current
                    .as_ref()
                    .filter(|entry| entry.live)
                    .map(|_| *id)
            })
            .collect()
    }
    pub fn connection_id(&self, machine: Uuid) -> Option<Uuid> {
        self.slots
            .lock()
            .expect("registry mutex poisoned")
            .get(&machine)
            .and_then(|slot| slot.current.as_ref())
            .map(|entry| entry.connection_id)
    }
    pub async fn persist<F: Future>(
        &self,
        machine: Uuid,
        connection: Uuid,
        write: F,
    ) -> PersistOutcome<F::Output> {
        let gate = self
            .slots
            .lock()
            .expect("registry mutex poisoned")
            .get(&machine)
            .map(|slot| slot.gate.clone());
        let Some(gate) = gate else {
            return PersistOutcome::Skipped;
        };
        let _guard = gate.lock().await;
        if self.connection_id(machine) != Some(connection) {
            return PersistOutcome::Skipped;
        }
        PersistOutcome::Written(write.await)
    }
}
