//! Droid chat transport remains unavailable in the default host until activation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::connect_task::{ConnectCancel, ConnectTask};
use super::{Callbacks, ProviderHost, StopOutcome, UNAVAILABLE, launch::ProviderLaunch};
use crate::turn_output::{TurnOutput, TurnStreamError};
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnRequest, TurnSession};

mod permissions;
mod stream;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
mod transport;
mod wire;

use transport::{Connection, Connector};

#[derive(Default)]
pub(super) struct Host {
    connector: Option<Arc<Connector>>,
    sessions: Mutex<HashMap<TurnIdentity, Arc<Slot>>>,
}

struct Slot {
    state: AsyncMutex<Session>,
    cancel: ConnectCancel,
    serving_stop: ConnectCancel,
}

impl Slot {
    async fn lock(&self) -> tokio::sync::MutexGuard<'_, Session> {
        self.state.lock().await
    }
}

struct Session {
    launch: Arc<ProviderLaunch>,
    connection: Option<Connection>,
    connect: ConnectTask<Result<Connection, TurnStreamError>>,
    model: Option<String>,
    resume: Option<String>,
    persona_due: bool,
}

impl Host {
    async fn retire(
        &self,
        target: &TurnIdentity,
        deadline: Option<Instant>,
    ) -> Result<StopOutcome, String> {
        let Some(session) = self.session(target) else {
            return Ok(StopOutcome::AlreadyGone);
        };
        if deadline.is_some() {
            session.serving_stop.cancel();
        }
        session.cancel.cancel();
        let mut state = session.lock().await;
        state
            .collect_abandoned_connect()
            .await
            .map_err(|_| UNAVAILABLE)?;
        state.close(deadline).await.map_err(|_| UNAVAILABLE)?;
        self.forget(target, &session)?;
        Ok(StopOutcome::Stopped)
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    fn fixture(
        program: std::path::PathBuf,
        watchdog: std::path::PathBuf,
        sandbox: Option<gobby_core::acp::SandboxPrepare>,
    ) -> Self {
        Self {
            connector: Some(Arc::new(Connector {
                program,
                watchdog,
                sandbox,
                stop_failures: Default::default(),
            })),
            ..Self::default()
        }
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<Slot>> {
        self.sessions.lock().ok()?.get(target).cloned()
    }

    fn forget(&self, target: &TurnIdentity, session: &Arc<Slot>) -> Result<(), String> {
        let mut sessions = self.sessions.lock().map_err(|_| UNAVAILABLE)?;
        if sessions
            .get(target)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            sessions.remove(target);
        }
        Ok(())
    }
}

impl Session {
    async fn attach(
        &mut self,
        connector: &Arc<Connector>,
        target: &TurnIdentity,
        cancel: &ConnectCancel,
    ) -> Result<(), TurnStreamError> {
        if cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        self.collect_abandoned_connect().await?;
        if cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        if self.connection.as_mut().is_some_and(Connection::can_reuse) {
            return Ok(());
        }
        self.close(None).await?;
        let (connector, launch, target, signal) = (
            connector.clone(),
            self.launch.clone(),
            target.clone(),
            cancel.clone(),
        );
        self.connect
            .spawn(async move { connector.spawn(&launch, &target, &signal).await });
        let result = self
            .connect
            .join()
            .await
            .map_err(|_| TurnStreamError::Connection)?;
        let connection = self
            .connection
            .insert(result.ok_or(TurnStreamError::Connection)??);
        let initialized = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TurnStreamError::Connection),
            result = connection.initialize(&self.launch, self.resume.as_deref(), self.model.as_deref()) => result,
        };
        if let Err(error) = initialized {
            let _ = self.close(None).await;
            return Err(error);
        }
        if cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        self.resume = Some(connection.sdk_session.clone());
        Ok(())
    }

    async fn collect_abandoned_connect(&mut self) -> Result<(), TurnStreamError> {
        if let Some(Ok(connection)) = self
            .connect
            .join()
            .await
            .map_err(|_| TurnStreamError::Connection)?
        {
            // The abandoned spawn never initialized the connection. The next attach
            // closes it before spawning, and Stop closes it without initializing it.
            self.connection = Some(connection);
        }
        Ok(())
    }

    async fn close(&mut self, deadline: Option<Instant>) -> Result<(), TurnStreamError> {
        if let Some(connection) = self.connection.as_mut() {
            connection.shutdown(deadline).await?;
            self.connection = None;
        }
        Ok(())
    }

    fn prompt(&self, request: &TurnRequest) -> String {
        let mut prompt = String::new();
        if self.persona_due
            && let Some(persona) = self
                .launch
                .system_prompt_override
                .as_deref()
                .filter(|text| !text.is_empty())
        {
            prompt.push_str(persona);
            prompt.push_str("\n\n");
        }
        prompt.push_str(&crate::build_compaction_context(
            self.launch
                .session_ref
                .as_deref()
                .unwrap_or(&request.target.session_id),
            Some(&request.target.project_id),
            self.launch.cwd.to_str(),
            Some("droid"),
        ));
        if let Some(context) = request
            .injected_context
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            prompt.push_str("\n\n");
            prompt.push_str(context);
        }
        prompt.push_str("\n\n");
        prompt.push_str(&request.content);
        prompt
    }
}

