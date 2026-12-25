//! Native attachment delivery: download and resend of a stored inbound attachment, and the
//! shared send of a caller-named file, each over admitted bytes only.
//!
//! Download and resend read via [`AttachmentRoot::read_snapshot`] (consumer, direction, cap,
//! digest; the parent's channel is only compared, S3); the send reads the admitted file once
//! via the held no-follow walk ([`open_admitted`]), all on blocking threads. Destination:
//! `metadata.platform_destination`, else `default_destination` (L13); SMS and Teams take no
//! local bytes (L5). No outbound row (R3): the provider call is the commit point. Fixed texts
//! only; no error or log line carries a path, a digest or provider text.

use std::fmt;
use std::sync::Arc;

use gobby_comms::adapter::{AdapterError, OutboundAttachment, OutboundMessage};
use gobby_comms::attachment_send::roots::{AttachmentScope, admit_attachment_path, open_admitted};
use gobby_comms::attachment_send::{
    AttachmentCall, AttachmentOutcome, AttachmentSend, AttachmentSendRequest, SendError,
    attachment_cap, guess_content_type,
};
use gobby_comms::inbound::files::{AttachmentRecord, AttachmentRoot};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::store;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::outbound::NativeSend;

/// The public refusal for an attachment that is not delivered: no record, a bad digest, a
/// consumer that is not the parent's channel, a refused path, or no destination. Fixed text,
/// so no path, digest or provider detail reaches the caller.
pub const ATTACHMENT_UNAVAILABLE: &str = gobby_comms::attachment_send::ATTACHMENT_UNAVAILABLE;

/// The public answer when the provider refuses a send. Fixed text: the provider's own text
/// is never answered.
pub const ATTACHMENT_SEND_FAILED: &str = "Attachment send failed";

/// The public answer when a send's rows could not be stored, so nothing was sent. Fixed text.
pub const ATTACHMENT_NOT_RECORDED: &str =
    "The attachment could not be recorded, so it was not sent";

const NOT_COMPOSED: &str = "attachment delivery is not composed";

/// Channel types that take no local bytes (L5): Twilio sends a public URL; Teams sends none.
const NO_LOCAL_BYTES: [&str; 2] = ["sms", "teams"];

/// What delivery needs from the daemon.
pub struct DeliveryParts {
    pub pool: Arc<Pool>,
    /// Connected channels by name: the destination's configuration and adapter.
    pub channels: Arc<dyn ActiveChannels>,
    /// The inbound attachment root that download and resend read from.
    pub files: Arc<AttachmentRoot>,
    /// The active configuration, for the attachment cap.
    pub config: watch::Receiver<ConfigEpoch>,
    /// This machine's id, for path admission.
    pub machine_id: String,
}

/// Where a send goes. It names the destination only and carries no authority to read the
/// attachment it sends.
#[derive(Debug, Clone, PartialEq)]
pub struct Destination {
    /// The destination channel's name.
    pub channel: String,
    /// Per-send options, such as an explicit `platform_destination`.
    pub metadata: Map<String, Value>,
    /// The message text sent with the attachment.
    pub caption: String,
}

/// Why an attachment was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryError {
    /// Refused before the provider was called; answered as [`ATTACHMENT_UNAVAILABLE`].
    Refused,
    /// The provider was called and refused; answered as [`ATTACHMENT_SEND_FAILED`].
    ProviderRefused,
    /// The pending rows could not be stored, so the provider was not called; answered as
    /// [`ATTACHMENT_NOT_RECORDED`].
    NotRecorded,
    /// Delivery is not composed in this build.
    NotComposed,
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused => ATTACHMENT_UNAVAILABLE,
            Self::ProviderRefused => ATTACHMENT_SEND_FAILED,
            Self::NotRecorded => ATTACHMENT_NOT_RECORDED,
            Self::NotComposed => NOT_COMPOSED,
        })
    }
}

impl std::error::Error for DeliveryError {}

/// A stored inbound attachment's row: what `read_snapshot` checks, and how it was named.
struct StoredFile {
    record: AttachmentRecord,
    filename: String,
    content_type: String,
}

/// A connected destination channel and the platform destination a send goes to.
struct Target {
    channel: ActiveChannel,
    platform_destination: String,
}

struct Outgoing<'a> {
    id: Uuid,
    bytes: &'a [u8],
    filename: String,
    content_type: String,
    caption: &'a str,
    session_id: Option<String>,
    metadata: &'a Map<String, Value>,
}

/// Download, resend and the shared send over one set of parts.
pub struct AttachmentDelivery {
    parts: DeliveryParts,
}

impl AttachmentDelivery {
    pub fn new(parts: DeliveryParts) -> Self {
        Self { parts }
    }

    /// Delivery whose sends go through `sender`, the owner that text sends use too.
    pub fn with_sender(parts: DeliveryParts, _sender: NativeSend) -> Self {
        Self::new(parts)
    }

