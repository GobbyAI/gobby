//! Recording fakes of the chat, the channel and the answer ledger.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::DateTime;
use gobby_comms::answer_ledger::{AnswerTurns, TurnOutcome};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::responder::{
    BackendError, BackendReply, CommunicationsResponder, PlatformError, ResponderBackend,
    ResponderComms, ResponderContext,
};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_decisions::{AnswerLedger, DecisionError};
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use uuid::Uuid;

pub const SESSION: Uuid = Uuid::from_u128(0x5e55);
const CHANNEL: Uuid = Uuid::from_u128(0xc4a7);
const DAEMON: Uuid = Uuid::from_u128(0xdae0);
const DEPLOYMENT: &str = "responder-fixture";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// A private message of the allowed sender.
pub fn message(content: &str) -> CommsMessage {
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: CHANNEL,
        direction: Direction::Inbound,
        content: content.into(),
        created_at: DateTime::UNIX_EPOCH,
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: Some("platform-1".into()),
        platform_thread_id: None,
        session_id: Some(SESSION),
        status: "received".into(),
        error: None,
        metadata_json: json!({
            "external_user_id": "owner",
            "platform_channel_id": "chat-1",
            "conversation_type": "private",
        }),
    }
}

pub fn group_message(content: &str, sender: &str, mentioned: bool) -> CommsMessage {
    let mut message = message(content);
    message.metadata_json = json!({
        "external_user_id": sender,
        "platform_channel_id": "chat-1",
        "conversation_type": "group",
        "mentioned": mentioned,
    });
    message
}

/// An accepted answer the responder has to deliver.
pub fn answer(content: &str, outcome: &str, attempt: i64) -> CommsMessage {
    let mut message = message(content);
    let metadata = &mut message.metadata_json;
    metadata["answer_delivery"] = json!("responder");
    metadata["answer_outcome"] = json!(outcome);
    metadata["answer_attempt"] = json!(attempt);
    metadata["callback_decision_id"] = json!(Uuid::from_u128(0xdec1));
    message
}

pub struct Rig {
    pub responder: CommunicationsResponder,
    pub backend: Arc<Backend>,
    pub comms: Arc<Comms>,
    pub answers: Arc<Ledger>,
    pool: Arc<Pool>,
}

impl Rig {
    pub fn new(config: Value) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            "postgresql://unused@127.0.0.1:1/unused",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-responder-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?);
        let backend = Arc::new(Backend::default());
        let answers = Arc::new(Ledger::new(Arc::clone(&pool)));
        let comms = Arc::new(Comms::new(object(config), Arc::clone(&answers)));
        Ok(Self {
            responder: CommunicationsResponder::new(
                Arc::clone(&comms) as Arc<dyn ResponderComms>,
                Arc::clone(&backend) as Arc<dyn ResponderBackend>,
                Arc::clone(&answers) as Arc<dyn AnswerTurns>,
                Arc::clone(&pool),
                DAEMON,
            ),
            backend,
            comms,
            answers,
            pool,
        })
    }

    /// The responder is on, and `owner` may write to it.
    pub fn open() -> Value {
        json!({"responder": {"enabled": true}, "allow_from": ["owner"]})
    }

    /// Lease `generation` starts: the daemon binds its pool, then the responder.
    pub async fn bind(&self, generation: i64) {
        let fence = WriteFence::new(DEPLOYMENT, generation);
        if self.pool.capture_fence_for(&fence).is_none() {
            self.pool.rebind_fence(fence.clone());
        }
        self.responder.bind_lease(&fence).await;
    }

    /// The daemon's pool moves on to lease `generation`; the responder is not bound to it yet.
    pub fn change_lease(&self, generation: i64) {
        self.pool
            .rebind_fence(WriteFence::new(DEPLOYMENT, generation));
    }

    /// Lets every task run until it waits.
    pub async fn pass(&self) {
        self.wait(Duration::ZERO).await;
    }

    pub async fn wait(&self, time: Duration) {
        tokio::time::sleep(time + Duration::from_millis(5)).await;
    }
}

