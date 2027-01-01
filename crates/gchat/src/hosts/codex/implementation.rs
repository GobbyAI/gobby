//! Native Codex app-server host. Each conversation owns one verified thread.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use gobby_core::acp::codex::{CodexClient, CodexConnectionState, CodexTurnOptions};
use gobby_core::acp::{SandboxPrepare, SupervisorCommand};
use gobby_core::child::WATCHDOG_ARG;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::hosts::connect_task::{ConnectCancel, ConnectTask};
use crate::hosts::launch::ProviderLaunch;
use crate::hosts::{Callbacks, ProviderHost, StopOutcome, UNAVAILABLE};
use crate::turn_output::TurnStreamError;
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

#[path = "approval_input.rs"]
mod approval_input;
#[path = "approvals.rs"]
mod approvals;
#[path = "authority.rs"]
mod authority;
#[path = "projection.rs"]
mod projection;
#[path = "session_launch.rs"]
mod session_launch;
#[path = "stream.rs"]
mod stream;
#[path = "tool_projection.rs"]
mod tool_projection;
#[path = "transcript.rs"]
mod transcript;

use authority::Authority;
use session_launch::{ConnectFailure, Connection, ProcessConfig, stop_client};

/// A configured Codex app-server host for an explicit provider registration.
#[cfg_attr(all(test, unix), derive(Default))]
pub struct Host {
    process: ProcessConfig,
    sessions: Sessions,
}

type Sessions = Mutex<HashMap<TurnIdentity, Arc<Slot>>>;

struct Slot {
    cancel: ConnectCancel,
    serving_stop: ConnectCancel,
    startup: AsyncMutex<Connecting>,
    session: OnceLock<Arc<Session>>,
}

#[derive(Default)]
struct Connecting {
    task: ConnectTask<Result<Connection, ConnectFailure>>,
    unreaped: Option<Box<CodexClient>>,
    late_connection: Option<Arc<Connection>>,
}

impl Connecting {
    async fn finish(&mut self) -> Result<Option<Arc<Connection>>, ()> {
        match self.task.join().await? {
            Some(Ok(connection)) => Ok(Some(Arc::new(connection))),
            Some(Err(ConnectFailure::Unreaped(client))) => {
                self.unreaped = Some(client);
                Err(())
            }
            Some(Err(ConnectFailure::Unavailable)) | None => Ok(None),
        }
    }

    async fn stop(&mut self, deadline: Option<Instant>) -> Result<(), ()> {
        if self.unreaped.is_none() && self.late_connection.is_none() {
            let finished = self.finish().await;
            if self.unreaped.is_none() {
                self.late_connection = finished?;
            }
        }
        if let Some(client) = &self.unreaped {
            stop_client(client, deadline).await.map_err(|_| ())?;
            self.unreaped = None;
        }
        if let Some(connection) = &self.late_connection {
            connection.stop(deadline).await.map_err(|_| ())?;
            self.late_connection = None;
        }
        Ok(())
    }
}

struct Session {
    launch: Arc<ProviderLaunch>,
    cancel: ConnectCancel,
    state: AsyncMutex<State>,
    active: Mutex<Option<watch::Sender<bool>>>,
}

struct State {
    connection: Arc<Connection>,
    connect: Connecting,
    model: Option<String>,
}

impl Session {
    fn interrupt(&self) {
        if let Some(sender) = lock(&self.active).as_ref() {
            sender.send_replace(true);
        }
    }
}

struct Active<'a> {
    session: &'a Session,
    retired: &'a AtomicBool,
    completed: bool,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.retired.store(true, Ordering::Release);
        }
        lock(&self.session.active).take();
    }
}

