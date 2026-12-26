//! Droid chat transport remains unavailable in the default host until activation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use super::{Callbacks, ProviderHost, StopOutcome, UNAVAILABLE, launch::ProviderLaunch};
use crate::turn_output::{TurnOutput, TurnStreamError};
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnRequest, TurnSession};

mod permissions;
mod stream;
#[cfg(test)]
mod tests;
mod transport;
mod wire;

use transport::{Connection, Connector};

#[derive(Default)]
pub(super) struct Host {
    connector: Option<Connector>,
    sessions: Mutex<HashMap<TurnIdentity, Arc<AsyncMutex<Session>>>>,
}

struct Session {
    launch: ProviderLaunch,
    connection: Option<Connection>,
    resume: Option<String>,
    persona_due: bool,
}

impl Host {
    #[cfg(test)]
    fn fixture(
        program: std::path::PathBuf,
        sandbox: Option<gobby_core::acp::SandboxPrepare>,
    ) -> Self {
        Self {
            connector: Some(Connector { program, sandbox }),
            ..Self::default()
        }
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<AsyncMutex<Session>>> {
        self.sessions.lock().ok()?.get(target).cloned()
    }
}

impl Session {
    async fn attach(
        &mut self,
        connector: &Connector,
        target: &TurnIdentity,
    ) -> Result<(), TurnStreamError> {
        if self
            .connection
            .as_mut()
            .is_some_and(|connection| !connection.exited())
        {
            return Ok(());
        }
        self.close().await?;
        let connection = connector
            .connect(&self.launch, target, self.resume.as_deref())
            .await?;
        self.resume = Some(connection.sdk_session.clone());
        self.connection = Some(connection);
        Ok(())
    }

    async fn close(&mut self) -> Result<(), TurnStreamError> {
        if let Some(connection) = self.connection.take() {
            connection.shutdown().await?;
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
            let mut session = Session {
                resume: launch.provider_resume_id.clone(),
                launch,
                connection: None,
                persona_due: true,
            };
            session
                .attach(connector, &request.target)
                .await
                .map_err(|_| UNAVAILABLE)?;
            self.sessions
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .insert(request.target.clone(), Arc::new(AsyncMutex::new(session)));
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
            let mut session = session.lock().await;
            session.attach(connector, &request.target).await?;
            let prompt = session.prompt(request);
            let Session {
                launch,
                connection,
                persona_due,
                ..
            } = &mut *session;
            let connection = connection.as_mut().ok_or(TurnStreamError::Internal)?;
            let result = async {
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
            }
            .await;
            if result.is_err() {
                let _ = session.close().await;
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
                && connection.active
                && stream::interrupt(connection).await.is_err()
            {
                session.close().await.map_err(|_| UNAVAILABLE)?;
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
            let mut session = session.lock().await;
            if session
                .connection
                .as_ref()
                .is_some_and(|connection| connection.model.as_deref() == Some(model))
            {
                return Ok(());
            }
            session.close().await.map_err(|_| UNAVAILABLE)?;
            let old_model = session.launch.model.replace(model.into());
            if session.attach(connector, target).await.is_err() {
                session.launch.model = old_model;
                return Err(UNAVAILABLE.into());
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            let session = self
                .sessions
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .remove(target);
            let Some(session) = session else {
                return Ok(StopOutcome::AlreadyGone);
            };
            session
                .lock()
                .await
                .close()
                .await
                .map_err(|_| UNAVAILABLE)?;
            Ok(StopOutcome::Stopped)
        })
    }
}