impl ProviderHost for Host {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        mut launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            // Only the test constructor can supply a connector. Activation needs a pinned
            // pre-effect permission trace (or tool disablement) and an interrupt trace.
            let connector = self.connector.as_ref().ok_or(UNAVAILABLE)?;
            if !launch.cwd.is_absolute() || launch.cwd.to_str().is_none() {
                return Err(UNAVAILABLE.into());
            }
            let cwd = launch.cwd.clone();
            launch.cwd = tokio::task::spawn_blocking(move || {
                let canonical = cwd.canonicalize().ok()?;
                canonical.is_dir().then_some(canonical)
            })
            .await
            .ok()
            .flatten()
            .ok_or(UNAVAILABLE)?;
            // A failed initialization can leave a still-owned child after prepare returns.
            // The shared per-identity gate serializes starts and stops.
            self.stop(&request.target).await?;
            let mut config = request.live_config.clone().unwrap_or_default();
            config.provider = Some("droid".into());
            config.workspace_generation = launch.workspace_generation;
            config.mode = launch.permission_mode;
            let started = TurnSession {
                config,
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref: launch
                    .session_ref
                    .clone()
                    .unwrap_or_else(|| request.target.session_id.clone()),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            };
            let session = Arc::new(Slot {
                state: AsyncMutex::new(Session {
                    resume: launch.provider_resume_id.clone(),
                    model: launch.model.clone(),
                    launch: Arc::new(launch),
                    connection: None,
                    connect: ConnectTask::default(),
                    persona_due: true,
                }),
                cancel: ConnectCancel::new(),
                serving_stop: ConnectCancel::new(),
            });
            {
                use std::collections::hash_map::Entry;

                let mut sessions = self.sessions.lock().map_err(|_| UNAVAILABLE)?;
                let Entry::Vacant(entry) = sessions.entry(request.target.clone()) else {
                    return Err(UNAVAILABLE.into());
                };
                entry.insert(session.clone());
            }
            let mut state = session.lock().await;
            if state
                .attach(connector, &request.target, &session.cancel)
                .await
                .is_err()
            {
                if !session.cancel.is_cancelled()
                    && state.connection.is_none()
                    && state.connect.is_vacant()
                {
                    self.forget(&request.target, &session)?;
                }
                return Err(UNAVAILABLE.into());
            }
            Ok(started)
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let connector = self.connector.as_ref().ok_or(TurnStreamError::Internal)?;
            let session = self
                .session(&request.target)
                .ok_or(TurnStreamError::Internal)?;
            let cancel = session.cancel.clone();
            let serving_stop = session.serving_stop.clone();
            let mut session = session.lock().await;
            session.attach(connector, &request.target, &cancel).await?;
            let prompt = session.prompt(request);
            let Session {
                launch,
                connection,
                persona_due,
                ..
            } = &mut *session;
            let connection = connection.as_mut().ok_or(TurnStreamError::Internal)?;
            let stream = async {
                let id = connection.next_id("message");
                connection.active = true;
                connection
                    .send(wire::request(
                        &id,
                        "droid.add_user_message",
                        json!({"text": prompt}),
                    ))
                    .await?;
                callbacks
                    .prompt_delivered(&request.request_id)
                    .await
                    .map_err(|_| TurnStreamError::Internal)?;
                *persona_due = false;
                stream::read_turn(
                    connection,
                    &launch.cwd,
                    &request.request_id,
                    &id,
                    output,
                    &callbacks,
                )
                .await
            };
            let result = tokio::select! {
                biased;
                () = serving_stop.cancelled() => return Err(TurnStreamError::Connection),
                result = stream => result,
            };
            if result.is_err() {
                let _ = session.close(None).await;
            }
            result
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let Some(session) = self.session(target) else {
                return Ok(());
            };
            let mut session = session.lock().await;
            if let Some(connection) = &mut session.connection
                && (connection.retiring
                    || (connection.active && stream::interrupt(connection).await.is_err()))
            {
                session.close(None).await.map_err(|_| UNAVAILABLE)?;
            }
            Ok(())
        })
    }

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let connector = self.connector.as_ref().ok_or(UNAVAILABLE)?;
            let session = self.session(target).ok_or(UNAVAILABLE)?;
            let cancel = session.cancel.clone();
            let mut session = session.lock().await;
            if cancel.is_cancelled() {
                return Err(UNAVAILABLE.into());
            }
            if session.connection.as_mut().is_some_and(|connection| {
                connection.can_reuse() && connection.model.as_deref() == Some(model)
            }) {
                return Ok(());
            }
            session.close(None).await.map_err(|_| UNAVAILABLE)?;
            let old_model = session.model.replace(model.into());
            if session.attach(connector, target, &cancel).await.is_err() {
                session.model = old_model;
                return Err(UNAVAILABLE.into());
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(self.retire(target, None))
    }

    fn stop_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: Instant,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            timeout_at(deadline, self.retire(target, Some(deadline)))
                .await
                .map_err(|_| UNAVAILABLE.to_string())?
        })
    }
}
