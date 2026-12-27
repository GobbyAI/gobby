//! Chat replies to inbound messages: Python's `CommunicationsResponder`
//! (`src/gobby/communications/responder.py`). Nothing registers it yet.
//!
//! The core serves every channel type. It applies the channel's access policy, runs commands at
//! once, and queues ordinary messages as turns, one at a time per conversation.
//!
//! An answer to a decision is owed exactly one turn. The answers to run come only from the
//! ledger's own list of pending answers: a message that carries an answer starts a pass over that
//! list and is never claimed by its own id.
//!
//! Two differences from Python. The epoch that marks a claim names the lease as well as the
//! daemon, so an answer started under a lost lease becomes in doubt when the next lease starts.
//! And the access policy is read again when a queued turn starts.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{join, join_all};
use gobby_core::casefold::casefold;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use serde_json::{Map, Value};
use tokio::sync::{Notify, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::adapter::InboundMessage;
use crate::answer_ledger::{AnswerTurns, TurnOutcome};
use crate::inbound_access::{allowed_senders, evaluate_group_message, is_operator_dm};
use crate::model::{ChannelConfig, CommsMessage};
use crate::store::StoreError;
use crate::telegram_decisions::{DecisionError, Responder};
use crate::telegram_formatting::{py_isspace, py_strip};

/// Turns one conversation may have running and waiting together.
pub const MAX_PENDING_TURNS: usize = 8;

/// The reply to a message that finds its conversation full.
pub const BUSY_RESPONSE: &str =
    "This conversation is busy. Try again after a pending response finishes.";

/// Waits between attempts to deliver an owed answer or show its status; the last one repeats.
pub const RETRY_DELAYS: [Duration; 7] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(32),
    Duration::from_secs(60),
];

/// How long a stop waits for the statuses of the answers it interrupted.
pub const STATUS_GRACE: Duration = Duration::from_secs(5);

/// How long the end of a lease waits for its turns to stop. One that takes longer can still
/// neither reply nor record its outcome.
pub const STOP_LIMIT: Duration = Duration::from_secs(2);

/// One admitted message, as a backend receives it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResponderContext {
    pub channel: ChannelConfig,
    pub message: CommsMessage,
    pub conversation_id: String,
    pub sender_id: String,
    pub is_group: bool,
    /// The channel's responder settings, overridden by those of the message's group.
    pub responder_config: Map<String, Value>,
}

/// A turn or command that failed. The cause stays with the backend, which logs it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the chat backend failed")]
pub struct BackendError;

/// The text to send back, if any.
pub type BackendReply<'a> = BoxFut<'a, Result<Option<String>, BackendError>>;

/// The chat behind the responder.
pub trait ResponderBackend: Send + Sync {
    /// Runs one agent turn. Dropping the future stops it.
    fn run_turn(&self, context: ResponderContext) -> BackendReply<'_>;
    fn new_session(&self, context: ResponderContext) -> BackendReply<'_>;
    fn reset_session(&self, context: ResponderContext) -> BackendReply<'_>;
    fn stop_turn(&self, context: ResponderContext) -> BackendReply<'_>;
    fn status(&self, context: ResponderContext) -> BackendReply<'_>;
    fn help(&self, context: ResponderContext) -> BackendReply<'_>;
}

/// A platform call that failed. The cause stays with the sender, which logs it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the platform call failed")]
pub struct PlatformError;

/// The channels a responder answers on.
pub trait ResponderComms: Send + Sync {
    /// The channel as it is configured now.
    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>>;

    /// Sends `content` to a conversation of the named channel.
    fn send<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Sets the bot's reaction on a message, or clears it.
    fn set_reaction<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        platform_message_id: &'a str,
        reaction: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Shows an answer's stored status on its decision message, and records it as shown.
    fn show_status<'a>(&'a self, answer: &'a CommsMessage)
    -> BoxFut<'a, Result<(), DecisionError>>;
}

/// Admits, routes and queues inbound messages, and delivers what their turns reply.
pub struct CommunicationsResponder(Arc<Inner>);

struct Inner {
    comms: Arc<dyn ResponderComms>,
    backend: Arc<dyn ResponderBackend>,
    answers: Arc<dyn AnswerTurns>,
    pool: Arc<Pool>,
    daemon_epoch: Uuid,
    state: Mutex<State>,
    /// Signalled when a conversation empties and when an answer leaves `State::owed`.
    changed: Notify,
}

