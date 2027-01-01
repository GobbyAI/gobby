//! The native owner of outbound sends: it records a send before the adapter call, stores what
//! happened to it, and reports the result through [`OutboundEvents`].

use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use gobby_comms::adapter::{AdapterError, OutboundAttachment, OutboundMessage};
use gobby_comms::attachment_send::positive_setting;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction, python_isoformat};
use gobby_comms::outbound::{
    OutboundFile, OutboundResult, agent_metadata, effective_metadata, finish_outbound,
    identity_reference, insert_outbound_in, rate_limits, session_exists, stored_channel_matches,
    thread_id, unknown_session,
};
use gobby_comms::rate_limiter::TokenBucketRateLimiter;
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::send::{CommsSend, SendCall, SendError, SendOutcome, SendRequest};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_callbacks::bounded_callback_ttl;
use gobby_comms::telegram_decisions::StoredEdit;
use gobby_comms::threads::ThreadMap;
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::StaleAuthority;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::telegram;

mod sends;
#[cfg(test)]
mod tests;

pub use sends::SendEnd;
pub(super) use sends::{Interrupted, Live, Sends};

/// The active byte limit for native outbound attachments on this platform.
pub fn outbound_attachment_limit(epoch: &ConfigEpoch, platform: &str) -> Option<u64> {
    let key = match platform {
        "telegram" => "communications.outbound_attachment_limits.telegram",
        "slack" => "communications.outbound_attachment_limits.slack",
        "discord" => "communications.outbound_attachment_limits.discord",
        "email" => "communications.outbound_attachment_limits.email",
        "sms" => "communications.outbound_attachment_limits.sms",
        "teams" => "communications.outbound_attachment_limits.teams",
        _ => "communications.outbound_attachment_limits.default",
    };
    positive_setting(epoch, key)
}

fn check_attachment_size(epoch: &ConfigEpoch, platform: &str, size: u64) -> Result<(), Unsent> {
    let limit = outbound_attachment_limit(epoch, platform).ok_or(Unsent::Unavailable)?;
    if size > limit {
        return Err(Unsent::Invalid(format!(
            "File size {size} exceeds {platform} limit of {limit} bytes"
        )));
    }
    Ok(())
}

/// The answer to a text send whose pending row could not be stored. Nothing was sent.
pub const NOT_RECORDED: &str = "The message could not be recorded, so it was not sent";

type EventResult = Result<(), Box<dyn Error + Send + Sync>>;

/// What an event port answers; a failure is logged and changes nothing else.
pub type EventCall<'a> = BoxFut<'a, EventResult>;

/// Hears about every send that reached its delivery step, sent or failed (Python's
/// `event_callback`). Each call follows the attempt to store the result.
pub trait OutboundEvents: Send + Sync {
    /// Python's `comms.message_sent`, for text and proactive sends.
    fn message_sent<'a>(&'a self, message: &'a CommsMessage) -> EventCall<'a>;

    /// Python's `comms.attachment_sent`.
    fn attachment_sent<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachment: &'a OutboundFile,
    ) -> EventCall<'a>;
}

/// What the send owner works with.
pub struct NativeSendParts {
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    /// Connected channels by name.
    pub channels: Arc<dyn ActiveChannels>,
    /// The active configuration, for the default rate limits.
    pub config: watch::Receiver<ConfigEpoch>,
    pub limiter: Arc<TokenBucketRateLimiter>,
    /// The thread each session last wrote in, by channel.
    pub threads: Arc<Mutex<ThreadMap>>,
    pub events: Arc<dyn OutboundEvents>,
}

/// An event port that nobody listens to.
pub(super) struct NoEvents;

impl OutboundEvents for NoEvents {
    fn message_sent<'a>(&'a self, _: &'a CommsMessage) -> EventCall<'a> {
        Box::pin(async { Ok(()) })
    }

    fn attachment_sent<'a>(&'a self, _: &'a CommsMessage, _: &'a OutboundFile) -> EventCall<'a> {
        Box::pin(async { Ok(()) })
    }
}

/// Publishes Python's `communications_event`, the whole message included, to every
/// subscribed socket.
pub struct BrowserEvents {
    publisher: Option<Arc<dyn FramePublisher>>,
}

impl BrowserEvents {
    pub fn new(publisher: Option<Arc<dyn FramePublisher>>) -> Self {
        Self { publisher }
    }

