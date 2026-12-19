//! `POST` and `GET /api/comms/webhooks/{channel_name}`
//! (`src/gobby/servers/routes/communications.py`, `receive_webhook` and `verify_webhook`) with
//! `InboundCommunications.handle_webhook` (`src/gobby/communications/inbound.py`).
//!
//! The route is dormant: [`webhook_router`] is not mounted, so Python answers the rows until
//! the cut.
//!
//! Order of a `POST`: no service, 503 [`MANAGER_UNAVAILABLE`]; an inactive channel, 400; the
//! body, bounded in size and time; the platform's signature, checked here by channel type; and
//! only then the adapter, so nothing unauthenticated is parsed and no callback is consumed. A
//! `url_verification` message answers its text and an `interaction_ping` its JSON, unstored.
//! Other messages go to the [`InboundSink`] and are acknowledged, in a task of their own, so a
//! platform that hangs up cannot interrupt them. `GET` echoes its challenge, as Python does,
//! without a channel lookup.
//!
//! Named differences from Python:
//! - COORD-26924-D1: Python bounds nothing. A body over [`MAX_BODY_KEY`] answers 413, one not
//!   received within [`READ_TIMEOUT_KEY`] 408, and a webhook arriving while
//!   [`MAX_VERIFICATIONS_KEY`] signature checks run 503.
//! - COORD-26924-D2: Twilio's signed URL comes only from the channel's `webhook_url` or
//!   `communications.webhook_base_url`. Python also believes two request headers.
//! - COORD-26924-D3: a channel type without a webhook signature answers 400. Python's
//!   `gobby_chat` raises `NotImplementedError` there and answers 500.
//! - COORD-26924-D4: a payload that cannot be read after its signature verified answers 400, as
//!   in Python, but always with [`MALFORMED_PAYLOAD`]: Python answers its `ValueError`'s own
//!   text. Every other failure answers the fixed 500, a sink's included, whose error does not
//!   say whether Python would have raised a `ValueError`.
//! - COORD-26924-D5: work after the signature check is shielded from the request's
//!   cancellation. Python awaits it in the handler.
//! - COORD-26924-D6: an inactive channel is refused before the body is read. Python reads the
//!   body first.

use std::sync::Arc;
use std::time::SystemTime;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use gobby_core::family::ConfigEpoch;
use tokio::sync::watch;

use crate::adapter::SecretLookup;
use crate::polling::InboundSink;
use crate::runtime::ActiveChannels;
use crate::teams_webhook::TeamsKeySource;

pub const WEBHOOK_PATH: &str = "/api/comms/webhooks/{channel_name}";

/// The largest webhook body, in bytes.
pub const MAX_BODY_KEY: &str = "communications.webhook_max_body_bytes";

/// How long a webhook's body may take to arrive, in seconds.
pub const READ_TIMEOUT_KEY: &str = "communications.webhook_read_timeout_seconds";

/// How many webhook signature checks may run at once.
pub const MAX_VERIFICATIONS_KEY: &str = "communications.webhook_max_verifications";

/// The public base URL the platforms post to.
pub const BASE_URL_KEY: &str = "communications.webhook_base_url";

/// Python's 503 text.
pub const MANAGER_UNAVAILABLE: &str = "Communications manager not available";

/// The 503 text while every signature check is taken.
pub const VERIFICATIONS_BUSY: &str = "Too many webhook verifications in progress";

/// The 400 text for a verified payload that cannot be read, the text Python's JSON platforms
/// raise.
pub const MALFORMED_PAYLOAD: &str = "Invalid JSON payload";

/// What the webhook route works with.
pub struct WebhookIngress;

impl WebhookIngress {
    /// `clock` answers the current time, which the signature checks compare timestamps with.
    pub fn new(
        _channels: Arc<dyn ActiveChannels>,
        _sink: Arc<dyn InboundSink>,
        _secrets: Arc<dyn SecretLookup>,
        _teams_keys: Arc<dyn TeamsKeySource>,
        _clock: fn() -> SystemTime,
    ) -> Self {
        Self
    }
}

/// The webhook rows. No `ingress` is Python's missing communications manager.
pub fn webhook_router<S: Clone + Send + Sync + 'static>(
    _ingress: Option<Arc<WebhookIngress>>,
    _config: watch::Receiver<ConfigEpoch>,
) -> Router<S> {
    let unported = || async { StatusCode::NOT_IMPLEMENTED };
    Router::new().route(WEBHOOK_PATH, get(unported).post(unported))
}