impl Host {
    pub fn new(executable: PathBuf, sandbox_prepare: Option<SandboxPrepare>) -> Self {
        Self {
            process: ProcessConfig {
                executable,
                supervisor: std::env::current_exe()
                    .ok()
                    .map(|executable| SupervisorCommand {
                        executable,
                        dispatch_arg: WATCHDOG_ARG.into(),
                    }),
                sandbox_prepare,
                parent_env: None,
            },
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<Session>> {
        lock(&self.sessions).get(target)?.session.get().cloned()
    }

    fn forget(&self, target: &TurnIdentity, slot: &Arc<Slot>) {
        let mut sessions = lock(&self.sessions);
        if sessions
            .get(target)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            sessions.remove(target);
        }
    }

    async fn retire(
        &self,
        target: &TurnIdentity,
        deadline: Option<Instant>,
    ) -> Result<StopOutcome, String> {
        let slot = lock(&self.sessions).get(target).cloned();
        let Some(slot) = slot else {
            return Ok(StopOutcome::AlreadyGone);
        };
        if deadline.is_some() {
            slot.serving_stop.cancel();
        }
        slot.cancel.cancel();
        let retire = async {
            let mut startup = slot.startup.lock().await;
            if let Some(session) = slot.session.get() {
                session.interrupt();
                let mut state = session.state.lock().await;
                state
                    .connect
                    .stop(deadline)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                state.connection.retired.store(true, Ordering::Release);
                state
                    .connection
                    .stop(deadline)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
            } else {
                startup.stop(deadline).await.map_err(|_| UNAVAILABLE)?;
            }
            self.forget(target, &slot);
            Ok(StopOutcome::Stopped)
        };
        if deadline.is_some() {
            retire.await
        } else {
            tokio::select! {
                biased;
                () = slot.serving_stop.cancelled() => Err(UNAVAILABLE.into()),
                result = retire => result,
            }
        }
    }

    async fn ready(
        &self,
        target: &TurnIdentity,
        session: &Session,
    ) -> Result<(Arc<Connection>, Option<String>), TurnStreamError> {
        tokio::select! {
            biased;
            () = session.cancel.cancelled() => Err(TurnStreamError::Connection),
            ready = self.connect_ready(target, session) => ready,
        }
    }

    async fn connect_ready(
        &self,
        target: &TurnIdentity,
        session: &Session,
    ) -> Result<(Arc<Connection>, Option<String>), TurnStreamError> {
        let mut state = session.state.lock().await;
        if session.cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        state
            .connect
            .stop(None)
            .await
            .map_err(|_| TurnStreamError::Connection)?;
        if session.cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        let connection = &state.connection;
        if connection.retired.load(Ordering::Acquire)
            || !connection.authority.valid()
            || connection.client.state() != CodexConnectionState::Connected
        {
            connection
                .stop(None)
                .await
                .map_err(|_| TurnStreamError::Connection)?;
            let resume = connection.thread.id.0.clone();
            let (process, launch, target, model, cancel) = (
                self.process.clone(),
                session.launch.clone(),
                target.clone(),
                state.model.clone(),
                session.cancel.clone(),
            );
            state.connect.task.spawn(async move {
                process
                    .connect(&target, &launch, Some(&resume), model, &cancel)
                    .await
            });
            let connection = state
                .connect
                .finish()
                .await
                .map_err(|_| TurnStreamError::Connection)?
                .ok_or(TurnStreamError::Connection)?;
            if session.cancel.is_cancelled() {
                state.connect.late_connection = Some(connection);
                return Err(TurnStreamError::Connection);
            }
            state.connection = connection;
        }
        Ok((state.connection.clone(), state.model.clone()))
    }
}

impl ProviderHost for Host {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            use std::collections::hash_map::Entry;