    /// Python's `comms.message_received`. The caller has stored the message.
    pub fn message_received(&self, message: &CommsMessage) -> EventResult {
        self.publish("comms.message_received", message, None)
    }

    /// Subscriptions filter on the frame itself. Without a publisher nobody listens.
    fn publish(
        &self,
        event: &str,
        message: &CommsMessage,
        attachment: Option<Value>,
    ) -> EventResult {
        let Some(publisher) = &self.publisher else {
            return Ok(());
        };
        let mut frame = json!({
            "type": "communications_event",
            "event": event,
            "timestamp": python_isoformat(&Utc::now()),
            "message": message,
        });
        frame["message"]["created_at"] = json!(message.python_created_at());
        if let Some(attachment) = attachment {
            frame["attachment"] = attachment;
        }
        publisher
            .publish_frames(&frame, vec![frame.to_string()])
            .map_err(|_| "the event could not be published".into())
    }
}

impl OutboundEvents for BrowserEvents {
    fn message_sent<'a>(&'a self, message: &'a CommsMessage) -> EventCall<'a> {
        Box::pin(async move { self.publish("comms.message_sent", message, None) })
    }

    fn attachment_sent<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachment: &'a OutboundFile,
    ) -> EventCall<'a> {
        Box::pin(async move {
            let attachment = json!({
                "id": attachment.id,
                "message_id": message.id,
                "filename": attachment.filename,
                "content_type": attachment.content_type,
                "size_bytes": attachment.size_bytes,
                "machine_id": attachment.machine_id,
                "local_path": null,
                "platform_url": null,
                "created_at": python_isoformat(&Utc::now()),
            });
            self.publish("comms.attachment_sent", message, Some(attachment))
        })
    }
}

const RATE_LIMITED: &str = "rate limit wait exceeded";
const INACTIVE: &str = "channel is no longer active";
const UNSUPPORTED: &str = "operation not supported by this channel";
const PLATFORM_UNAVAILABLE: &str = "platform unavailable";
/// Python's texts for a send refused, and one cut, by the end of the daemon's lease.
pub(super) const STOPPING: &str = "Outbound communications are stopping";
const UNCERTAIN: &str = "CancelledError: outbound shutdown deadline expired; delivery uncertain";

/// The stored text of a refused adapter call. The adapter's own text is never kept.
fn failure(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::Config(_) => "channel configuration refused",
        AdapterError::Platform(_) => "platform call failed",
        AdapterError::Transient(_) => PLATFORM_UNAVAILABLE,
        AdapterError::Malformed => "platform answer could not be read",
        AdapterError::Unsupported => UNSUPPORTED,
    }
}

/// Why a send has no stored outcome to answer with.
#[derive(Debug)]
pub(super) enum Unsent {
    /// Python's `ValueError` text. No row was stored.
    Invalid(String),
    /// The active adapter's binding is absent or stale. No row was stored.
    Inactive,
    /// The pending row could not be stored, so nothing was sent.
    NotRecorded,
    /// The daemon could not confirm its lease before the adapter call, so nothing was sent.
    Unavailable,
    /// The send task ended early, or its lease was lost; the row stays pending.
    Unknown,
    /// The daemon takes no sends between two leases. No row was stored.
    Stopping,
}

/// The bytes of an attachment send and how they are named.
pub(super) struct NewFile {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// A send whose metadata is final.
pub(super) struct Outgoing {
    content: String,
    content_type: String,
    session: Option<Uuid>,
    destination: String,
    thread: Option<String>,
    metadata: Map<String, Value>,
    proactive: bool,
    file: Option<(OutboundFile, Vec<u8>)>,
}

impl Outgoing {
    /// A text send with the daemon's own metadata, which is stored and delivered as given.
    pub(super) fn text(
        content: &str,
        session: Option<Uuid>,
        metadata: Map<String, Value>,
        tracked: Option<&str>,
    ) -> Self {
        // Without a destination the adapter decides.
        let destination = match metadata.get("platform_destination") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        };
        Self {
            content: content.to_owned(),
            content_type: "text".to_owned(),
            session,
            destination,
            thread: thread_id(&metadata, tracked),
            metadata,
            proactive: false,
            file: None,
        }
    }
}

/// Sends text, proactive messages and attachments, and records each of them.
#[derive(Clone)]
pub struct NativeSend(Arc<NativeSendParts>, Sends);

impl NativeSend {
    pub fn new(parts: NativeSendParts) -> Self {
        Self(Arc::new(parts), Sends::default())
    }

