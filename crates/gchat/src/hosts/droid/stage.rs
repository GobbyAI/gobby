//! Temporary tests-first transport. Only the fake-child constructor enables it.

use std::path::PathBuf;
use std::time::Duration;

use gobby_core::acp::SandboxPrepare;
use gobby_core::child::{ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::super::{Callbacks, ProviderHost, StopOutcome, UNAVAILABLE, launch::ProviderLaunch};
use super::{Host, wire};
use crate::turn_output::{TurnOutput, TurnStreamError};
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnRequest, TurnSession};

const INIT_ID: &str = "gobby-init-1";

pub(super) struct Transport {
    program: PathBuf,
    child: Mutex<Option<Pipes>>,
}

struct Pipes {
    child: OwnedChild,
    writer: ChildStdin,
    reader: Lines<BufReader<ChildStdout>>,
    _session_id: String,
    sequence: usize,
}

impl Host {
    pub(super) fn fixture(program: PathBuf, _: Option<SandboxPrepare>) -> Self {
        Self {
            stage: Some(Transport {
                program,
                child: Mutex::new(None),
            }),
        }
    }
}

impl ProviderHost for Host {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let stage = self.stage.as_ref().ok_or(UNAVAILABLE)?;
            let spec = ChildSpec::new(stage.program.clone(), launch.cwd.clone())
                .stdin(StdioSpec::Piped)
                .stdout(StdioSpec::Piped)
                .stderr(StdioSpec::Null);
            let mut child = OwnedChild::spawn(spec, OwnerLoss::Survive)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let writer = child.take_stdin().ok_or(UNAVAILABLE)?;
            let reader = BufReader::new(child.take_stdout().ok_or(UNAVAILABLE)?).lines();
            let mut pipes = Pipes {
                child,
                writer,
                reader,
                _session_id: String::new(),
                sequence: 0,
            };
            let mut params = json!({"machineId":"gobby-web-chat", "cwd": launch.cwd});
            if let Some(id) = launch.provider_resume_id {
                params["sessionId"] = json!(id);
            }
            pipes
                .send(
                    "request",
                    wire::request(INIT_ID, "droid.initialize_session", params),
                )
                .await
                .map_err(|_| UNAVAILABLE)?;
            loop {
                let frame = pipes
                    .receive()
                    .await
                    .map_err(|_| UNAVAILABLE)?
                    .ok_or(UNAVAILABLE)?;
                if frame["id"] == INIT_ID {
                    pipes._session_id = frame["result"]["sessionId"]
                        .as_str()
                        .unwrap_or_default()
                        .into();
                    break;
                }
            }
            stage.child.lock().await.replace(pipes);
            let config = request.live_config.clone().unwrap_or_else(|| LiveConfig {
                provider: Some("droid".into()),
                mode: launch.permission_mode,
                workspace_generation: launch.workspace_generation,
                ..LiveConfig::default()
            });
            Ok(TurnSession {
                config,
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref: launch.session_ref.unwrap_or_default(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
        _callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let stage = self.stage.as_ref().ok_or(TurnStreamError::Internal)?;
            let mut child = stage.child.lock().await;
            let pipes = child.as_mut().ok_or(TurnStreamError::Internal)?;
            pipes.sequence += 1;
            let id = format!("gobby-message-{}", pipes.sequence);
            let prompt = wire::request(
                &id,
                "droid.add_user_message",
                json!({"text": request.content}),
            );
            if pipes.send("request", prompt).await.is_ok() {
                while let Ok(Some(frame)) = pipes.receive().await {
                    if frame["params"]["notification"]["newState"] == "idle" {
                        break;
                    }
                    if frame["type"] == "request" && !frame["id"].is_null() {
                        let cancel =
                            wire::response(&frame["id"], json!({"selectedOption":"cancel"}));
                        if pipes.send("response", cancel).await.is_err() {
                            break;
                        }
                    }
                }
            }
            Err(TurnStreamError::Internal)
        })
    }

    fn stop<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            let Some(stage) = &self.stage else {
                return Err(UNAVAILABLE.into());
            };
            let Some(mut pipes) = stage.child.lock().await.take() else {
                return Ok(StopOutcome::AlreadyGone);
            };
            pipes
                .child
                .stop(StopLadder::immediate_force(Duration::from_secs(1)))
                .await
                .map_err(|_| UNAVAILABLE)?;
            Ok(StopOutcome::Stopped)
        })
    }
}

impl Pipes {
    async fn send(&mut self, kind: &str, mut frame: Value) -> std::io::Result<()> {
        frame["jsonrpc"] = json!("2.0");
        frame["type"] = json!(kind);
        frame["factoryApiVersion"] = json!("1.0.0");
        frame["factoryProtocolVersion"] = json!("1.25.0");
        let mut line = serde_json::to_vec(&frame)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await
    }

    async fn receive(&mut self) -> std::io::Result<Option<Value>> {
        self.reader
            .next_line()
            .await?
            .map(|line| serde_json::from_str(&line).map_err(Into::into))
            .transpose()
    }
}