#[derive(Default)]
struct State {
    stopped: bool,
    lease: Option<Lease>,
    /// Whether the sweep of `lease` succeeded. Until then no answer is listed or claimed.
    swept: bool,
    conversations: HashMap<ConversationKey, Conversation>,
    next_worker: u64,
    /// The answers queued or running, with the attempt this responder claimed, if it did.
    owed: HashMap<Uuid, Option<i64>>,
    retries: HashMap<Retry, JoinHandle<()>>,
    commands: JoinSet<()>,
}

type ConversationKey = (Uuid, String);

#[derive(Clone)]
struct Lease {
    capture: FenceCapture,
    /// Marks the claims made under this lease.
    epoch: String,
}

/// One conversation's queue. It exists while its worker task does.
struct Conversation {
    worker: u64,
    task: JoinHandle<()>,
    queue: VecDeque<Turn>,
    running: bool,
}

struct Turn {
    message: CommsMessage,
    owner: Owner,
}

/// What a queued turn runs under.
#[derive(Clone)]
enum Owner {
    /// An ordinary message: the pool's binding when it arrived.
    Chat(FenceCapture),
    Answer(Lease),
}

impl Owner {
    fn capture(&self) -> &FenceCapture {
        match self {
            Self::Chat(capture) => capture,
            Self::Answer(lease) => &lease.capture,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Queued {
    Accepted,
    Full,
    /// The responder stopped, or the turn's lease is over.
    Refused,
}

/// Work that failed and is tried again; one task for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Retry {
    Recovery,
    Answer(Uuid),
    Status(Uuid),
}

#[derive(Debug, thiserror::Error)]
enum TurnError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Platform(#[from] PlatformError),
    #[error("the lease ended before the reply")]
    LeaseLost,
    #[error("it panicked")]
    Panicked,
}

impl State {
    fn holds(&self, lease: &Lease) -> bool {
        !self.stopped
            && self
                .lease
                .as_ref()
                .is_some_and(|held| held.capture.same_authority(&lease.capture))
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The message as a turn or command of its channel, if the channel's policy admits it now.
    async fn admit(&self, message: &CommsMessage) -> Result<Option<ResponderContext>, StoreError> {
        let channel = self.comms.channel(message.channel_id).await?;
        Ok(channel.and_then(|channel| admitted(channel, message)))
    }

    async fn reply(
        &self,
        context: &ResponderContext,
        reply: Option<String>,
    ) -> Result<(), PlatformError> {
        let Some(reply) = reply.filter(|reply| !py_strip(reply).is_empty()) else {
            return Ok(());
        };
        self.comms
            .send(
                &context.channel.name,
                &context.conversation_id,
                context.message.session_id,
                &reply,
            )
            .await
    }

    /// Sends what `act` answers, unless the lease it began under is over by then.
    async fn respond<'a>(
        &'a self,
        capture: &FenceCapture,
        context: &ResponderContext,
        act: impl FnOnce(&'a dyn ResponderBackend, ResponderContext) -> BackendReply<'a>,
    ) -> Result<(), TurnError> {
        let work = async {
            let reply = act(self.backend.as_ref(), context.clone()).await?;
            if !capture.is_current() {
                return Err(TurnError::LeaseLost);
            }
            Ok(self.reply(context, reply).await?)
        };
        // Nothing of `work` is used after a panic.
        let result = AssertUnwindSafe(work).catch_unwind().await;
        result.unwrap_or(Err(TurnError::Panicked))
    }

    /// Runs a command at once, as a task that ends with the lease, and waits for it.
    async fn command(
        self: &Arc<Self>,
        capture: FenceCapture,
        command: Command,
        context: ResponderContext,
    ) {
        let (running, ended) = oneshot::channel::<()>();
        {
            let mut state = self.state();
            if state.stopped || !capture.is_current() {
                return;
            }
            let inner = Arc::clone(self);
            let work = capture.clone().scope(async move {
                let _running = running;
                inner.run_command(&capture, command, context).await;
            });
            while state.commands.try_join_next().is_some() {}
            state.commands.spawn(work);
        }
        // Nothing is ever sent: the channel closes when the task ends or is stopped.
        let _ = ended.await;
    }

    async fn run_command(
        &self,
        capture: &FenceCapture,
        command: Command,
        context: ResponderContext,
    ) {
        let act = match command {
            Command::New => ResponderBackend::new_session,
            Command::Reset => ResponderBackend::reset_session,
            Command::Stop => ResponderBackend::stop_turn,
            Command::Status => ResponderBackend::status,
            Command::Help => ResponderBackend::help,
        };
        if let Err(error) = self.respond(capture, &context, act).await {
            let id = context.message.id;
            tracing::warn!(message = %id, ?command, %error, "a chat command failed");
        }
    }

    // ---- the queue -----------------------------------------------------------------------------

    fn enqueue(self: &Arc<Self>, key: ConversationKey, turn: Turn) -> Queued {
        let mut state = self.state();
        if state.stopped || !turn.owner.capture().is_current() {
            return Queued::Refused;
        }
        let answer = match &turn.owner {
            Owner::Chat(_) => None,
            Owner::Answer(lease) if !state.holds(lease) => return Queued::Refused,
            Owner::Answer(_) if state.owed.contains_key(&turn.message.id) => {
                return Queued::Accepted;
            }
            Owner::Answer(_) => Some(turn.message.id),
        };
        if let Some(conversation) = state.conversations.get_mut(&key) {
            if conversation.queue.len() + usize::from(conversation.running) >= MAX_PENDING_TURNS {
                return Queued::Full;
            }
            conversation.queue.push_back(turn);
        } else {
            let worker = state.next_worker;
            state.next_worker += 1;
            let task = tokio::spawn(Arc::clone(self).work(key.clone(), worker));
            let conversation = Conversation {
                worker,
                task,
                queue: VecDeque::from([turn]),
                running: false,
            };
            state.conversations.insert(key, conversation);
        }
        if let Some(id) = answer {
            state.owed.insert(id, None);
        }
        Queued::Accepted
    }

    async fn work(self: Arc<Self>, key: ConversationKey, worker: u64) {
        while let Some(turn) = self.next(&key, worker) {
            let capture = turn.owner.capture().clone();
            capture.scope(self.run(turn)).await;
        }
    }

    /// The worker's next turn. With none left, the conversation and its worker end together.
    fn next(&self, key: &ConversationKey, worker: u64) -> Option<Turn> {
        let mut state = self.state();
        let conversation = state
            .conversations
            .get_mut(key)
            .filter(|conversation| conversation.worker == worker)?;
        let turn = conversation.queue.pop_front();
        conversation.running = turn.is_some();
        if turn.is_none() {
            state.conversations.remove(key);
            drop(state);
            self.changed.notify_waiters();
        }
        turn
    }

    async fn run(self: &Arc<Self>, turn: Turn) {
        let id = turn.message.id;
        match turn.owner {
            Owner::Answer(lease) => {
                self.run_answer(&lease, turn.message).await;
                self.state().owed.remove(&id);
                self.changed.notify_waiters();
            }
            Owner::Chat(capture) => match self.admit(&turn.message).await {
                Ok(Some(context)) if capture.is_current() => {
                    if let Err(error) = self.run_turn(&capture, context).await {
                        tracing::warn!(message = %id, %error, "a chat turn failed");
                    }
                }
                Ok(_) => tracing::info!(message = %id, "a queued message is no longer admitted"),
                Err(error) => {
                    tracing::warn!(message = %id, %error, "could not read a message's channel");
                }
            },
        }
    }

    async fn run_turn(
        &self,
        capture: &FenceCapture,
        context: ResponderContext,
    ) -> Result<(), TurnError> {
        let reaction = context
            .responder_config
            .get("ack_reaction")
            .and_then(Value::as_str)
            .map(py_strip)
            .filter(|reaction| !reaction.is_empty());
        let marked = match reaction {
            Some(reaction) => self.react(&context, Some(reaction)).await,
            None => false,
        };
        let act = ResponderBackend::run_turn;
        let result = self.respond(capture, &context, act).await;
        if marked {
            self.react(&context, None).await;
        }
        result
    }

    /// Whether the platform took the reaction.
    async fn react(&self, context: &ResponderContext, reaction: Option<&str>) -> bool {
        let Some(platform_id) = context.message.platform_message_id.as_deref() else {
            return false;
        };
        self.comms
            .set_reaction(
                &context.channel.name,
                &context.conversation_id,
                platform_id,
                reaction,
            )
            .await
            .inspect_err(|error| {
                tracing::debug!(message = %context.message.id, %error, "could not set a reaction");
            })
            .is_ok()
    }

    // ---- answers to decisions ------------------------------------------------------------------

    /// Runs an answer's one turn, if this responder wins its claim.
    async fn run_answer(self: &Arc<Self>, lease: &Lease, message: CommsMessage) {
        let (id, attempt) = (message.id, message.answer_attempt());
        let mut context = match self.admit(&message).await {
            Ok(Some(context)) => context,
            Ok(None) => return self.block(lease, &message).await,
            Err(error) => {
                tracing::warn!(answer = %id, %error, "could not read an answer's channel");
                return self.retry(lease, Retry::Answer(id));
            }
        };
        match self.answers.claim_answer(id, attempt, &lease.epoch).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(answer = %id, attempt, %error, "could not claim an answer");
                return self.retry(lease, Retry::Answer(id));
            }
        }
        match self.state().owed.get_mut(&id) {
            Some(claimed) => *claimed = Some(attempt),
            // The turns were just stopped.
            None => return,
        }
        // The lease may have changed since the claim. The next sweep then puts it in doubt.
        if !lease.capture.is_current() {
            return;
        }
        if attempt > 1 {
            context.message.content = format!(
                "[Retry of a Telegram decision answer, attempt {attempt}. An earlier attempt may \
                 have partly run; check what already happened before repeating actions.]\n{}",
                message.content
            );
        }
        let outcome = match self.run_turn(&lease.capture, context).await {
            Ok(()) => TurnOutcome::Delivered,
            Err(error) => {
                tracing::warn!(
                    answer = %id, attempt, %error, "an answer's turn failed; it may have partly acted"
                );
                TurnOutcome::Failed
            }
        };
        if let Some(settled) = self.settle(id, attempt, outcome).await {
            self.show(lease, &settled).await;
        }
    }

    async fn settle(&self, id: Uuid, attempt: i64, outcome: TurnOutcome) -> Option<CommsMessage> {
        self.answers
            .settle_answer(id, attempt, outcome)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(answer = %id, attempt, %error, "could not record how an answer ended");
                None
            })
    }

    async fn block(self: &Arc<Self>, lease: &Lease, message: &CommsMessage) {
        let (id, attempt) = (message.id, message.answer_attempt());
        match self.answers.block_answer(id, attempt).await {
            Ok(Some(blocked)) => {
                tracing::warn!(answer = %id, attempt, "the channel's policy blocked an answer");
                self.show(lease, &blocked).await;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(answer = %id, attempt, %error, "could not block an answer");
                self.retry(lease, Retry::Answer(id));
            }
        }
    }

    /// Queues an answer that the ledger listed as pending, or blocks it.
    async fn route(self: &Arc<Self>, lease: &Lease, message: CommsMessage) {
        let id = message.id;
        let context = match self.admit(&message).await {
            Ok(Some(context)) => context,
            Ok(None) => return self.block(lease, &message).await,
            Err(error) => {
                tracing::warn!(answer = %id, %error, "could not read an answer's channel");
                return self.retry(lease, Retry::Answer(id));
            }
        };
        let turn = Turn {
            message,
            owner: Owner::Answer(lease.clone()),
        };
        let key = (context.channel.id, context.conversation_id);
        if self.enqueue(key, turn) == Queued::Full {
            tracing::info!(answer = %id, "an answer waits for a busy conversation");
            self.retry(lease, Retry::Answer(id));
        }
    }

    /// Routes every answer the ledger lists as pending.
    async fn route_pending(self: &Arc<Self>) {
        let lease = {
            let state = self.state();
            state.lease.clone().filter(|_| state.swept)
        };
        // Without a swept lease the answer waits for the recovery that follows the sweep.
        let Some(lease) = lease else { return };
        let work = async {
            match self.answers.list_pending_answers().await {
                Ok(pending) => {
                    for message in pending {
                        self.route(&lease, message).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not list the pending answers");
                    self.retry(&lease, Retry::Recovery);
                }
            }
        };
        lease.capture.clone().scope(work).await;
    }

    /// Takes over what earlier leases left. `false` asks for another attempt.
    async fn recover(self: &Arc<Self>, lease: &Lease) -> bool {
        let read = async {
            self.answers.sweep_in_doubt_answers(&lease.epoch).await?;
            {
                let mut state = self.state();
                if state.holds(lease) {
                    state.swept = true;
                }
            }
            let unshown = self.answers.list_unshown_statuses().await?;
            Ok::<_, StoreError>((unshown, self.answers.list_pending_answers().await?))
        };
        let (unshown, pending) = match read.await {
            Ok(lists) => lists,
            Err(error) => {
                tracing::warn!(%error, "could not recover the decision answers");
                return false;
            }
        };
        for answer in &unshown {
            self.show(lease, answer).await;
        }
        for message in pending {
            self.route(lease, message).await;
        }
        true
    }

    // ---- statuses ------------------------------------------------------------------------------

    /// Shows an answer's status, if it has one, until it is recorded as shown.
    async fn show(self: &Arc<Self>, lease: &Lease, answer: &CommsMessage) {
        if answer.answer_status_key().is_some() && !self.publish(answer).await {
            self.retry(lease, Retry::Status(answer.id));
        }
    }

    async fn publish(&self, answer: &CommsMessage) -> bool {
        if let Err(error) = self.comms.show_status(answer).await {
            tracing::warn!(answer = %answer.id, %error, "could not show an answer's status");
            return false;
        }
        matches!(self.unshown(answer.id).await, Ok(None))
    }

    /// The answer as it is stored now, if its status still has to be shown.
    async fn unshown(&self, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
        let answer = self.answers.get_answer(id).await?;
        Ok(answer.filter(|answer| {
            answer.answer_status_key().is_some_and(|key| {
                let shown = answer.metadata_json.get("answer_status_shown");
                shown.and_then(Value::as_str) != Some(key.as_str())
            })
        }))
    }

    // ---- retries -------------------------------------------------------------------------------

    /// Tries `what` again after each of [`RETRY_DELAYS`] until it succeeds or the lease ends.
    fn retry(self: &Arc<Self>, lease: &Lease, what: Retry) {
        let mut state = self.state();
        if !state.holds(lease) || state.retries.contains_key(&what) {
            return;
        }
        let work = Arc::clone(self).keep_trying(lease.clone(), what);
        let task = tokio::spawn(lease.capture.clone().scope(work));
        state.retries.insert(what, task);
    }

    async fn keep_trying(self: Arc<Self>, lease: Lease, what: Retry) {
        let last = RETRY_DELAYS[RETRY_DELAYS.len() - 1];
        for delay in RETRY_DELAYS.into_iter().chain(std::iter::repeat(last)) {
            tokio::time::sleep(delay).await;
            if !lease.capture.is_current() || self.attempt(&lease, what).await {
                break;
            }
        }
        self.state().retries.remove(&what);
    }

    async fn attempt(self: &Arc<Self>, lease: &Lease, what: Retry) -> bool {
        match what {
            Retry::Recovery => self.recover(lease).await,
            Retry::Status(id) => match self.unshown(id).await {
                Ok(Some(answer)) => self.publish(&answer).await,
                Ok(None) => true,
                Err(_) => false,
            },
            Retry::Answer(id) => {
                match self.pending(id).await {
                    Ok(Some(message)) => self.route(lease, message).await,
                    Ok(None) => return true,
                    Err(_) => return false,
                }
                self.wait_until(|state| !state.owed.contains_key(&id)).await;
                matches!(self.pending(id).await, Ok(None))
            }
        }
    }

    /// The answer, if the ledger still lists it as pending.
    async fn pending(&self, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
        let pending = self.answers.list_pending_answers().await?;
        Ok(pending.into_iter().find(|answer| answer.id == id))
    }

    async fn wait_until(&self, reached: impl Fn(&State) -> bool) {
        loop {
            let changed = self.changed.notified();
            if reached(&self.state()) {
                return;
            }
            changed.await;
        }
    }

    // ---- the end of a lease --------------------------------------------------------------------

    /// Stops every turn, command and retry of the current lease. Returns that lease and the
    /// answers whose claims it had won, with their attempts.
    async fn end_lease(&self, stopped: bool) -> (Option<Lease>, Vec<(Uuid, i64)>) {
        let (lease, claimed, tasks, mut commands) = {
            let mut state = self.state();
            state.stopped |= stopped;
            state.swept = false;
            let owed = std::mem::take(&mut state.owed);
            let mut tasks: Vec<_> = std::mem::take(&mut state.retries).into_values().collect();
            let conversations = std::mem::take(&mut state.conversations);
            tasks.extend(conversations.into_values().map(|ended| ended.task));
            let claimed = owed
                .into_iter()
                .filter_map(|(id, attempt)| Some((id, attempt?)));
            let commands = std::mem::take(&mut state.commands);
            (state.lease.take(), claimed.collect(), tasks, commands)
        };
        for task in &tasks {
            task.abort();
        }
        // Each is cancelled, or finished just before.
        let ended = join(join_all(tasks), commands.shutdown());
        if tokio::time::timeout(STOP_LIMIT, ended).await.is_err() {
            tracing::warn!("a turn or command did not stop with its lease");
        }
        self.changed.notify_waiters();
        (lease, claimed)
    }
}