    /// Accepts sends again, for the next lease.
    pub fn open(&self) {
        self.1.open();
    }

    /// Refuses new sends and ends the accepted ones.
    pub async fn close(&self, end: SendEnd) {
        self.1.close(end).await;
    }

    /// What every other platform call of the owner is counted in, next to the sends.
    pub(super) fn sends(&self) -> Sends {
        self.1.clone()
    }

    pub(super) fn is_open(&self) -> bool {
        self.1.is_open()
    }

    pub(super) fn pool(&self) -> &Pool {
        &self.0.pool
    }

    fn channel(&self, name: &str) -> Option<ActiveChannel> {
        self.0
            .channels
            .active_channel(name)
            .filter(|channel| channel.config.enabled)
    }

    /// The thread the session last wrote from on the channel.
    pub(super) fn tracked_thread(&self, channel: Uuid, session: Uuid) -> Option<String> {
        self.0
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(channel, &session.to_string())
            .map(str::to_owned)
    }

    /// A caller's send: its session checked, the daemon's own keys dropped from its metadata,
    /// and its destination and thread resolved.
    async fn prepare(
        &self,
        channel: &ChannelConfig,
        session: Option<&str>,
        content: &str,
        metadata: Map<String, Value>,
        attachment_size: Option<u64>,
    ) -> Result<Outgoing, Unsent> {
        let parts = &self.0;
        let unread = |error: StoreError| {
            tracing::error!(
                channel_id = %channel.id,
                sqlstate = sqlstate(&error),
                "could not read an outbound message's session; it was not sent"
            );
            Unsent::NotRecorded
        };
        let session = match session {
            None => None,
            Some(text) => {
                let id = Uuid::parse_str(text).ok();
                let known = match id {
                    Some(id) => session_exists(&parts.pool, id).await.map_err(unread)?,
                    None => false,
                };
                if !known {
                    return Err(Unsent::Invalid(unknown_session(text)));
                }
                id
            }
        };
        if let Some(size) = attachment_size {
            check_attachment_size(&parts.config.borrow(), &channel.channel_type, size)?;
        }
        let mut facts = telegram::session_facts(parts, channel, session)
            .await
            .map_err(unread)?;
        let mut tracked = None;
        if let Some(session) = session {
            facts.reference = identity_reference(&parts.pool, channel.id, session)
                .await
                .map_err(unread)?;
            tracked = self.tracked_thread(channel.id, session);
        }
        let metadata = effective_metadata(
            channel,
            &facts,
            agent_metadata(metadata, attachment_size.is_some()),
        );
        Ok(Outgoing::text(
            content,
            session,
            metadata,
            tracked.as_deref(),
        ))
    }

    /// Sends a file for a caller. The answered message is `sent` or `failed`.
    pub(super) async fn send_file(
        &self,
        channel: ActiveChannel,
        session: Option<&str>,
        caption: &str,
        metadata: Map<String, Value>,
        file: NewFile,
    ) -> Result<(CommsMessage, OutboundFile), Unsent> {
        let size_bytes = file.bytes.len();
        let mut outgoing = self
            .prepare(
                &channel.config,
                session,
                caption,
                metadata,
                Some(size_bytes as u64),
            )
            .await?;
        let stored = OutboundFile {
            id: Uuid::new_v4(),
            machine_id: self.0.machine_id,
            filename: file.filename,
            content_type: file.content_type,
            size_bytes,
        };
        outgoing.content_type = "attachment".to_owned();
        outgoing.file = Some((stored.clone(), file.bytes));
        Ok((self.deliver(channel, outgoing).await?, stored))
    }

