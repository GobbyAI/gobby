//! `AcpClient` lifecycle: launch, handshake, sessions, prompts and stop.

use std::collections::VecDeque;
use std::future::{Future, pending};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::content::normalize_prompt_blocks;
use super::diagnostics::{credential_values, redacted_repr};
use super::filesystem::{Root, admit_root};
use super::launch::PROVIDER_GRACE;
use super::launch::{env_get, plan_launch, provider_cwd};
use super::protocol::{Connection, ConnectionParts, cancel_notification, prompt_idle_timeout};
use super::session::accepted_directories;
use super::transport::{
    LineReader, SHUTDOWN_STEPS, ShutdownStep, StderrDrain, Writer, next_shutdown_step,
    shutdown_steps,
};
use super::{
    AcpCallbacks, AcpClient, AcpLaunchOptions, AcpPrompt, ClientError, PreToolCallback,
    PromptInput, SessionId,
};
use crate::child::StopLadder;

const PROMPT_TIMEOUT_ENV_GROK: &str = "GOBBY_GROK_ACP_PROMPT_TIMEOUT_SECONDS";
const PROMPT_TIMEOUT_ENV_AGY: &str = "GOBBY_AGY_ACP_PROMPT_TIMEOUT_SECONDS";

// Allow the normal stop ladder to settle, but retain ownership if the watchdog is alive and silent.
#[cfg(any(unix, windows))]
const CHECKED_START_CLEANUP_LIMIT: Duration = Duration::from_secs(12);