// ---- the chat ----------------------------------------------------------------------------------

pub struct Backend {
    contexts: Mutex<Vec<ResponderContext>>,
    commands: Mutex<Vec<String>>,
    replies: Mutex<HashMap<String, String>>,
    failing: Mutex<HashSet<String>>,
    held: Mutex<HashSet<String>>,
    stuck: Mutex<HashSet<String>>,
    panicking: Mutex<HashSet<String>>,
    gate: Semaphore,
    running: Arc<()>,
}

impl Default for Backend {
    fn default() -> Self {
        Self {
            contexts: Mutex::default(),
            commands: Mutex::default(),
            replies: Mutex::default(),
            failing: Mutex::default(),
            held: Mutex::default(),
            stuck: Mutex::default(),
            panicking: Mutex::default(),
            gate: Semaphore::new(0),
            running: Arc::default(),
        }
    }
}

impl Backend {
    pub fn reply(&self, content: &str, reply: &str) {
        lock(&self.replies).insert(content.into(), reply.into());
    }

    pub fn fail(&self, content: &str) {
        lock(&self.failing).insert(content.into());
    }

    /// The turn of `content`, or the command of that name, panics.
    pub fn panic(&self, content: &str) {
        lock(&self.panicking).insert(content.into());
    }

    /// The turn of `content`, or the command of that name, waits for `release`.
    pub fn hold(&self, content: &str) {
        lock(&self.held).insert(content.into());
    }

    /// The turn of `content` blocks its thread until `release`, at most ten seconds, so it
    /// cannot be cancelled.
    pub fn stick(&self, content: &str) {
        lock(&self.stuck).insert(content.into());
    }

    pub fn release(&self) {
        self.gate.close();
    }

    pub fn contexts(&self) -> Vec<ResponderContext> {
        lock(&self.contexts).clone()
    }

    /// The text of each started turn.
    pub fn turns(&self) -> Vec<String> {
        lock(&self.contexts)
            .iter()
            .map(|context| context.message.content.clone())
            .collect()
    }

    pub fn commands(&self) -> Vec<String> {
        lock(&self.commands).clone()
    }

    /// The turns and commands that started and neither ended nor were dropped.
    pub fn running(&self) -> usize {
        Arc::strong_count(&self.running) - 1
    }

    /// `writes` through the pool, under the capture in force on its task.
    fn command(&self, name: &'static str, writes: bool) -> BackendReply<'_> {
        Box::pin(async move {
            let _running = Arc::clone(&self.running);
            let held = lock(&self.held).contains(name);
            if held {
                let _ = self.gate.acquire().await;
            }
            let panics = lock(&self.panicking).contains(name);
            assert!(!panics, "the backend broke");
            let stale = FenceCapture::current().is_some_and(|capture| !capture.is_current());
            if writes && stale {
                return Err(BackendError);
            }
            lock(&self.commands).push(name.into());
            Ok(Some(name.into()))
        })
    }
}

impl ResponderBackend for Backend {
    fn run_turn(&self, context: ResponderContext) -> BackendReply<'_> {
        Box::pin(async move {
            let _running = Arc::clone(&self.running);
            let content = context.message.content.clone();
            lock(&self.contexts).push(context);
            let held = lock(&self.held).contains(&content);
            if held {
                // The gate opens by closing, so every waiter goes on.
                let _ = self.gate.acquire().await;
            }
            let stuck = lock(&self.stuck).contains(&content);
            for _ in 0..1000 {
                if !stuck || self.gate.is_closed() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let panics = lock(&self.panicking).contains(&content);
            assert!(!panics, "the backend broke");
            if lock(&self.failing).contains(&content) {
                return Err(BackendError);
            }
            Ok(lock(&self.replies).get(&content).cloned())
        })
    }

    fn new_session(&self, _: ResponderContext) -> BackendReply<'_> {
        self.command("new", true)
    }