    /// Records `outgoing`, sends it on exactly this channel, and records how that ended. The
    /// answered message is `sent` or `failed`. The work runs in its own task, so a caller that
    /// goes away leaves no pending row.
    pub(super) async fn deliver(
        &self,
        channel: ActiveChannel,
        outgoing: Outgoing,
    ) -> Result<CommsMessage, Unsent> {
        // One lease for the whole send, taken before its row is stored.
        let lease =
            FenceCapture::current_for(&self.0.pool).unwrap_or_else(|| self.0.pool.capture_fence());
        let message = CommsMessage {
            id: Uuid::new_v4(),
            channel_id: channel.config.id,
            direction: Direction::Outbound,
            content: outgoing.content.clone(),
            created_at: Utc::now(),
            identity_id: None,
            content_type: outgoing.content_type.clone(),
            platform_message_id: None,
            platform_thread_id: outgoing.thread.clone(),
            session_id: outgoing.session,
            status: "pending".to_owned(),
            error: None,
            metadata_json: Value::Object(outgoing.metadata.clone()),
        };
        let id = message.id;
        let live = self.1.accept(id).map_err(|_| Unsent::Stopping)?;
        let parts = Arc::clone(&self.0);
        let work = async move { parts.run(&channel, outgoing, message, &live).await };
        let task = tokio::spawn(lease.scope(work));
        self.1.track(id, task.abort_handle());
        task.await.unwrap_or_else(|_| {
            tracing::error!(message_id = %id, "an outbound send ended early; its outcome is unknown");
            Err(Unsent::Unknown)
        })
    }

    /// Rewrites a stored message on exactly this channel, under the lease and rate limit of a
    /// send. False when it was refused or may not have been applied.
    pub(super) async fn edit(&self, channel: &ActiveChannel, edit: StoredEdit<'_>) -> bool {
        let parts = &self.0;
        let Ok(live) = self.1.accept(Uuid::new_v4()) else {
            return false;
        };
        if live.run(parts.wait_for_turn(&channel.config)).await != Ok(true)
            || !parts.admits(channel).await.unwrap_or(false)
        {
            return false;
        }
        let Ok(edited) = live.run(channel.adapter.edit_stored(edit)).await else {
            return false;
        };
        if edited.is_err() {
            tracing::warn!(error_kind = "edit", "a stored message was not rewritten");
        }
        edited.is_ok()
    }
}

impl NativeSendParts {
    async fn run(
        &self,
        channel: &ActiveChannel,
        outgoing: Outgoing,
        mut message: CommsMessage,
        live: &Live,
    ) -> Result<CommsMessage, Unsent> {
        let file = outgoing.file.as_ref().map(|(file, _)| file);
        let recorded = self
            .pool
            .transaction(None, async |tx| {
                if !stored_channel_matches(tx, &channel.config).await? {
                    return Ok::<_, StoreError>(false);
                }
                insert_outbound_in(tx, &message, file).await?;
                Ok(true)
            })
            .await;
        match recorded {
            Ok(true) => {}
            Ok(false) => return Err(Unsent::Inactive),
            Err(error) => {
                tracing::error!(
                    message_id = %message.id,
                    sqlstate = sqlstate(&error),
                    "could not record an outbound message; it was not sent"
                );
                return Err(Unsent::NotRecorded);
            }
        }
        let turn = match live.run(self.wait_for_turn(&channel.config)).await {
            Ok(turn) => turn,
            Err(how) => return self.interrupted(message, how).await,
        };
        let result = if turn {
            let admitted = match self.admits(channel).await {
                Ok(admitted) => admitted,
                Err(error) => {
                    self.withhold(&mut message, &error).await;
                    return Err(Unsent::Unavailable);
                }
            };
            if !admitted {
                Err(INACTIVE)
            } else if outgoing.proactive && channel.config.channel_type != "teams" {
                Err(UNSUPPORTED)
            } else {
                match live.run(call(channel, &outgoing, message.id)).await {
                    Ok(result) => result,
                    Err(how) => return self.interrupted(message, how).await,
                }
            }
        } else {
            Err(RATE_LIMITED)
        };
        match result {
            Ok(platform_id) => {
                message.status = "sent".to_owned();
                message.platform_message_id = platform_id.filter(|id| !id.is_empty());
            }
            Err(error) => {
                tracing::warn!(
                    message_id = %message.id,
                    channel_type = %channel.config.channel_type,
                    error,
                    "an outbound send failed"
                );
                message.status = "failed".to_owned();
                message.error = Some(error.to_owned());
            }
        }
        self.finish(&message).await;
        // Python raises for an unsupported proactive send before its event.
        if !(outgoing.proactive && message.error.as_deref() == Some(UNSUPPORTED)) {
            let heard = match file {
                Some(file) => self.events.attachment_sent(&message, file).await,
                None => self.events.message_sent(&message).await,
            };
            if heard.is_err() {
                tracing::warn!(message_id = %message.id, "an outbound event was not delivered");
            }
        }
        Ok(message)
    }

