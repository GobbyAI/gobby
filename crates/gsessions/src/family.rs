use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::request::Parts;
use chrono::Utc;
use gobby_core::admission::BrowserScope;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::websocket::WsFamilyPorts;
use gobby_core::family::{ConfigEpoch, FamilyContext, FramePublisher};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::activity_pulse::ActivityPulse;
use crate::browser::SessionsScope;
use crate::composer::ComposerReleasePort;
use crate::events::StatusEffects;
use crate::hook_rows::{HookMutationScope, HookRows};
use crate::http;
use crate::model::isoformat;
use crate::mutate::{StatusSink, status_effect_sink};
use crate::owner::{OwnerChannel, OwnerChannelPort};
use crate::ports::{
    DefinitionCapabilities, NativeTerminalRepairPort, SessionTerminalsPort, SummaryJoinPort,
    SummaryModel, SummaryModelPort,
};
use crate::refs::python_uuid;
use crate::stop_ws::StopWebSocket;
use crate::summaries::SummaryFlights;
use crate::transcript_service::TranscriptHost;

/// Hands one op and its parameters to the Python worker. The daemon inserts it as a
/// context extension.
pub struct StatusWorker(pub Arc<dyn Fn(&'static str, Value) + Send + Sync>);

/// Where the daemon's status changes go: each effect is published as a session event and,
/// when the daemon bound a [`StatusWorker`], a transition is handed to the worker as well.
pub fn status_sink(ctx: &FamilyContext) -> StatusSink {
    status_sink_from(ctx.publisher(), ctx.extension(), ctx.extension())
}

/// [`status_sink`] over its parts: the publisher, the bound worker and the activity pulse.
pub fn status_sink_from(
    publisher: Arc<dyn FramePublisher>,
    worker: Option<Arc<StatusWorker>>,
    pulse: Option<Arc<ActivityPulse>>,
) -> StatusSink {
    let publish: StatusSink =
        Arc::new(move |effects| publish_session_event(publisher.as_ref(), &effects));
    let sink = match worker {
        Some(worker) => status_effect_sink(publish, move |op, params| (worker.0)(op, params)),
        None => publish,
    };
    let Some(pulse) = pulse else {
        return sink;
    };
    Arc::new(move |effects| {
        let fence = effects
            .transition
            .as_ref()
            .and_then(|transition| transition.pulse_fence);
        let session_id = effects.session_id;
        sink(effects);
        if let Some(fence) = fence {
            pulse.remove_before(&session_id.to_string(), fence);
        }
    })
}

/// What every Sessions operation needs from the daemon that serves it.
#[derive(Clone)]
pub struct SessionServices {
    pool: Arc<Pool>,
    home: PathBuf,
    sink: StatusSink,
    repair: Option<Arc<NativeTerminalRepairPort>>,
    transcripts: Option<Arc<TranscriptHost>>,
    config: watch::Receiver<ConfigEpoch>,
    composer_release: Option<Arc<ComposerReleasePort>>,
    publisher: Arc<dyn FramePublisher>,
    summary_model: Option<Arc<SummaryModelPort>>,
    summary_join: Option<Arc<SummaryJoinPort>>,
    owner_channel: Option<Arc<OwnerChannelPort>>,
    summary_flights: Arc<SummaryFlights>,
    terminals: Option<Arc<SessionTerminalsPort>>,
    reads: Option<Arc<http::ReadServices>>,
}

impl SessionServices {
    pub fn from_context(ctx: &FamilyContext) -> Option<Self> {
        let pool = ctx.serve_pool()?;
        Some(Self {
            pool,
            home: ctx.home().to_path_buf(),
            sink: status_sink(ctx),
            repair: ctx.extension::<NativeTerminalRepairPort>(),
            transcripts: ctx.extension::<TranscriptHost>(),
            config: ctx.subscribe_config(),
            composer_release: ctx.extension::<ComposerReleasePort>(),
            publisher: ctx.publisher(),
            summary_model: ctx.extension::<SummaryModelPort>(),
            summary_join: ctx.extension::<SummaryJoinPort>(),
            owner_channel: ctx.extension::<OwnerChannelPort>(),
            summary_flights: Arc::default(),
            terminals: ctx.extension::<SessionTerminalsPort>(),
            reads: ctx.extension::<http::ReadServices>(),
        })
    }

    /// What the usage, detail, changes and diff reads serve from.
    pub(crate) fn reads(&self) -> Option<Arc<http::ReadServices>> {
        self.reads.clone()
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn pool_handle(&self) -> Arc<Pool> {
        Arc::clone(&self.pool)
    }

    /// This machine's identity; a nil or unreadable one reads as unknown.
    pub(crate) fn local_machine(&self) -> Option<Uuid> {
        local_machine_at(&self.home)
    }

    /// The summary text model, `None` until the daemon inserts one.
    pub(crate) fn summary_model(&self) -> Option<Arc<dyn SummaryModel>> {
        self.summary_model.as_ref().map(|port| Arc::clone(&port.0))
    }

    /// The observer of summary single-flight joins, when one is inserted.
    pub(crate) fn summary_join(&self) -> Option<Arc<SummaryJoinPort>> {
        self.summary_join.clone()
    }

    /// The channel to a session's owning machine, `None` until the daemon inserts one.
    pub(crate) fn owner_channel(&self) -> Option<Arc<dyn OwnerChannel>> {
        self.owner_channel.as_ref().map(|port| Arc::clone(&port.0))
    }

    /// The summary generations this process is running, one per session.
    pub(crate) fn summary_flights(&self) -> Arc<SummaryFlights> {
        Arc::clone(&self.summary_flights)
    }

    pub fn sink(&self) -> StatusSink {
        Arc::clone(&self.sink)
    }

    /// Merge a verified operator's terminal metadata using the fenced session writer.
    pub async fn backfill_operator_terminal_context(
        &self,
        session_id: Uuid,
        project_id: Uuid,
        local_machine: Uuid,
        metadata: &Map<String, Value>,
    ) {
        let rows = HookRows::new(self.pool(), &self.sink, None, local_machine);
        let result = async {
            let Some(row) = rows
                .get(session_id)
                .await?
                .filter(|row| row.project_id == project_id)
            else {
                return Ok(None);
            };
            let scope = HookMutationScope {
                machine_id: row.machine_id,
                project_id,
            };
            rows.backfill_terminal_context_in_scope(session_id, scope, Some(metadata))
                .await
        }
        .await;
        if let Err(error) = result {
            tracing::debug!(%session_id, %error, "operator terminal context backfill failed");
        }
    }

    /// `None` until the terminal owner publishes it.
    pub(crate) fn terminal_repair(&self) -> Option<&NativeTerminalRepairPort> {
        self.repair.as_deref()
    }

    /// The terminal owner, `None` until the daemon binds one.
    pub fn terminals(&self) -> Option<Arc<SessionTerminalsPort>> {
        self.terminals.clone()
    }

    /// `None` until the daemon inserts the transcript host.
    pub(crate) fn transcripts(&self) -> Option<Arc<TranscriptHost>> {
        self.transcripts.clone()
    }

    /// The configuration published now.
    pub(crate) fn config_epoch(&self) -> ConfigEpoch {
        self.config.borrow().clone()
    }

    pub(crate) fn composer_release(&self) -> Option<&ComposerReleasePort> {
        self.composer_release.as_deref()
    }

    pub(crate) async fn stop_project_id(&self, session_id: &str) -> Option<Uuid> {
        let client = self.pool.get().await.ok()?;
        let row = client
            .query_opt(
                "SELECT project_id FROM sessions WHERE id = $1::text::uuid",
                &[&session_id],
            )
            .await
            .ok()??;
        row.try_get("project_id").ok()
    }

    pub(crate) fn publisher(&self) -> &dyn FramePublisher {
        self.publisher.as_ref()
    }

    pub(crate) async fn publish_stop_event(&self, event: &str, session_id: &str) {
        let mut message = json!({
            "type": "session_event",
            "event": event,
            "session_id": session_id,
            "timestamp": isoformat(&Utc::now()),
        });
        if let Some(project_id) = self.stop_project_id(session_id).await {
            message["project_id"] = json!(project_id);
        }
        publish_frame(self.publisher.as_ref(), &message);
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
    publish_frame(publisher, &message);
}

/// The machine identity stored in `home`, as Python reads it; `None` when it is unset.
pub(crate) fn local_machine_at(home: &Path) -> Option<Uuid> {
    read_machine_id_from_home(home)
        .ok()
        .and_then(|machine| python_uuid(machine.trim()))
        .filter(|machine| !machine.is_nil())
}

pub(crate) fn publish_frame(publisher: &dyn FramePublisher, message: &Value) {
    let _ = publisher.publish_frames(message, vec![message.to_string()]);
}

/// The daemon state the Sessions routes are mounted on.
pub trait SessionsHost: Clone + Send + Sync + 'static {
    /// `None` without a serve pool.
    fn session_services(&self) -> Option<SessionServices>;

    /// The installed agent definitions, `None` without a serve pool.
    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>>;

    /// Verify the configured machine bearer of an admitted API-key caller.
    fn proves_operator_variable_write<'a>(&'a self, _parts: &'a Parts) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    /// Verify the configured machine bearer and an observed loopback peer for deletion.
    fn proves_operator_session_delete<'a>(&'a self, _parts: &'a Parts) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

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

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&SessionsScope)
    }

    fn websocket(&self, state: &S) -> WsFamilyPorts {
        let Some(services) = state.session_services() else {
            return WsFamilyPorts::default();
        };
        WsFamilyPorts {
            claims: Some(Arc::new(StopWebSocket(services))),
            ..WsFamilyPorts::default()
        }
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

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta};
    use gobby_core::family::{ContextParts, Extensions, config_channel};

    use super::*;
    use crate::activity_pulse::next_pulse_order;
    use crate::events::StatusTransition;

    #[test]
    fn delayed_expiry_preserves_new_activity_for_the_same_session() {
        let pulse = ActivityPulse::default();
        let ordinary = Uuid::from_u128(1);
        let revived = Uuid::from_u128(2);
        let revived_key = revived.to_string();
        let project_id = Uuid::from_u128(3);
        let earlier = DateTime::UNIX_EPOCH;
        let fresh = earlier + TimeDelta::seconds(1);

        let worker_pulse = pulse.clone();
        let worker_key = revived_key.clone();
        let worker = StatusWorker(Arc::new(move |_, params| {
            if params["session_id"].as_str() == Some(worker_key.as_str()) {
                worker_pulse.record(&worker_key, fresh);
            }
        }));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        extensions.insert(pulse.clone());
        extensions.insert(worker);
        let sink = status_sink(&FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: PathBuf::new(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        let expiry = |session_id| StatusEffects {
            session_id,
            project_id,
            event: "session_updated",
            transition: Some(StatusTransition {
                session_id,
                project_id,
                agent_run_id: None,
                status: "expired".to_owned(),
                transitioned_at: fresh,
                seq_num: None,
                source: "synthetic".to_owned(),
                session_ref: None,
                pulse_fence: Some(next_pulse_order()),
            }),
        };

        let ordinary_key = ordinary.to_string();
        pulse.record(&ordinary_key, earlier);
        sink(expiry(ordinary));
        assert_eq!(pulse.last(&ordinary_key), None);

        pulse.record(&revived_key, earlier);
        // The worker records the revived session before the expiry observer resumes.
        sink(expiry(revived));
        assert_eq!(pulse.last(&revived_key), Some(fresh));
    }
}