#[derive(Debug, Clone, Copy)]
enum Command {
    New,
    Reset,
    Stop,
    Status,
    Help,
}

impl Command {
    fn parse(content: &str) -> Option<Self> {
        let token = py_strip(content).split(py_isspace).next()?;
        let name = token.strip_prefix('/')?.split('@').next()?;
        match casefold(name).as_str() {
            "new" => Some(Self::New),
            "reset" => Some(Self::Reset),
            "stop" => Some(Self::Stop),
            "status" => Some(Self::Status),
            "help" => Some(Self::Help),
            _ => None,
        }
    }
}

/// Which side delivers an answer; `None` for an ordinary message.
fn answer_delivery(message: &CommsMessage) -> Option<&str> {
    message
        .metadata_json
        .get("answer_delivery")
        .and_then(Value::as_str)
}

/// Whether the responder never looks at this message, whatever its channel allows.
fn is_ignored(message: &CommsMessage) -> bool {
    message.content_type == "reaction"
        || answer_delivery(message) == Some("mailbox")
        || py_strip(&message.content).is_empty()
}

/// Applies the channel's access policy.
fn admitted(channel: ChannelConfig, message: &CommsMessage) -> Option<ResponderContext> {
    let metadata = message.metadata_json.as_object().cloned();
    // The access checks read the platform's form of a message. Its sender is in the metadata.
    let inbound = InboundMessage {
        content: String::new(),
        content_type: message.content_type.clone(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: String::new(),
        sender: None,
        attachments: Vec::new(),
        metadata: metadata.unwrap_or_default(),
    };
    if is_operator_dm(&channel, &inbound) {
        return None;
    }
    let settings = channel.config_json.get("responder")?.as_object()?;
    if settings.get("enabled") != Some(&Value::Bool(true)) {
        return None;
    }
    let decision = evaluate_group_message(&channel.config_json, &inbound);
    let sender_id = decision.sender_id?;
    let admits = if decision.is_group {
        decision.authorized && decision.should_respond
    } else {
        let allowed = allowed_senders(&channel.config_json);
        allowed.contains(&sender_id) || allowed.contains("*")
    };
    if !admits {
        tracing::debug!(
            message = %message.id, reason = %decision.reason, "the channel's policy refused a message"
        );
        return None;
    }
    let mut responder_config = settings.clone();
    if let Some(own) = decision.group_config.get("responder") {
        responder_config.extend(own.as_object().cloned().unwrap_or_default());
    }
    Some(ResponderContext {
        conversation_id: decision
            .conversation_id
            .unwrap_or_else(|| message.session_id.unwrap_or(message.id).to_string()),
        sender_id,
        is_group: decision.is_group,
        responder_config,
        message: message.clone(),
        channel,
    })
}

impl CommunicationsResponder {
    /// `pool` is the pool the ledger writes through; its fence tells one lease from the next.
    pub fn new(
        comms: Arc<dyn ResponderComms>,
        backend: Arc<dyn ResponderBackend>,
        answers: Arc<dyn AnswerTurns>,
        pool: Arc<Pool>,
        daemon_epoch: Uuid,
    ) -> Self {
        Self(Arc::new(Inner {
            comms,
            backend,
            answers,
            pool,
            daemon_epoch,
            state: Mutex::default(),
            changed: Notify::new(),
        }))
    }

    /// Starts answering owed decisions under the lease `fence` names: marks the answers an
    /// earlier lease started as in doubt, shows the statuses that never reached the platform,
    /// and queues the pending answers. No answer is claimed before the marking succeeds, and a
    /// storage failure is retried with [`RETRY_DELAYS`]. Turns of an earlier lease are stopped
    /// first, as [`Self::lose_lease`] stops them.
    pub async fn bind_lease(&self, fence: &WriteFence) {
        let inner = &self.0;
        let Some(capture) = inner.pool.capture_fence_for(fence) else {
            tracing::warn!("the responder was given a lease its pool does not hold");
            return;
        };
        if inner.state().stopped {
            return;
        }
        let held = inner.state().lease.clone();
        let lease = match held {
            Some(held) if held.capture.same_authority(&capture) => held,
            earlier => {
                if earlier.is_some() {
                    inner.end_lease(false).await;
                }
                let lease = Lease {
                    capture,
                    epoch: format!("{}:{}", inner.daemon_epoch, fence.epoch()),
                };
                inner.state().lease = Some(lease.clone());
                lease
            }
        };
        let recovered = lease.capture.clone().scope(inner.recover(&lease)).await;
        if !recovered {
            inner.retry(&lease, Retry::Recovery);
        }
    }

    /// Stops every turn, running or queued, every command and every retry, within
    /// [`STOP_LIMIT`]. An answer whose turn this interrupts is in doubt from the next lease on;
    /// the others wait for that [`Self::bind_lease`]. The daemon calls this when it loses its
    /// lease, after revoking its pool's fence, so that no turn goes on acting beside the daemon
    /// that holds the next one.
    pub async fn lose_lease(&self) {
        self.0.end_lease(false).await;
    }

    /// Whether `handle_message` would answer this ordinary message with a turn or a command.
    pub async fn will_respond(&self, message: &CommsMessage) -> bool {
        !is_ignored(message)
            && answer_delivery(message).is_none()
            && matches!(self.0.admit(message).await, Ok(Some(_)))
    }

    /// Waits for the queued turns.
    pub async fn drain(&self) {
        self.0
            .wait_until(|state| state.conversations.is_empty())
            .await;
    }

    /// Stops the retries and every queued turn. Answers whose turns this interrupts become in
    /// doubt, and their statuses get [`STATUS_GRACE`] to reach the platform.
    pub async fn stop(&self) {
        let inner = &self.0;
        let (Some(lease), claimed) = inner.end_lease(true).await else {
            return;
        };
        let work = async {
            let mut interrupted = Vec::new();
            for (id, attempt) in claimed {
                interrupted.extend(inner.settle(id, attempt, TurnOutcome::InDoubt).await);
            }
            let shown = join_all(interrupted.iter().map(|answer| inner.publish(answer)));
            if tokio::time::timeout(STATUS_GRACE, shown).await.is_err() {
                tracing::warn!("some answer statuses wait for the next start");
            }
        };
        lease.capture.clone().scope(work).await;
    }

    async fn handle(&self, message: CommsMessage) {
        let inner = &self.0;
        let capture = inner.pool.capture_fence();
        if is_ignored(&message) || !capture.is_current() || inner.state().stopped {
            return;
        }
        if answer_delivery(&message).is_some() {
            return inner.route_pending().await;
        }
        let id = message.id;
        let context = match inner.admit(&message).await {
            Ok(Some(context)) => context,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(message = %id, %error, "could not read a message's channel");
                return;
            }
        };
        if let Some(command) = Command::parse(&message.content) {
            return inner.command(capture, command, context).await;
        }
        let key = (context.channel.id, context.conversation_id.clone());
        let turn = Turn {
            message,
            owner: Owner::Chat(capture),
        };
        if inner.enqueue(key, turn) == Queued::Full
            && let Err(error) = inner.reply(&context, Some(BUSY_RESPONSE.to_owned())).await
        {
            tracing::warn!(message = %id, %error, "could not send the busy reply");
        }
    }
}

impl Responder for CommunicationsResponder {
    fn handle_message(&self, message: CommsMessage) -> BoxFut<'_, ()> {
        Box::pin(self.handle(message))
    }
}