    fn reset_session(&self, _: ResponderContext) -> BackendReply<'_> {
        self.command("reset", true)
    }

    fn stop_turn(&self, _: ResponderContext) -> BackendReply<'_> {
        self.command("stop", false)
    }

    fn status(&self, _: ResponderContext) -> BackendReply<'_> {
        self.command("status", false)
    }

    fn help(&self, _: ResponderContext) -> BackendReply<'_> {
        self.command("help", false)
    }
}

// ---- the channel -------------------------------------------------------------------------------

/// Calls that fail before they succeed again, by name.
#[derive(Default)]
struct Failures(Mutex<HashMap<&'static str, usize>>);

impl Failures {
    fn plan(&self, call: &'static str, times: usize) {
        lock(&self.0).insert(call, times);
    }

    fn next(&self, call: &'static str) -> bool {
        lock(&self.0).get_mut(call).is_some_and(|left| {
            let fails = *left > 0;
            *left = left.saturating_sub(1);
            fails
        })
    }
}

pub struct Comms {
    channel: Mutex<ChannelConfig>,
    answers: Arc<Ledger>,
    sent: Mutex<Vec<Value>>,
    reactions: Mutex<Vec<Value>>,
    shown: Mutex<Vec<String>>,
    failures: Failures,
    status_hangs: Mutex<bool>,
    send_hangs: Mutex<bool>,
}

impl Comms {
    fn new(config_json: Map<String, Value>, answers: Arc<Ledger>) -> Self {
        Self {
            channel: Mutex::new(ChannelConfig {
                id: CHANNEL,
                channel_type: "telegram".into(),
                name: "main".into(),
                enabled: true,
                config_json,
                webhook_secret: None,
            }),
            answers,
            sent: Mutex::default(),
            reactions: Mutex::default(),
            shown: Mutex::default(),
            failures: Failures::default(),
            status_hangs: Mutex::default(),
            send_hangs: Mutex::default(),
        }
    }

    /// A message reaches the platform from now on, but its send never returns.
    pub fn hang_send(&self) {
        *lock(&self.send_hangs) = true;
    }

    pub fn configure(&self, config: Value) {
        lock(&self.channel).config_json = object(config);
    }

    pub fn channel_type(&self, channel_type: &str) {
        lock(&self.channel).channel_type = channel_type.into();
    }

    pub fn fail(&self, call: &'static str, times: usize) {
        self.failures.plan(call, times);
    }

    /// Showing a status never returns from now on.
    pub fn hang_status(&self) {
        *lock(&self.status_hangs) = true;
    }

    pub fn sent(&self) -> Vec<Value> {
        lock(&self.sent).clone()
    }

    pub fn reactions(&self) -> Vec<Value> {
        lock(&self.reactions).clone()
    }

    /// The keys of the statuses that reached the platform.
    pub fn shown(&self) -> Vec<String> {
        lock(&self.shown).clone()
    }
}

impl ResponderComms for Comms {
    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        let channel = lock(&self.channel).clone();
        Box::pin(async move { Ok((channel.id == id).then_some(channel)) })
    }

    fn send<'a>(
        &'a self,
        context: &'a ResponderContext,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            if self.failures.next("send") {
                return Err(PlatformError);
            }
            lock(&self.sent).push(json!({
                "channel": context.channel.name,
                "conversation": context.conversation_id,
                "session": context.message.session_id,
                "content": content,
            }));
            let hangs = *lock(&self.send_hangs);
            if hangs {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }

    fn set_reaction<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        platform_message_id: &'a str,
        reaction: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            lock(&self.reactions).push(json!({
                "channel": channel, "conversation": conversation_id,
                "message": platform_message_id, "reaction": reaction,
            }));
            if self.failures.next("reaction") {
                return Err(PlatformError);
            }
            Ok(())
        })
    }

    /// As the real one: the current row's status is shown and recorded, whatever the caller has.
    fn show_status<'a>(
        &'a self,
        answer: &'a CommsMessage,
    ) -> BoxFut<'a, Result<(), DecisionError>> {
        Box::pin(async move {
            let hangs = *lock(&self.status_hangs);
            if hangs {
                std::future::pending::<()>().await;
            }
            if self.failures.next("status") {
                return Err(StoreError::Insert.into());
            }
            if let Some(key) = self
                .answers
                .get_answer(answer.id)
                .await?
                .and_then(|answer| answer.answer_status_key())
            {
                self.answers.mark_status_shown(answer.id, &key).await?;
                lock(&self.shown).push(key);
            }
            Ok(())
        })
    }
}