    /// False when the channel's rate limit asks for a longer wait than the limiter allows.
    async fn wait_for_turn(&self, channel: &ChannelConfig) -> bool {
        let (rate, burst) = rate_limits(&self.config.borrow(), channel);
        if let Err(error) = self.limiter.configure_channel(channel.id, rate, burst) {
            tracing::warn!(channel_id = %channel.id, %error, "channel rate limit not applied");
        }
        self.limiter.wait_if_needed(channel.id).await.is_ok()
    }

    /// The last check before the provider is called, after the limiter wait: the stored, enabled
    /// channel still has this id, the lease holds, and the adapter is the active one. A change
    /// committed before the guarded read is visible; a later one may overlap the call.
    async fn admits(&self, channel: &ActiveChannel) -> Result<bool, StoreError> {
        let stored = self
            .pool
            .transaction(None, async |tx| {
                stored_channel_matches(tx, &channel.config).await
            })
            .await?;
        still_leased(&self.pool)?;
        Ok(stored && self.is_current(channel))
    }

    /// Whether the channel is still active with the same id and adapter.
    fn is_current(&self, channel: &ActiveChannel) -> bool {
        self.channels
            .active_channel(&channel.config.name)
            .is_some_and(|active| {
                active.config.enabled
                    && active.config.id == channel.config.id
                    && Arc::ptr_eq(&active.adapter, &channel.adapter)
            })
    }

    /// Settles a message whose lease check failed. After a lost lease the row is no longer
    /// this daemon's to write, so it stays pending.
    async fn withhold(&self, message: &mut CommsMessage, error: &StoreError) {
        if matches!(error, StoreError::Transaction(TransactionError::Stale(_))) {
            tracing::error!(
                message_id = %message.id,
                "the daemon lost its lease before an outbound send; it was not sent"
            );
            return;
        }
        tracing::error!(
            message_id = %message.id,
            sqlstate = sqlstate(error),
            "could not confirm the lease before an outbound send; it was not sent"
        );
        message.status = "failed".to_owned();
        message.error = Some(PLATFORM_UNAVAILABLE.to_owned());
        self.finish(message).await;
    }

    /// Settles a message whose send the end of the lease cut. It raises no event, as Python's
    /// cancelled send raises none. After a lost lease the row stays pending.
    async fn interrupted(
        &self,
        mut message: CommsMessage,
        how: Interrupted,
    ) -> Result<CommsMessage, Unsent> {
        tracing::warn!(message_id = %message.id, ?how, "the end of the lease cut an outbound send");
        if how == Interrupted::Lost {
            return Err(Unsent::Unknown);
        }
        message.status = "failed".to_owned();
        message.error = Some(UNCERTAIN.to_owned());
        self.finish(&message).await;
        Ok(message)
    }

    /// Stores how the send ended. A failure is logged and does not change the send's answer.
    async fn finish(&self, message: &CommsMessage) {
        let result = OutboundResult {
            status: if message.error.is_none() {
                "sent"
            } else {
                "failed"
            },
            error: message.error.clone(),
            platform_message_id: message.platform_message_id.clone(),
            metadata: message
                .metadata_json
                .as_object()
                .cloned()
                .unwrap_or_default(),
        };
        match finish_outbound(&self.pool, message.id, &result).await {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                message_id = %message.id,
                "an outbound result found no pending message"
            ),
            // The store error's own text can carry the destination and the platform id.
            Err(error) => tracing::error!(
                message_id = %message.id,
                sqlstate = sqlstate(&error),
                "could not store an outbound result"
            ),
        }
    }
}

/// Refuses once the pool gave up the lease this task started under. The task's own capture
/// outlives a revoke, and its transactions pass until the hub's epoch rises.
fn still_leased(pool: &Pool) -> Result<(), StoreError> {
    let started_leased =
        FenceCapture::current_for(pool).is_some_and(|lease| lease.is_armed_for(pool));
    if started_leased && !pool.capture_fence().is_armed_for(pool) {
        return Err(TransactionError::Stale(StaleAuthority::revoked()).into());
    }
    Ok(())
}

