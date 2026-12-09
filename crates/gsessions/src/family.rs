use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::request::Parts;
use chrono::Utc;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{ConfigEpoch, FamilyContext, FramePublisher};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::events::StatusEffects;
use crate::http;
use crate::model::isoformat;
use crate::mutate::{StatusSink, status_effect_sink};
use crate::ports::{DefinitionCapabilities, NativeTerminalRepairPort};
use crate::transcript_service::TranscriptHost;

/// Hands one op and its parameters to the Python worker. The daemon inserts it as a
/// context extension.
pub struct StatusWorker(pub Arc<dyn Fn(&'static str, Value) + Send + Sync>);

/// What every Sessions operation needs from the daemon that serves it.
#[derive(Clone)]
pub struct SessionServices {
    pool: Arc<Pool>,
    home: PathBuf,
    sink: StatusSink,
    repair: Option<Arc<NativeTerminalRepairPort>>,
    transcripts: Option<Arc<TranscriptHost>>,
    config: watch::Receiver<ConfigEpoch>,
}

impl SessionServices {
    pub fn from_context(ctx: &FamilyContext) -> Option<Self> {
        let pool = ctx.serve_pool()?;
        let publisher = ctx.publisher();
        let publish: StatusSink =
            Arc::new(move |effects| publish_session_event(publisher.as_ref(), &effects));
        let sink = match ctx.extension::<StatusWorker>() {
            Some(worker) => status_effect_sink(publish, move |op, params| (worker.0)(op, params)),
            None => publish,
        };
        Some(Self {
            pool,
            home: ctx.home().to_path_buf(),
            sink,
            repair: ctx.extension::<NativeTerminalRepairPort>(),
            transcripts: ctx.extension::<TranscriptHost>(),
            config: ctx.subscribe_config(),
        })
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn sink(&self) -> StatusSink {
        Arc::clone(&self.sink)
    }

    /// `None` until the terminal owner publishes it.
    pub(crate) fn terminal_repair(&self) -> Option<&NativeTerminalRepairPort> {
        self.repair.as_deref()
    }

    /// `None` until the daemon inserts the transcript host.
    pub(crate) fn transcripts(&self) -> Option<Arc<TranscriptHost>> {
        self.transcripts.clone()
    }

    /// The configuration published now.
    pub(crate) fn config_epoch(&self) -> ConfigEpoch {
        self.config.borrow().clone()
    }
}

/// Python's `session_event` broadcast. A subscriber missing it reloads the row, so a
/// refused publish is not an error.
fn publish_session_event(publisher: &dyn FramePublisher, effects: &StatusEffects) {
    if effects.event.is_empty() {
        return;
    }
    let mut message = json!({
        "type": "session_event",
        "event": effects.event,
        "session_id": effects.session_id,
        "timestamp": isoformat(&Utc::now()),
    });
    // Python reads the project from the row, which a deletion has removed.
    if effects.event != "session_deleted" {
        message["project_id"] = json!(effects.project_id);
    }
    let frame = message.to_string();
    let _ = publisher.publish_frames(&message, vec![frame]);
}

/// The daemon state the Sessions routes are mounted on.
pub trait SessionsHost: Clone + Send + Sync + 'static {
    /// `None` without a serve pool.
    fn session_services(&self) -> Option<SessionServices>;

    /// The installed agent definitions, `None` without a serve pool.
    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>>;

    /// Whether the request carries the operator's recovery key from this machine, whatever
    /// other credential it also carries.
    fn presents_recovery_key(&self, parts: &Parts) -> bool;
}

/// Process-local binding, initialized by the family startup hook.
#[derive(Default)]
pub struct SessionsFamily {
    services: OnceLock<SessionServices>,
}

pub static SESSIONS: SessionsFamily = SessionsFamily {
    services: OnceLock::new(),
};

impl SessionsFamily {
    pub fn services(&self) -> Option<&SessionServices> {
        self.services.get()
    }
}

impl<S: SessionsHost> RouteFamily<S> for SessionsFamily {
    fn name(&self) -> &'static str {
        "sessions"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/sessions"]
    }

    fn router(&self) -> Router<S> {
        http::router()
    }

    fn claims(&self, parts: &Parts) -> bool {
        http::claims(parts)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(services) = SessionServices::from_context(ctx) {
                self.services.get_or_init(|| services);
            }
            Ok(())
        })
    }
}
