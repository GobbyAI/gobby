//! Native Codex app-server host. Each conversation owns one verified thread.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gobby_core::acp::SandboxPrepare;
use gobby_core::acp::codex::{CodexCallbacks, CodexConnectionState, CodexTurnOptions};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, watch};
use uuid::Uuid;

use crate::hosts::launch::ProviderLaunch;
use crate::hosts::{Callbacks, ProviderHost, StopOutcome, UNAVAILABLE};
use crate::turn_output::TurnStreamError;
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

#[path = "authority.rs"]
mod authority;
#[path = "projection.rs"]
mod projection;
#[path = "session_launch.rs"]
mod session_launch;
#[path = "stream.rs"]
mod stream;
#[path = "transcript.rs"]
mod transcript;

use authority::Authority;
use session_launch::{Connection, ProcessConfig};

/// A configured Codex app-server host for an explicit provider registration.
#[cfg_attr(all(test, unix), derive(Default))]
pub struct Host {
    process: ProcessConfig,
    sessions: Sessions,
}

type Sessions = Mutex<HashMap<TurnIdentity, Option<Arc<Session>>>>;

struct Starting<'a> {
    sessions: &'a Sessions,
    target: &'a TurnIdentity,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        let mut sessions = lock(self.sessions);
        if matches!(sessions.get(self.target), Some(None)) {
            sessions.remove(self.target);
        }
    }
}

struct Session {
    launch: ProviderLaunch,
    state: AsyncMutex<State>,
    active: Mutex<Option<watch::Sender<bool>>>,
}

struct State {
    connection: Arc<Connection>,
    model: Option<String>,
    stopping: bool,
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
                sandbox_prepare,
                parent_env: None,
            },
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<Session>> {
        lock(&self.sessions).get(target).and_then(Clone::clone)
    }

    async fn ready(
        &self,
        target: &TurnIdentity,
        session: &Session,
    ) -> Result<(Arc<Connection>, Option<String>), TurnStreamError> {
        let mut state = session.state.lock().await;
        if state.stopping {
            return Err(TurnStreamError::Connection);
        }
        let connection = &state.connection;
        if connection.retired.load(Ordering::Acquire)
            || !connection.authority.valid()
            || connection.client.state() != CodexConnectionState::Connected
        {
            connection
                .stop()
                .await
                .map_err(|_| TurnStreamError::Connection)?;
            state.connection = Arc::new(
                self.process
                    .connect(
                        target,
                        &session.launch,
                        Some(&connection.thread.id.0),
                        state.model.clone(),
                        refusing_callbacks(),
                    )
                    .await
                    .map_err(|_| TurnStreamError::Connection)?,
            );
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

            {
                let mut sessions = lock(&self.sessions);
                match sessions.entry(request.target.clone()) {
                    Entry::Occupied(_) => return Err(UNAVAILABLE.into()),
                    Entry::Vacant(entry) => entry.insert(None),
                };
            }
            let starting = Starting {
                sessions: &self.sessions,
                target: &request.target,
            };
            let model = launch.model.clone();
            let connection = self
                .process
                .connect(
                    &request.target,
                    &launch,
                    launch.provider_resume_id.as_deref(),
                    model.clone(),
                    refusing_callbacks(),
                )
                .await?;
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
            lock(&self.sessions).insert(
                request.target.clone(),
                Some(Arc::new(Session {
                    launch,
                    state: AsyncMutex::new(State {
                        connection: Arc::new(connection),
                        model,
                        stopping: false,
                    }),
                    active: Mutex::new(None),
                })),
            );
            drop(starting);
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
        Box::pin(async move {
            let session = match lock(&self.sessions).get(target) {
                Some(Some(session)) => session.clone(),
                Some(None) => return Err(UNAVAILABLE.into()),
                None => return Ok(StopOutcome::AlreadyGone),
            };
            session.interrupt();
            let mut state = session.state.lock().await;
            state.stopping = true;
            state.connection.retired.store(true, Ordering::Release);
            state.connection.stop().await.map_err(|_| UNAVAILABLE)?;
            let mut sessions = lock(&self.sessions);
            if sessions
                .get(target)
                .and_then(Option::as_ref)
                .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                sessions.remove(target);
            }
            Ok(StopOutcome::Stopped)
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
            let models = connection
                .client
                .list_models(50, false)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let canonical = models
                .iter()
                .find_map(|candidate| {
                    let wire = candidate["model"].as_str().filter(|id| !id.is_empty())?;
                    (wire == model || candidate["id"].as_str() == Some(model)).then_some(wire)
                })
                .ok_or(UNAVAILABLE)?;
            session.state.lock().await.model = Some(canonical.into());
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

fn refusing_callbacks() -> CodexCallbacks {
    let mut callbacks = CodexCallbacks::default();
    for (method, reply) in [
        (
            "item/commandExecution/requestApproval",
            json!({"decision":"decline"}),
        ),
        (
            "item/fileChange/requestApproval",
            json!({"decision":"decline"}),
        ),
        (
            "item/permissions/requestApproval",
            json!({"permissions":{},"scope":"turn"}),
        ),
        (
            "mcpServer/elicitation/request",
            json!({"action":"decline","content":null}),
        ),
    ] {
        callbacks.requests.insert(
            method.into(),
            Arc::new(move |_| {
                let reply = reply.clone();
                Box::pin(async move { Ok(reply) })
            }),
        );
    }
    callbacks
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(all(test, unix))]
#[path = "tests.rs"]
mod tests;