// ---- the answer ledger -------------------------------------------------------------------------

/// `HubAnswerLedger`'s transitions in memory. A write is refused as the pool refuses it: when
/// the lease its caller captured, or else the pool's own, is no longer current.
pub struct Ledger {
    pool: Arc<Pool>,
    rows: Mutex<Vec<CommsMessage>>,
    elsewhere: Mutex<HashSet<Uuid>>,
    claims: Mutex<Vec<(Uuid, Instant)>>,
    sweeps: Mutex<Vec<(Instant, bool)>>,
    taken: Mutex<HashSet<Uuid>>,
    next_lease: Mutex<Option<i64>>,
    failures: Failures,
}

impl Ledger {
    fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            rows: Mutex::default(),
            elsewhere: Mutex::default(),
            claims: Mutex::default(),
            sweeps: Mutex::default(),
            taken: Mutex::default(),
            next_lease: Mutex::default(),
            failures: Failures::default(),
        }
    }

    pub fn owe(&self, answer: CommsMessage) -> CommsMessage {
        lock(&self.rows).push(answer.clone());
        answer
    }

    /// An answer owed to a session of another machine.
    pub fn owe_elsewhere(&self, answer: CommsMessage) -> CommsMessage {
        lock(&self.elsewhere).insert(answer.id);
        self.owe(answer)
    }

    /// Another turn claims this answer just before the responder does.
    pub fn taken_before_claim(&self, id: Uuid) {
        lock(&self.taken).insert(id);
    }

    /// The daemon loses its lease and wins `generation` right after the next claim.
    pub fn lease_changes_after_claim(&self, generation: i64) {
        *lock(&self.next_lease) = Some(generation);
    }

    pub fn fail(&self, call: &'static str, times: usize) {
        self.failures.plan(call, times);
    }

    /// The ids the responder tried to claim.
    pub fn claims(&self) -> Vec<Uuid> {
        lock(&self.claims).iter().map(|(id, _)| *id).collect()
    }

    /// When each sweep was tried.
    pub fn sweeps(&self) -> Vec<Instant> {
        lock(&self.sweeps).iter().map(|(at, _)| *at).collect()
    }

    /// Whether some sweep succeeded before the first claim.
    pub fn claimed_after_sweep(&self) -> bool {
        let swept = lock(&self.sweeps)
            .iter()
            .find_map(|(at, succeeded)| succeeded.then_some(*at));
        let claimed = lock(&self.claims).first().map(|(_, at)| *at);
        matches!((swept, claimed), (Some(swept), Some(claimed)) if swept <= claimed)
    }

    pub fn outcome(&self, id: Uuid) -> String {
        self.text(id, "answer_outcome")
    }

    pub fn epoch(&self, id: Uuid) -> String {
        self.text(id, "answer_epoch")
    }

    fn text(&self, id: Uuid, key: &str) -> String {
        lock(&self.rows)
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.metadata_json[key].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    fn admitted(&self) -> Result<(), StoreError> {
        let capture =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        if capture.is_current() {
            Ok(())
        } else {
            Err(TransactionError::from(StaleAuthority::revoked()).into())
        }
    }

    fn transition(
        &self,
        id: Uuid,
        attempt: i64,
        from: &[&str],
        changes: &Value,
    ) -> Result<Option<CommsMessage>, StoreError> {
        self.admitted()?;
        let mut rows = lock(&self.rows);
        let row = rows.iter_mut().find(|row| {
            row.id == id
                && row.answer_attempt() == attempt
                && row.answer_outcome().is_some_and(|now| from.contains(&now))
        });
        Ok(row.map(|row| {
            for (key, value) in object(changes.clone()) {
                row.metadata_json[key] = value;
            }
            row.clone()
        }))
    }

    fn listed(&self, wanted: impl Fn(&CommsMessage) -> bool) -> Vec<CommsMessage> {
        let elsewhere = lock(&self.elsewhere).clone();
        lock(&self.rows)
            .iter()
            .filter(|row| !elsewhere.contains(&row.id) && wanted(row))
            .cloned()
            .collect()
    }
}

