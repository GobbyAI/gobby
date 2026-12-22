//! Native attachment delivery: download and resend of a stored inbound attachment, and the
//! shared send of a caller-named file, each over admitted bytes only.
//!
//! Not composed yet: every entry answers [`DeliveryError::NotComposed`].

use std::fmt;
use std::sync::Arc;

use gobby_comms::attachment_send::roots::AttachmentScope;
use gobby_comms::attachment_send::{
    AttachmentCall, AttachmentSend, AttachmentSendRequest, SendError,
};
use gobby_comms::inbound::files::AttachmentRoot;
use gobby_comms::runtime::ActiveChannels;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

/// The public refusal for an attachment that is not delivered: no record, a bad digest, a
/// consumer that is not the parent's channel, a refused path, or no destination. Fixed text,
/// so no path, digest or provider detail reaches the caller.
pub const ATTACHMENT_UNAVAILABLE: &str = "Attachment is unavailable";

/// The public answer when the provider refuses a send. Fixed text: the provider's own text
/// is never answered.
pub const ATTACHMENT_SEND_FAILED: &str = "Attachment send failed";

const NOT_COMPOSED: &str = "attachment delivery is not composed";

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
    /// Delivery is not composed in this build.
    NotComposed,
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused => ATTACHMENT_UNAVAILABLE,
            Self::ProviderRefused => ATTACHMENT_SEND_FAILED,
            Self::NotComposed => NOT_COMPOSED,
        })
    }
}

impl std::error::Error for DeliveryError {}

/// Download, resend and the shared send over one set of parts.
pub struct AttachmentDelivery {
    parts: DeliveryParts,
}

impl AttachmentDelivery {
    pub fn new(parts: DeliveryParts) -> Self {
        Self { parts }
    }

    /// The verified bytes of a stored inbound attachment, for a consumer acting for
    /// `consumer_channel`. The caller layer supplies that channel from its own admission.
    pub async fn download(
        &self,
        consumer_channel: Uuid,
        attachment_id: Uuid,
    ) -> Result<Vec<u8>, DeliveryError> {
        let _ = (&self.parts, consumer_channel, attachment_id);
        Err(DeliveryError::NotComposed)
    }

    /// Sends a stored inbound attachment's verified bytes to `destination`, for a consumer
    /// acting for `consumer_channel`. Answers the platform message id.
    pub async fn resend(
        &self,
        consumer_channel: Uuid,
        attachment_id: Uuid,
        destination: &Destination,
    ) -> Result<Option<String>, DeliveryError> {
        let _ = (&self.parts, consumer_channel, attachment_id, destination);
        Err(DeliveryError::NotComposed)
    }

    /// Sends the admitted bytes of a caller-named file to `destination`. Answers the
    /// platform message id.
    pub async fn send(
        &self,
        scope: &AttachmentScope<'_>,
        file_path: &str,
        destination: &Destination,
    ) -> Result<Option<String>, DeliveryError> {
        let _ = (&self.parts, scope, file_path, destination);
        Err(DeliveryError::NotComposed)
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
        let _ = (&self.delivery, request);
        Box::pin(async { Err(SendError::Raised(NOT_COMPOSED.to_owned())) })
    }
}
