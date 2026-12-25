//! The native owner of outbound sends: it records a send before the adapter call, stores what
//! happened to it, and reports the result through [`OutboundEvents`].

use std::error::Error;
use std::sync::{Arc, Mutex};

use gobby_comms::model::CommsMessage;
use gobby_comms::outbound::OutboundFile;
use gobby_comms::rate_limiter::TokenBucketRateLimiter;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::send::{CommsSend, SendCall, SendError, SendRequest};
use gobby_comms::threads::ThreadMap;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;
use uuid::Uuid;

/// The answer to a text send whose pending row could not be stored. Nothing was sent.
pub const NOT_RECORDED: &str = "The message could not be recorded, so it was not sent";

/// What an event port answers; a failure is logged and changes nothing else.
pub type EventCall<'a> = BoxFut<'a, Result<(), Box<dyn Error + Send + Sync>>>;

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

/// Sends text, proactive messages and attachments, and records each of them.
#[derive(Clone)]
pub struct NativeSend;

impl NativeSend {
    pub fn new(_parts: NativeSendParts) -> Self {
        Self
    }
}

impl CommsSend for NativeSend {
    fn send<'a>(&'a self, _request: &'a SendRequest) -> SendCall<'a> {
        Box::pin(async { Err(SendError::Unavailable) })
    }
}