            let slot = Arc::new(Slot {
                cancel: ConnectCancel::new(),
                serving_stop: ConnectCancel::new(),
                startup: AsyncMutex::default(),
                session: OnceLock::new(),
            });
            {
                let mut sessions = lock(&self.sessions);
                match sessions.entry(request.target.clone()) {
                    Entry::Occupied(_) => return Err(UNAVAILABLE.into()),
                    Entry::Vacant(entry) => entry.insert(slot.clone()),
                };
            }
            let mut startup = slot.startup.lock().await;
            if slot.cancel.is_cancelled() {
                return Err(UNAVAILABLE.into());
            }
            let launch = Arc::new(launch);
            let model = launch.model.clone();
            let (process, inputs, target, selection, cancel) = (
                self.process.clone(),
                launch.clone(),
                request.target.clone(),
                model.clone(),
                slot.cancel.clone(),
            );
            startup.task.spawn(async move {
                process
                    .connect(
                        &target,
                        &inputs,
                        inputs.provider_resume_id.as_deref(),
                        selection,
                        &cancel,
                    )
                    .await
            });
            let Some(connection) = startup.finish().await.map_err(|_| UNAVAILABLE)? else {
                if !slot.cancel.is_cancelled() {
                    self.forget(&request.target, &slot);
                }
                return Err(UNAVAILABLE.into());
            };
            if slot.cancel.is_cancelled() {
                startup.late_connection = Some(connection);
                return Err(UNAVAILABLE.into());
            }
            let info = TurnSession {
                config: LiveConfig {
                    mode: launch.permission_mode,
                    provider: Some("codex".into()),
                    agent_name: request
                        .live_config
                        .as_ref()
                        .and_then(|config| config.agent_name.clone()),
                    workspace_generation: launch.workspace_generation,
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref: launch
                    .session_ref
                    .clone()
                    .unwrap_or_else(|| request.target.session_id.clone()),
                current_branch: None,
                worktree_path: launch.cwd.to_str().map(str::to_owned),
                plan_auto_switch: false,
                available_commands: None,
            };
            slot.session.get_or_init(|| {
                Arc::new(Session {
                    launch,
                    cancel: slot.cancel.clone(),
                    state: AsyncMutex::new(State {
                        connection,
                        connect: Connecting::default(),
                        model,
                    }),
                    active: Mutex::new(None),
                })
            });
            Ok(info)
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let session = self
                .session(&request.target)
                .ok_or(TurnStreamError::Internal)?;
            let (connection, model) = self.ready(&request.target, &session).await?;
            let (sender, receiver) = watch::channel(false);
            {
                let mut active = lock(&session.active);
                if active.is_some() {
                    return Err(TurnStreamError::Internal);
                }
                *active = Some(sender);
            }
            let mut active = Active {
                session: &session,
                retired: &connection.retired,
                completed: false,
            };
            let options = turn_options(request, &session.launch, model);
            let result =
                stream::run(&connection, request, output, callbacks, options, receiver).await;
            active.completed = result.is_ok();
            result
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(session) = self.session(target) {
                session.interrupt();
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

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let session = self.session(target).ok_or(UNAVAILABLE)?;
            let (connection, _) = self
                .ready(target, &session)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let models = tokio::select! {
                biased;
                () = session.cancel.cancelled() => return Err(UNAVAILABLE.into()),
                models = connection.client.list_models(50, false) => models.map_err(|_| UNAVAILABLE)?,
            };
            let canonical = models
                .iter()
                .find_map(|candidate| {
                    let wire = candidate["model"].as_str().filter(|id| !id.is_empty())?;
                    (wire == model || candidate["id"].as_str() == Some(model)).then_some(wire)
                })
                .ok_or(UNAVAILABLE)?;
            let mut state = session.state.lock().await;
            if session.cancel.is_cancelled() || !Arc::ptr_eq(&connection, &state.connection) {
                return Err(UNAVAILABLE.into());
            }
            state.model = Some(canonical.into());
            Ok(())
        })
    }
}

fn turn_options(
    request: &TurnRequest,
    launch: &ProviderLaunch,
    model: Option<String>,
) -> CodexTurnOptions {
    let session_ref = launch
        .session_ref
        .as_deref()
        .unwrap_or(&request.target.session_id);
    let compaction = crate::build_compaction_context(
        session_ref,
        Some(&request.target.project_id),
        launch.cwd.to_str(),
        Some("codex"),
    );
    let context = [
        launch.system_prompt_override.as_deref(),
        Some(compaction.as_str()),
        request.injected_context.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    let mut config_overrides = Map::new();
    if let Some(model) = model {
        config_overrides.insert("model".into(), Value::String(model));
    }
    CodexTurnOptions {
        prompt: request.content.clone(),
        context_prefix: Some(context),
        effort: launch.reasoning_effort.clone(),
        config_overrides,
        ..CodexTurnOptions::default()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(all(test, unix))]
#[path = "tests.rs"]
mod tests;