impl AnswerLedger for Ledger {
    fn get_answer(&self, id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.rows).iter().find(|row| row.id == id).cloned()) })
    }

    fn consume_retry<'a>(
        &'a self,
        _: Uuid,
        _: i64,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async { panic!("the responder never consumes a Retry click") })
    }

    fn mark_status_shown<'a>(
        &'a self,
        id: Uuid,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.admitted()?;
            if let Some(row) = lock(&self.rows).iter_mut().find(|row| row.id == id) {
                row.metadata_json["answer_status_shown"] = json!(key);
            }
            Ok(())
        })
    }

    fn advance_answered_generation(&self, _: Uuid, _: u64) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async { panic!("the responder never advances a decision") })
    }
}

impl AnswerTurns for Ledger {
    fn claim_answer<'a>(
        &'a self,
        id: Uuid,
        attempt: i64,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if self.failures.next("claim") {
                return Err(StoreError::Insert);
            }
            lock(&self.claims).push((id, Instant::now()));
            let taken = lock(&self.taken).remove(&id);
            if taken {
                self.transition(
                    id,
                    attempt,
                    &["pending"],
                    &json!({"answer_outcome": "started"}),
                )?;
            }
            let claimed = self
                .transition(
                    id,
                    attempt,
                    &["pending"],
                    &json!({"answer_outcome": "started", "answer_epoch": epoch}),
                )?
                .is_some();
            if let Some(generation) = lock(&self.next_lease).take() {
                self.pool
                    .rebind_fence(WriteFence::new(DEPLOYMENT, generation));
            }
            Ok(claimed)
        })
    }

    fn block_answer(
        &self,
        id: Uuid,
        attempt: i64,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            self.transition(
                id,
                attempt,
                &["pending"],
                &json!({"answer_outcome": "blocked"}),
            )
        })
    }

    fn settle_answer(
        &self,
        id: Uuid,
        attempt: i64,
        outcome: TurnOutcome,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let outcome = match outcome {
                TurnOutcome::Delivered => "delivered",
                TurnOutcome::Failed => "failed",
                TurnOutcome::InDoubt => "in_doubt",
            };
            self.transition(
                id,
                attempt,
                &["started"],
                &json!({"answer_outcome": outcome}),
            )
        })
    }

    fn sweep_in_doubt_answers<'a>(
        &'a self,
        epoch: &'a str,
    ) -> BoxFut<'a, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let fails = self.failures.next("sweep");
            lock(&self.sweeps).push((Instant::now(), !fails));
            if fails {
                return Err(StoreError::Insert);
            }
            self.admitted()?;
            let started = self.listed(|row| {
                row.answer_outcome() == Some("started")
                    && row.metadata_json["answer_epoch"].as_str() != Some(epoch)
            });
            let mut swept = Vec::new();
            for row in started {
                swept.extend(self.transition(
                    row.id,
                    row.answer_attempt(),
                    &["started"],
                    &json!({"answer_outcome": "in_doubt"}),
                )?);
            }
            Ok(swept)
        })
    }

    fn list_pending_answers(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move { Ok(self.listed(|row| row.answer_outcome() == Some("pending"))) })
    }

    fn list_unshown_statuses(&self) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            Ok(self.listed(|row| {
                row.answer_status_key().is_some_and(|key| {
                    row.metadata_json["answer_status_shown"].as_str() != Some(key.as_str())
                })
            }))
        })
    }
}