    /// The verified bytes of a stored inbound attachment, for a consumer acting for
    /// `consumer_channel`. The caller layer supplies that channel from its own admission.
    pub async fn download(
        &self,
        consumer_channel: Uuid,
        attachment_id: Uuid,
    ) -> Result<Vec<u8>, DeliveryError> {
        let (bytes, _) = self.stored(consumer_channel, attachment_id).await?;
        Ok(bytes)
    }

    /// Sends a stored inbound attachment's verified bytes to `destination`, for a consumer
    /// acting for `consumer_channel`. Answers the platform message id.
    pub async fn resend(
        &self,
        consumer_channel: Uuid,
        attachment_id: Uuid,
        destination: &Destination,
    ) -> Result<Option<String>, DeliveryError> {
        let (bytes, stored) = self.stored(consumer_channel, attachment_id).await?;
        let target = self.target(&destination.channel, &destination.metadata)?;
        let outgoing = Outgoing {
            id: Uuid::new_v4(),
            bytes: &bytes,
            filename: stored.filename,
            content_type: stored.content_type,
            caption: &destination.caption,
            session_id: None,
            metadata: &destination.metadata,
        };
        self.deliver(&target, &outgoing).await
    }

    /// Sends the admitted bytes of a caller-named file to `destination`. Answers the
    /// platform message id.
    pub async fn send(
        &self,
        scope: &AttachmentScope<'_>,
        file_path: &str,
        destination: &Destination,
    ) -> Result<Option<String>, DeliveryError> {
        let target = self.target(&destination.channel, &destination.metadata)?;
        let cap = self.cap()?;
        // Admission runs on this machine, whatever machine the scope names.
        let scope = AttachmentScope {
            machine_id: &self.parts.machine_id,
            ..*scope
        };
        let admitted = admit_attachment_path(&self.parts.pool, &scope, file_path)
            .await
            .map_err(|_| DeliveryError::Refused)?;
        let filename = admitted
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bytes = open_admitted(admitted, cap)
            .await
            .map_err(|_| DeliveryError::Refused)?;
        let outgoing = Outgoing {
            id: Uuid::new_v4(),
            bytes: &bytes,
            content_type: guess_content_type(&filename).to_owned(),
            filename,
            caption: &destination.caption,
            session_id: None,
            metadata: &destination.metadata,
        };
        self.deliver(&target, &outgoing).await
    }

    fn cap(&self) -> Result<u64, DeliveryError> {
        attachment_cap(&self.parts.config.borrow()).ok_or(DeliveryError::Refused)
    }

    fn channel(&self, name: &str) -> Option<ActiveChannel> {
        self.parts
            .channels
            .active_channel(name)
            .filter(|channel| channel.config.enabled)
    }

    fn target(&self, name: &str, metadata: &Map<String, Value>) -> Result<Target, DeliveryError> {
        let channel = self.channel(name).ok_or(DeliveryError::Refused)?;
        target_of(channel, metadata)
    }

    /// The stored attachment's verified bytes and row, read for `consumer_channel`.
    async fn stored(
        &self,
        consumer_channel: Uuid,
        attachment_id: Uuid,
    ) -> Result<(Vec<u8>, StoredFile), DeliveryError> {
        let cap = self.cap()?;
        let stored = self
            .load(attachment_id)
            .await
            .ok_or(DeliveryError::Refused)?;
        let parent = store::get_message(&self.parts.pool, stored.record.message_id)
            .await
            .ok()
            .flatten()
            .ok_or(DeliveryError::Refused)?;
        let (files, record) = (Arc::clone(&self.parts.files), stored.record.clone());
        let bytes = tokio::task::spawn_blocking(move || {
            files.read_snapshot(&record, &parent, consumer_channel, cap)
        })
        .await
        .map_err(|_| DeliveryError::Refused)?
        .map_err(|_| DeliveryError::Refused)?;
        Ok((bytes, stored))
    }

    /// The attachment row `id`, read-only; `None` when it is absent or unreadable.
    async fn load(&self, id: Uuid) -> Option<StoredFile> {
        let client = self.parts.pool.get().await.ok()?;
        let row = client
            .query_opt(
                "SELECT message_id, filename, content_type, local_path, size_bytes \
                 FROM comms_attachments WHERE id = $1",
                &[&id],
            )
            .await
            .ok()??;
        let size = row.try_get::<_, Option<i32>>(4).ok()??;
        Some(StoredFile {
            record: AttachmentRecord {
                id,
                message_id: row.try_get(0).ok()?,
                local_path: row.try_get::<_, Option<String>>(3).ok()??,
                size_bytes: u64::try_from(size).ok()?,
            },
            filename: row
                .try_get::<_, Option<String>>(1)
                .ok()?
                .unwrap_or_default(),
            content_type: row
                .try_get::<_, Option<String>>(2)
                .ok()?
                .filter(|kind| !kind.is_empty())
                .unwrap_or_else(|| "application/octet-stream".to_owned()),
        })
    }