fn lossy(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Pin each value that names a local path, on the blocking pool. A failed worker is an
/// error, because an empty list would widen the scope to the session cwd.
async fn admit_roots(values: Vec<String>) -> Result<Vec<Root>, ClientError> {
    tokio::task::spawn_blocking(move || {
        values
            .iter()
            .filter_map(|value| admit_root(value))
            .collect()
    })
    .await
    .map_err(|error| ClientError::Launch(format!("filesystem worker failed: {error}")))
}

async fn admit_cwd(cwd: Option<String>) -> Result<Option<Root>, ClientError> {
    Ok(admit_roots(cwd.into_iter().collect()).await?.pop())
}

/// A provider startup failure and any client whose shutdown is unconfirmed.
pub struct StartFailure {
    pub error: ClientError,
    pub unconfirmed: Option<Box<AcpClient>>,
}

impl From<ClientError> for StartFailure {
    fn from(error: ClientError) -> Self {
        Self {
            error,
            unconfirmed: None,
        }
    }
}

impl AcpClient {
    /// Start a provider and keep its client if a handshake failure leaves cleanup unconfirmed.
    pub async fn start_with_checked_cleanup(
        options: AcpLaunchOptions,
        callbacks: AcpCallbacks,
    ) -> Result<Self, StartFailure> {
        Self::start_inner(options, callbacks, true, pending()).await
    }

    /// Interrupt initialization on serving shutdown and return any started client to
    /// the caller for a confirmed stop under its serving deadline.
    pub async fn start_with_serving_stop(
        options: AcpLaunchOptions,
        callbacks: AcpCallbacks,
        serving_stop: impl Future<Output = ()> + Send,
    ) -> Result<Self, StartFailure> {
        Self::start_inner(options, callbacks, true, serving_stop).await
    }

    /// Launch the provider under the watchdog and complete the ACP handshake.
    pub async fn start(
        options: AcpLaunchOptions,
        callbacks: AcpCallbacks,
    ) -> Result<Self, ClientError> {
        Self::start_inner(options, callbacks, false, pending())
            .await
            .map_err(|failure| failure.error)
    }

    async fn start_inner(
        mut options: AcpLaunchOptions,
        callbacks: AcpCallbacks,
        checked_cleanup: bool,
        serving_stop: impl Future<Output = ()> + Send,
    ) -> Result<Self, StartFailure> {
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (options, callbacks, checked_cleanup, serving_stop);
            return Err(ClientError::Unsupported(
                "ACP clients are not available on this platform".into(),
            )
            .into());
        }
        #[cfg(any(unix, windows))]
        {
            tokio::pin!(serving_stop);
            let stopped = || ClientError::Refused("ACP serving is shutting down".into());
            let prepared = async {
                let agy_guard = match callbacks.agy_guard.as_ref() {
                    Some(guard) if options.cli_name == "agy" => {
                        Some(super::agy_launch::AgyGuardLaunch::prepare(&mut options, guard).await?)
                    }
                    Some(_) => {
                        return Err(ClientError::Refused("Invalid ACP guard provider".into()));
                    }
                    None => None,
                };
                let plan = plan_launch(&options, &callbacks).await?;
                // Pin these paths before the provider runs, so it cannot choose what they name.
                let caller_roots =
                    admit_roots(options.roots.iter().map(|root| lossy(root)).collect()).await?;
                let cwd_root = admit_cwd(options.cwd.to_str().map(str::to_owned)).await?;
                Ok::<_, ClientError>((plan, caller_roots, cwd_root, agy_guard))
            };
            let (plan, caller_roots, cwd_root, agy_guard) = tokio::select! {
                biased;
                () = &mut serving_stop => return Err(stopped().into()),
                prepared = prepared => prepared?,
            };
            // Dropped on every early return or cancelled start, which runs it once.
            let sandbox_cleanup = plan.sandbox_cleanup;
            // Once the watchdog launch begins, join it so the caller can prove cleanup.
            let mut process = super::launch::launch_supervised(
                &options.supervisor,
                &plan.argv,
                &plan.env,
                &provider_cwd(&options),
            )
            .await?;
            let (Some(stdin), Some(stdout), Some(stderr)) = (
                process.take_stdin(),
                process.take_stdout(),
                process.take_stderr(),
            ) else {
                // Missing stdio follows the existing supervisor owner-drop path.
                return Err(ClientError::Launch("ACP provider stdio is unavailable".into()).into());
            };
            let prompt_env = match options.cli_name.as_str() {
                "grok" => env_get(&options.base_env, PROMPT_TIMEOUT_ENV_GROK),
                "agy" => env_get(&options.base_env, PROMPT_TIMEOUT_ENV_AGY),
                _ => None,
            };
            let conn = Connection::new(ConnectionParts {
                writer: Writer::new(stdin),
                reader: LineReader::new(stdout),
                stderr: StderrDrain::start(stderr),
                pre_tool: callbacks.pre_tool.clone(),
                cli_name: options.cli_name.clone(),
                display_name: options.display_name.clone(),
                cwd: options.cwd.clone(),
                cwd_root,
                caller_roots,
                base_env: options.base_env.clone(),
                request_timeout: options.request_timeout,
                prompt_timeout: prompt_idle_timeout(
                    options.prompt_timeout.map(|timeout| timeout.as_secs_f64()),
                    prompt_env,
                ),
                credentials: credential_values(&plan.env),
                supervisor: options.supervisor.clone(),
            });
            let mut client = Self {
                conn: Arc::new(conn),
                scoped_cancel: None,
                process,
                sandbox_cleanup,
                agy_guard,
                session_id: None,
                cwd: options.cwd.clone(),
                additional_directories: options
                    .additional_directories
                    .iter()
                    .map(|path| lossy(path))
                    .filter(|path| !path.is_empty())
                    .collect(),
                model: options.model.clone(),
                reasoning_effort: options.reasoning_effort.clone(),
                stopped: false,
            };
            let handshake = tokio::select! {
                biased;
                () = &mut serving_stop => None,
                result = async {
                    if checked_cleanup {
                        tokio::time::timeout(
                            options.request_timeout.saturating_mul(3),
                            client.handshake(&options, &callbacks),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            Err(ClientError::Timeout("ACP initialization timed out".into()))
                        })
                    } else {
                        client.handshake(&options, &callbacks).await
                    }
                } => Some(result),
            };
            let Some(handshake) = handshake else {
                return Err(StartFailure {
                    error: stopped(),
                    unconfirmed: Some(Box::new(client)),
                });
            };
            if let Err(error) = handshake {
                if checked_cleanup {
                    let confirmed = tokio::select! {
                        biased;
                        () = &mut serving_stop => false,
                        result = tokio::time::timeout(CHECKED_START_CLEANUP_LIMIT, client.stop_checked()) => {
                            matches!(result, Ok(Ok(())))
                        }
                    };
                    return Err(StartFailure {
                        error,
                        unconfirmed: (!confirmed).then(|| Box::new(client)),
                    });
                }
                // The landed path signalled TERM before the stop ladder; a graceful stop is
                // that TERM, now confirmed across the whole tree.
                let _ = client
                    .process
                    .stop(StopLadder::graceful(PROVIDER_GRACE, PROVIDER_GRACE))
                    .await;
                client.stop().await;
                return Err(error.into());
            }
            Ok(client)
        }
    }

    async fn handshake<'a>(
        &'a mut self,
        options: &'a AcpLaunchOptions,
        callbacks: &'a AcpCallbacks,
    ) -> Result<(), ClientError> {
        if let Some(after) = &callbacks.after_process_spawned {
            after()
                .await
                .map_err(|error| ClientError::Launch(error.to_string()))?;
        }
        let version = options.protocol_version;
        let reply = self
            .conn
            .request(
                "initialize",
                json!({
                    "protocolVersion": version,
                    "clientInfo": {"name": "gobby", "version": "1.0.0"},
                    "clientCapabilities": if self.agy_guard.is_some() { json!({}) } else {
                        json!({"terminal": true, "fs": {"readTextFile": true, "writeTextFile": true}})
                    },
                }),
            )
            .await?;
        tracing::debug!(
            target: "gobby.acp",
            bytes = reply.to_string().len(),
            "ACP initialize response received"
        );
        let negotiated = reply.get("protocolVersion").cloned().unwrap_or(Value::Null);
        if negotiated != json!(version) {
            return Err(ClientError::Unsupported(format!(
                "ACP protocol version mismatch: requested {version}, agent selected {}",
                redacted_repr(&negotiated, &self.conn.credentials)
            )));
        }
        self.conn
            .state()
            .update_agent_capabilities(reply.get("agentCapabilities").unwrap_or(&Value::Null));
        let cached = reply
            .get("authMethods")
            .and_then(Value::as_array)
            .is_some_and(|methods| {
                methods
                    .iter()
                    .any(|method| method.get("id") == Some(&json!("cached_token")))
            });
        if options.supports_cached_auth && cached {
            self.conn
                .request("authenticate", json!({"methodId": "cached_token"}))
                .await?;
        }
        if !options.auto_session {
            self.conn.state().clear_session();
            return Ok(());
        }
        let requested = options.session_id.clone();
        let load = requested.is_some() && self.conn.state().supports_load();
        match requested.as_ref().filter(|_| load) {
            Some(id) => self.open_session(Some(id), None).await?,
            None => self.open_session(None, None).await?,
        };
        if self.session_id.is_none()
            && let Some(id) = requested
        {
            self.conn.state().session_id = Some(id.0);
            self.refresh_session_id();
        }
        Ok(())
    }

    fn refresh_session_id(&mut self) {
        self.session_id = self.conn.state().session_id.clone().map(SessionId);
    }

    /// Pin the session's scope, then switch to the session and that scope together.
    async fn enter_session(
        &mut self,
        fallback: Option<&str>,
        cwd: String,
        requested: Vec<String>,
        result: &Value,
    ) -> Result<(), ClientError> {
        let cwd_root = admit_cwd(Some(cwd.clone())).await?;
        let additional = admit_roots(accepted_directories(&requested, result)).await?;
        {
            let mut state = self.conn.state();
            state.update_session_info(result, fallback);
            state.enter_session(cwd, &requested, result);
            state.pin_session(cwd_root, additional);
        }
        self.refresh_session_id();
        Ok(())
    }

    async fn open_session(
        &mut self,
        load: Option<&SessionId>,
        cwd: Option<PathBuf>,
    ) -> Result<Value, ClientError> {
        let cwd = cwd
            .map(|cwd| lossy(&cwd))
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| Some(lossy(&self.cwd)).filter(|cwd| !cwd.is_empty()))
            .unwrap_or_else(|| ".".into());
        let mut params = serde_json::Map::new();
        if let Some(id) = load {
            params.insert("sessionId".into(), json!(id.0));
        }
        params.insert("cwd".into(), json!(cwd));
        params.insert("mcpServers".into(), json!([]));
        let send_additional = !self.additional_directories.is_empty()
            && self.conn.state().supports("additional_directories");
        if send_additional {
            params.insert(
                "additionalDirectories".into(),
                json!(self.additional_directories),
            );
        }
        if let Some(model) = self.model.as_deref().filter(|model| !model.is_empty()) {
            params.insert("model".into(), json!(model));
        }
        if let Some(effort) = self
            .reasoning_effort
            .as_deref()
            .filter(|effort| !effort.is_empty() && *effort != "auto")
        {
            params.insert("reasoningEffort".into(), json!(effort));
        }
        let method = if load.is_some() {
            "session/load"
        } else {
            "session/new"
        };
        let result = self.conn.request(method, Value::Object(params)).await?;
        let requested = if send_additional {
            self.additional_directories.clone()
        } else {
            Vec::new()
        };
        self.enter_session(load.map(|id| id.0.as_str()), cwd, requested, &result)
            .await?;
        self.select_agy_options(&result).await?;
        Ok(result)
    }

    async fn select_agy_options(&mut self, state: &Value) -> Result<(), ClientError> {
        if self.agy_guard.is_none() {
            return Ok(());
        }
        let session = self
            .session_id()
            .ok_or_else(|| ClientError::Refused("AGY did not identify the session".into()))?;
        if let Some(model) = self.model.as_deref().filter(|model| !model.is_empty()) {
            if state["configOptions"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == "model"))
            {
                self.conn
                    .request(
                        "session/set_config_option",
                        json!({"sessionId": session.0, "configId": "model", "value": model}),
                    )
                    .await?;
            } else {
                self.conn
                    .request(
                        "session/set_model",
                        json!({"sessionId": session.0, "modelId": model}),
                    )
                    .await?;
            }
        }
        if let Some(effort) = self
            .reasoning_effort
            .as_deref()
            .filter(|effort| !effort.is_empty() && *effort != "auto")
        {
            self.conn
                .request(
                    "session/set_config_option",
                    json!({"sessionId": session.0, "configId": "thought_level", "value": effort}),
                )
                .await?;
        }
        self.conn
            .request(
                "session/set_mode",
                json!({"sessionId": session.0, "modeId": "default"}),
            )
            .await?;
        Ok(())
    }

    /// Opens one ACP session for discovery and releases the provider before returning.
    pub async fn discover_session(options: AcpLaunchOptions) -> Result<Value, ClientError> {
        let mut client = Self::start(options, AcpCallbacks::default()).await?;
        let result = client.create_session(None).await;
        client.stop().await;
        result
    }

    pub async fn create_session(&mut self, cwd: Option<PathBuf>) -> Result<Value, ClientError> {
        self.open_session(None, cwd).await
    }

    pub async fn load_session(
        &mut self,
        session_id: &SessionId,
        cwd: Option<PathBuf>,
    ) -> Result<Value, ClientError> {
        if !self.conn.state().supports_load() {
            return Err(ClientError::Unsupported("session/load".into()));
        }
        self.open_session(Some(session_id), cwd).await
    }

    /// `session/list`, `session/resume`, `session/close` and `session/delete`, each
    /// only when the provider advertised it.
    pub async fn session_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        let capability = match method {
            "session/list" => "list",
            "session/resume" => "resume",
            "session/close" => "close",
            "session/delete" => "delete",
            _ => return Err(ClientError::Unsupported(method.into())),
        };
        if !self.conn.state().supports(capability) {
            return Err(ClientError::Unsupported(method.into()));
        }
        let fallback = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        // Resume scopes the filesystem to its own cwd and accepted directories.
        let string = |value: &Value| {
            value
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let cwd = params
            .get("cwd")
            .and_then(string)
            .or_else(|| Some(lossy(&self.cwd)).filter(|cwd| !cwd.is_empty()))
            .unwrap_or_else(|| ".".into());
        let requested: Vec<String> = params
            .get("additionalDirectories")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(string)
            .collect();
        let result = self.conn.request(method, params).await?;
        if method == "session/resume" {
            self.enter_session(fallback.as_deref(), cwd, requested, &result)
                .await?;
            self.select_agy_options(&result).await?;
        }
        Ok(result)
    }

    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    pub fn session_capabilities(&self) -> Value {
        self.conn.state().capabilities_json()
    }

    /// Whether the provider negotiated a route that can reopen saved history.
    pub fn can_resume_or_load(&self) -> bool {
        let state = self.conn.state();
        state.supports("resume") || state.supports_load()
    }

    /// Check the process without treating an exit as proof that its descendants are gone.
    pub fn process_has_exited(&mut self) -> bool {
        #[cfg(any(unix, windows))]
        {
            !matches!(self.process.try_wait(), Ok(None))
        }
        #[cfg(not(any(unix, windows)))]
        {
            true
        }
    }

    /// Send `session/prompt`; the returned stream owns the read side until done.
    pub async fn send(
        &mut self,
        input: PromptInput,
        pre_tool: Option<PreToolCallback>,
    ) -> Result<AcpPrompt, ClientError> {
        if self.agy_guard.is_some() {
            return Err(ClientError::Refused(
                "AGY requires scoped tool permissions".into(),
            ));
        }
        self.send_prompt(input, pre_tool).await
    }

    async fn send_prompt(
        &mut self,
        input: PromptInput,
        pre_tool: Option<PreToolCallback>,
    ) -> Result<AcpPrompt, ClientError> {
        #[cfg(any(unix, windows))]
        if let Ok(Some(status)) = self.process.try_wait() {
            return Err(ClientError::Refused(format!(
                "{} ACP process has exited ({status})",
                self.conn.display_name
            )));
        }
        let Some(session_id) = self.session_id.clone() else {
            return Err(ClientError::Refused(
                "missing session ID for session/prompt".into(),
            ));
        };
        let prompt = match input {
            PromptInput::Text(text) => vec![json!({"type": "text", "text": text})],
            PromptInput::Blocks(blocks) => {
                normalize_prompt_blocks(&blocks, self.conn.state().agent_capabilities())
            }
        };
        let guard = self.conn.reader.clone().lock_owned().await;
        self.scoped_cancel = None;
        let id = self.conn.next_id();
        *self.conn.active_prompt() = Some(session_id.0.clone());
        let request = json!({
            "jsonrpc": "2.0",
            "method": "session/prompt",
            "params": {"sessionId": session_id.0, "prompt": prompt},
            "id": id,
        });
        if let Err(error) = self.conn.writer.write_message(&request).await {
            *self.conn.active_prompt() = None;
            return Err(error.into());
        }
        tracing::debug!(
            target: "gobby.acp",
            bytes = request.to_string().len(),
            "ACP prompt request sent"
        );
        Ok(AcpPrompt {
            conn: self.conn.clone(),
            guard: Some(guard),
            request_id: id,
            session_id: session_id.0,
            pre_tool,
            scoped_cancel: None,
            agy_turn: None,
            pending_permission: None,
            permission_closed: false,
            read_ahead: VecDeque::new(),
            pending: VecDeque::new(),
            write: None,
        })
    }

    /// Send a prompt with permission requests bound to its session.
    pub async fn send_with_scoped_permissions(
        &mut self,
        input: PromptInput,
        pre_tool: PreToolCallback,
    ) -> Result<AcpPrompt, ClientError> {
        let (pre_tool, agy_turn) = if let Some(launch) = &self.agy_guard {
            let session = self
                .session_id()
                .ok_or_else(|| ClientError::Refused("AGY session unavailable".into()))?;
            let turn = launch
                .receipts
                .begin_turn(&session.0)
                .ok_or_else(|| ClientError::Refused("AGY receipt scope unavailable".into()))?;
            (launch.receipts.permission_callback(pre_tool), Some(turn))
        } else {
            (pre_tool, None)
        };
        let mut prompt = self.send_prompt(input, Some(pre_tool)).await?;
        let (cancel, receive) = tokio::sync::watch::channel(false);
        self.scoped_cancel = Some(cancel);
        prompt.scoped_cancel = Some(receive);
        prompt.agy_turn = agy_turn;
        Ok(prompt)
    }

    /// Notify `session/cancel` for the active prompt's session, if any.
    pub async fn cancel(&mut self) -> Result<(), ClientError> {
        if let Some(cancel) = &self.scoped_cancel {
            cancel.send_replace(true);
        }
        let active = self.conn.active_prompt().clone();
        let target = active.or_else(|| self.session_id.as_ref().map(|id| id.0.clone()));
        let Some(target) = target else {
            return Ok(());
        };
        self.conn
            .writer
            .write_message(&cancel_notification(&target))
            .await?;
        Ok(())
    }

    /// Clean up the sandbox, release terminals, then run the EOF/terminate/kill
    /// ladder. Python `stop()` cleans up first (`acp_client.py:922-932`).
    pub async fn stop(&mut self) {
        let _ = self.stop_inner(false).await;
    }

    /// Stop the provider and require confirmation that its process tree is gone.
    /// Use checked shutdown from the first stop on this client so the watchdog's
    /// receipt channel remains available to a caller that needs confirmation.
    pub async fn stop_checked(&mut self) -> Result<(), ClientError> {
        self.stop_inner(true).await
    }

    /// Settle the owned watchdog's process group before serving releases its fence.
    pub async fn stop_serving(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<(), ClientError> {
        if let Some(cancel) = &self.scoped_cancel {
            cancel.send_replace(true);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let grace = (remaining / 3).min(PROVIDER_GRACE);
        let ladder = if grace < Duration::from_millis(250) {
            StopLadder::immediate_force(remaining.min(PROVIDER_GRACE))
        } else {
            StopLadder::graceful(grace, grace)
        };
        if !matches!(
            tokio::time::timeout_at(deadline, self.stop_process_checked(ladder)).await,
            Ok(Ok(()))
        ) {
            self.finish_serving_stop(ladder).await?;
        }
        let _ = tokio::time::timeout_at(deadline, self.conn.terminals.release_all()).await;
        self.sandbox_cleanup.run();
        self.finish_stop();
        Ok(())
    }

    async fn finish_serving_stop(&mut self, ladder: StopLadder) -> Result<(), ClientError> {
        #[cfg(any(unix, windows))]
        {
            self.process
                .finish_watched_stop(ladder)
                .await
                .map_err(|error| std::io::Error::other(error).into())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = ladder;
            Err(ClientError::Unsupported("provider shutdown".to_owned()))
        }
    }

    async fn stop_inner(&mut self, checked: bool) -> Result<(), ClientError> {
        if self.stopped {
            return if checked {
                self.confirm_shutdown().await
            } else {
                Ok(())
            };
        }
        if let Some(cancel) = &self.scoped_cancel {
            cancel.send_replace(true);
        }
        self.sandbox_cleanup.run();
        self.conn.terminals.release_all().await;
        #[cfg(any(unix, windows))]
        {
            let conn = self.conn.clone();
            let process = &mut self.process;
            if matches!(process.try_wait(), Ok(None)) {
                // Each stop step settles the whole tree before the next wait observes the
                // provider's exit; a cancelled stop resumes its own exchange.
                // Checked callers have to reach TERM within their own shutdown budgets.
                let mut steps = if checked {
                    shutdown_steps(PROVIDER_GRACE)
                } else {
                    SHUTDOWN_STEPS
                }
                .into_iter();
                let mut exited = false;
                while let Some(step) = next_shutdown_step(&mut steps, exited) {
                    exited = match step {
                        ShutdownStep::CloseStdin => {
                            conn.writer.close().await;
                            false
                        }
                        ShutdownStep::Wait(Some(limit)) => {
                            tokio::time::timeout(limit, process.wait()).await.is_ok()
                        }
                        ShutdownStep::Wait(None) => {
                            let _ = process.wait().await;
                            true
                        }
                        ShutdownStep::Terminate | ShutdownStep::Kill => {
                            let ladder = match step {
                                ShutdownStep::Terminate => {
                                    StopLadder::graceful(PROVIDER_GRACE, PROVIDER_GRACE)
                                }
                                _ => StopLadder::immediate_force(PROVIDER_GRACE),
                            };
                            if checked {
                                process
                                    .stop_checked(ladder)
                                    .await
                                    .map_err(std::io::Error::other)?;
                            } else {
                                let _ = process.stop(ladder).await;
                            }
                            false
                        }
                    };
                }
            }
        }
        if checked {
            self.confirm_shutdown().await?;
        }
        self.finish_stop();
        Ok(())
    }

    fn finish_stop(&mut self) {
        self.agy_guard.take();
        self.conn.stderr.stop();
        self.conn.state().reset();
        *self.conn.active_prompt() = None;
        self.session_id = None;
        self.stopped = true;
    }

    async fn confirm_shutdown(&mut self) -> Result<(), ClientError> {
        self.stop_process_checked(StopLadder::immediate_force(PROVIDER_GRACE))
            .await
    }

    async fn stop_process_checked(&mut self, ladder: StopLadder) -> Result<(), ClientError> {
        #[cfg(any(unix, windows))]
        {
            self.process
                .stop_checked(ladder)
                .await
                .map_err(|error| std::io::Error::other(error).into())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = ladder;
            Err(ClientError::Unsupported("provider shutdown".to_owned()))
        }
    }
}