/// The adapter call itself.
async fn call(
    channel: &ActiveChannel,
    outgoing: &Outgoing,
    id: Uuid,
) -> Result<Option<String>, &'static str> {
    let message = OutboundMessage {
        platform_destination: outgoing.destination.clone(),
        content: outgoing.content.clone(),
        content_type: outgoing.content_type.clone(),
        platform_thread_id: outgoing.thread.clone(),
        id: Some(id.to_string()),
        session_id: outgoing.session.map(|session| session.to_string()),
        metadata: outgoing.metadata.clone(),
    };
    let sent = match &outgoing.file {
        Some((file, bytes)) => {
            let attachment = OutboundAttachment {
                filename: file.filename.clone(),
                content_type: file.content_type.clone(),
                platform_url: None,
            };
            channel
                .adapter
                .send_attachment(&message, &attachment, bytes)
                .await
        }
        None => channel.adapter.outbound(&message).await,
    };
    sent.map_err(|error| failure(&error))
}

pub(super) fn sqlstate(error: &StoreError) -> Option<&str> {
    match error {
        StoreError::Read(error)
        | StoreError::Transaction(
            TransactionError::Server(error) | TransactionError::IndeterminateCommit(error),
        ) => error.code().map(|state| state.code()),
        _ => None,
    }
}

impl CommsSend for NativeSend {
    fn send<'a>(&'a self, request: &'a SendRequest) -> SendCall<'a> {
        Box::pin(async move {
            // Before the channel: the end of a lease also takes its channels away.
            if !self.is_open() {
                return Err(SendError::Raised(STOPPING.to_owned()));
            }
            let (SendRequest::Message { channel_name, .. }
            | SendRequest::Proactive { channel_name, .. }) = request;
            let not_found = || {
                SendOutcome::NotFound(format!("Channel '{channel_name}' not found or not active"))
            };
            let Some(channel) = self.channel(channel_name) else {
                return Ok(not_found());
            };
            let outgoing = match request {
                SendRequest::Message {
                    content,
                    session_id,
                    metadata,
                    callback_project_id,
                    ..
                } => self
                    .prepare(
                        &channel.config,
                        session_id.as_deref(),
                        content,
                        metadata.clone().unwrap_or_default(),
                        None,
                    )
                    .await
                    .and_then(|mut outgoing| {
                        if let Some(ttl) = outgoing.metadata.get("callback_ttl_seconds") {
                            bounded_callback_ttl(ttl)
                                .map_err(|error| Unsent::Invalid(error.to_string()))?;
                        }
                        if let Some(project) = callback_project_id
                            && outgoing.metadata.contains_key("inline_keyboard")
                        {
                            outgoing.metadata.insert(
                                "callback_project_id".to_owned(),
                                Value::String(project.clone()),
                            );
                        }
                        Ok(outgoing)
                    }),
                SendRequest::Proactive {
                    conversation_id,
                    content,
                    content_type,
                    ..
                } => {
                    let metadata = Map::from_iter([(
                        "platform_destination".to_owned(),
                        Value::String(conversation_id.clone()),
                    )]);
                    Ok(Outgoing {
                        content_type: content_type.clone(),
                        proactive: true,
                        ..Outgoing::text(content, None, metadata, None)
                    })
                }
            };
            let proactive = matches!(request, SendRequest::Proactive { .. });
            let sent = match outgoing {
                Ok(outgoing) => self.deliver(channel, outgoing).await,
                Err(unsent) => Err(unsent),
            };
            let invalid = |error: String| {
                Ok(SendOutcome::Invalid {
                    error,
                    error_type: "ValueError".to_owned(),
                })
            };
            match sent {
                Ok(message) if proactive && message.error.as_deref() == Some(UNSUPPORTED) => {
                    invalid(format!(
                        "Channel '{channel_name}' does not support proactive messaging"
                    ))
                }
                Ok(message) => {
                    let mut fields = match serde_json::to_value(&message) {
                        Ok(Value::Object(fields)) => fields,
                        _ => Map::new(),
                    };
                    fields.insert(
                        "created_at".to_owned(),
                        Value::String(message.python_created_at()),
                    );
                    Ok(if message.status == "sent" {
                        SendOutcome::Sent(fields)
                    } else {
                        SendOutcome::Failed {
                            message: fields,
                            error: message.error,
                        }
                    })
                }
                Err(Unsent::Invalid(error)) => invalid(error),
                Err(Unsent::Inactive) => Ok(not_found()),
                Err(Unsent::NotRecorded) => Err(SendError::Raised(NOT_RECORDED.to_owned())),
                Err(Unsent::Unavailable) => Err(SendError::Unavailable),
                Err(Unsent::Unknown) => Err(SendError::Unknown),
                Err(Unsent::Stopping) => Err(SendError::Raised(STOPPING.to_owned())),
            }
        })
    }
}