    /// The provider call: the commit point. A failure logs its kind only.
    async fn deliver(
        &self,
        target: &Target,
        outgoing: &Outgoing<'_>,
    ) -> Result<Option<String>, DeliveryError> {
        let message = OutboundMessage {
            platform_destination: target.platform_destination.clone(),
            content: outgoing.caption.to_owned(),
            content_type: "attachment".to_owned(),
            platform_thread_id: thread_id(outgoing.metadata),
            id: Some(outgoing.id.to_string()),
            session_id: outgoing.session_id.clone(),
            metadata: outgoing.metadata.clone(),
        };
        let attachment = OutboundAttachment {
            filename: outgoing.filename.clone(),
            content_type: outgoing.content_type.clone(),
            platform_url: None,
        };
        target
            .channel
            .adapter
            .send_attachment(&message, &attachment, outgoing.bytes)
            .await
            .map_err(|error| {
                tracing::warn!(
                    kind = error_kind(&error),
                    channel_type = %target.channel.config.channel_type,
                    "attachment send refused by the provider"
                );
                DeliveryError::ProviderRefused
            })
    }
}

/// `channel` as a destination for local bytes, with its platform destination (L5, L13).
fn target_of(
    channel: ActiveChannel,
    metadata: &Map<String, Value>,
) -> Result<Target, DeliveryError> {
    if NO_LOCAL_BYTES.contains(&channel.config.channel_type.as_str()) {
        return Err(DeliveryError::Refused);
    }
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let platform_destination = text(metadata.get("platform_destination"))
        .or_else(|| text(channel.config.config_json.get("default_destination")))
        .ok_or(DeliveryError::Refused)?;
    Ok(Target {
        channel,
        platform_destination,
    })
}

/// Python's explicit `metadata["thread_id"]`: a stripped, non-empty text, else none.
fn thread_id(metadata: &Map<String, Value>) -> Option<String> {
    metadata
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|thread| !thread.is_empty())
        .map(str::to_owned)
}

fn error_kind(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::Config(_) => "config",
        AdapterError::Platform(_) => "platform",
        AdapterError::Transient(_) => "transient",
        AdapterError::Malformed => "malformed",
        AdapterError::Unsupported => "unsupported",
    }
}

/// The attachment tools' send seam over [`AttachmentDelivery`].
pub struct DeliverySend {
    delivery: Arc<AttachmentDelivery>,
}

impl DeliverySend {
    pub fn new(delivery: Arc<AttachmentDelivery>) -> Self {
        Self { delivery }
    }
}

impl AttachmentSend for DeliverySend {
    fn send_attachment<'a>(&'a self, request: &'a AttachmentSendRequest) -> AttachmentCall<'a> {
        Box::pin(async move {
            let delivery = &self.delivery;
            let name = &request.channel_name;
            let Some(channel) = delivery.channel(name) else {
                return Ok(AttachmentOutcome::NotFound(format!(
                    "Channel '{name}' not found or not active"
                )));
            };
            let metadata = request.metadata.clone().unwrap_or_default();
            let target = target_of(channel, &metadata).map_err(raised)?;
            let filename = request
                .filename
                .clone()
                .filter(|filename| !filename.is_empty())
                .unwrap_or_else(|| request.source_name.clone());
            let outgoing = Outgoing {
                id: Uuid::new_v4(),
                bytes: &request.bytes,
                filename,
                content_type: request.content_type.clone(),
                caption: &request.caption,
                session_id: request.session_id.clone(),
                metadata: &metadata,
            };
            let platform_id = delivery.deliver(&target, &outgoing).await.map_err(raised)?;
            Ok(sent(&outgoing, platform_id))
        })
    }

    fn max_bytes(&self) -> Option<u64> {
        attachment_cap(&self.delivery.parts.config.borrow())
    }
}

fn raised(error: DeliveryError) -> SendError {
    SendError::Raised(error.to_string())
}

/// A provider-accepted send. No row exists until A8-G2 (R3), so every row id is null.
fn sent(outgoing: &Outgoing<'_>, platform_id: Option<String>) -> AttachmentOutcome {
    let object = |value: Value| match value {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    AttachmentOutcome::Sent {
        message: object(json!({
            "id": null,
            "status": "sent",
            "platform_message_id": platform_id,
            "content": outgoing.caption,
            "error": null,
        })),
        attachment: object(json!({
            "id": null,
            "message_id": null,
            "filename": outgoing.filename,
            "content_type": outgoing.content_type,
            "size_bytes": outgoing.bytes.len(),
            "platform_url": null,
        })),
    }
}
