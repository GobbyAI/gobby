use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpLaunchOptions, AgyGuardConfig, ChildEnvironment, ClientError,
    SandboxOptions, SandboxPrepare, SessionId, SupervisorCommand, normalize_available_commands,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::output;
use super::running::{RunningClient, RunningClients, Slot};
use crate::acp_lifecycle::LifecycleError;
use crate::hosts::launch::{ProviderLaunch, SandboxPolicy};
use crate::hosts::state::{Callbacks, STOP_LIMIT};
use crate::hosts::{ProviderHost, StopOutcome, UNAVAILABLE};
use crate::turn_output::TurnStreamError;
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

const REQUEST_LIMIT: Duration = Duration::from_secs(30);

/// Explicit launch configuration for a registered ACP provider.
pub struct AcpProviderConfig {
    pub name: String,
    pub display_name: String,
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub environment: ChildEnvironment,
    pub supervisor: SupervisorCommand,
    pub sandbox_prepare: Option<SandboxPrepare>,
    pub agy_guard: Option<AgyGuardConfig>,
    #[cfg(test)]
    pub(crate) test_request_timeout: Option<Duration>,
    pub supports_cached_auth: bool,
}

/// Opt-in provider host. The default chat registry leaves ACP unavailable.
pub struct ConfiguredAcpHost {
    pub(crate) config: Arc<AcpProviderConfig>,
    clients: Arc<RunningClients>,
    operations: Arc<RunningClients>,
    #[cfg(test)]
    pub(crate) stop_failures: Arc<std::sync::atomic::AtomicUsize>,
}

impl ConfiguredAcpHost {
    /// Prepare an AGY ACP host with its registered guard.
    pub fn new_agy(
        mut config: AcpProviderConfig,
        guard: PathBuf,
        inner_deadline: Duration,
    ) -> Result<Self, String> {
        config.agy_guard =
            Some(AgyGuardConfig::new(guard, inner_deadline).map_err(|error| error.to_string())?);
        Self::new(config)
    }

    pub fn new(config: AcpProviderConfig) -> Result<Self, String> {
        if config.name.trim().is_empty()
            || !config.executable.is_absolute()
            || !config.supervisor.executable.is_absolute()
        {
            return Err("ACP requires a provider name and absolute executable paths".into());
        }
        if (config.name == "agy") != config.agy_guard.is_some() {
            return Err("AGY ACP requires a managed tool guard".into());
        }
        let clients = Arc::new(RunningClients::default());
        Ok(Self {
            config: Arc::new(config),
            #[cfg(test)]
            stop_failures: clients.stop_failures.clone(),
            clients,
            operations: Arc::new(RunningClients::default()),
        })
    }

    pub(crate) fn reserve_lifecycle(
        &self,
        session_id: &str,
    ) -> Result<impl Drop + '_, LifecycleError> {
        self.clients
            .reserve_lifecycle(session_id)
            .map_err(|_| LifecycleError::Internal)
    }

    #[cfg(test)]
    pub(crate) fn fail_operation_stops(&self, failures: usize) {
        self.operations
            .stop_failures
            .store(failures, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) async fn operate(
        &self,
        target: TurnIdentity,
        options: AcpLaunchOptions,
        callbacks: AcpCallbacks,
        before_request: impl Future<Output = Result<(), LifecycleError>> + Send,
        method: &str,
        params: Value,
    ) -> Result<Value, LifecycleError> {
        self.clients
            .finish_session(&target.session_id, false)
            .await
            .map_err(|_| LifecycleError::Internal)?;
        self.operations
            .finish_session(&target.session_id, true)
            .await
            .map_err(|_| LifecycleError::Internal)?;
        let mut retirement = OperationRetirement {
            clients: &self.operations,
            target: &target,
            armed: true,
        };
        let started = self
            .operations
            .start(target.clone(), move |_| async move {
                let (client, retiring) =
                    match AcpClient::start_with_checked_cleanup(options, callbacks).await {
                        Ok(client) => (client, false),
                        Err(failure) => (*failure.unconfirmed.ok_or(UNAVAILABLE)?, true),
                    };
                Ok((
                    RunningClient {
                        client,
                        retiring,
                        launch: None,
                    },
                    !retiring,
                ))
            })
            .await
            .map_err(|_| LifecycleError::Internal)?;
        if !started {
            retirement.armed = false;
            return Err(LifecycleError::Internal);
        }
        let slot = self
            .operations
            .get(&target)
            .ok_or(LifecycleError::Internal)?;
        let result = async {
            let mut slot = slot.lock().await;
            let live = slot
                .as_mut()
                .filter(|live| !live.retiring)
                .ok_or(LifecycleError::Internal)?;
            before_request.await?;
            live.client
                .session_request(method, params)
                .await
                .map_err(|error| match error {
                    ClientError::Unsupported(_) => LifecycleError::CapabilityUnsupported,
                    _ => LifecycleError::Internal,
                })?;
            Ok(live.client.session_capabilities())
        }
        .await;
        let stopped = self
            .operations
            .stop(&target)
            .await
            .map_err(|_| LifecycleError::Internal);
        retirement.armed = false;
        stopped?;
        if result.is_ok() {
            self.clients
                .finish_session(&target.session_id, true)
                .await
                .map_err(|_| LifecycleError::Internal)?;
        }
        result
    }
}

struct OperationRetirement<'a> {
    clients: &'a Arc<RunningClients>,
    target: &'a TurnIdentity,
    armed: bool,
}

impl Drop for OperationRetirement<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Some(slot) = self.clients.get(self.target)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let clients = self.clients.clone();
            let target = self.target.clone();
            runtime.spawn(async move {
                let _ = clients.stop_existing(&target, slot).await;
            });
        }
    }
}

impl AcpProviderConfig {
    pub(crate) fn options(&self, cwd: &Path, sandbox: Option<SandboxOptions>) -> AcpLaunchOptions {
        AcpLaunchOptions {
            cli_name: self.name.clone(),
            display_name: self.display_name.clone(),
            cli_path: Some(self.executable.clone()),
            base_args: self.args.clone(),
            extra_args: Vec::new(),
            base_env: self.environment.clone(),
            env_overrides: Default::default(),
            required_env: Default::default(),
            cwd: cwd.to_owned(),
            roots: vec![cwd.to_owned()],
            additional_directories: Vec::new(),
            session_id: None,
            request_timeout: {
                #[cfg(test)]
                let request_timeout = self.test_request_timeout.unwrap_or(REQUEST_LIMIT);
                #[cfg(not(test))]
                let request_timeout = REQUEST_LIMIT;
                request_timeout
            },
            prompt_timeout: None,
            protocol_version: 1,
            auto_session: false,
            supports_cached_auth: self.supports_cached_auth,
            model: None,
            reasoning_effort: None,
            purpose: "native chat".into(),
            sandbox,
            supervisor: self.supervisor.clone(),
        }
    }

    pub(crate) fn callbacks(&self, daemon_port: u16, websocket_port: u16) -> AcpCallbacks {
        let sandbox_prepare = self.sandbox_prepare.as_ref().map(|prepare| {
            let prepare = prepare.clone();
            let prepare: SandboxPrepare = Arc::new(move |mut request| {
                request.daemon_port = daemon_port;
                request.websocket_port = websocket_port;
                prepare(request)
            });
            prepare
        });
        AcpCallbacks {
            sandbox_prepare,
            agy_guard: self.agy_guard.clone(),
            ..Default::default()
        }
    }
}

pub(super) struct SessionLaunch {
    cwd: PathBuf,
    model: String,
    reasoning_effort: Option<String>,
    resume: Option<String>,
    sandbox: Option<Value>,
    run_id: String,
    daemon_port: u16,
    websocket_port: u16,
    system_prompt: Option<String>,
    first_prompt: Arc<Mutex<Option<String>>>,
    rewrite_guidance: Arc<Mutex<Option<String>>>,
    pub(super) connection: Arc<()>,
    has_history: bool,
    awaiting_prompt: bool,
}

enum ConnectionFailure {
    Retain(Option<Box<AcpClient>>),
    Attach(Box<AcpClient>),
}

impl ConnectionFailure {
    async fn retain(self, clients: &RunningClients, slot: &Slot) -> Option<RunningClient> {
        match self {
            Self::Retain(client) => client.map(|client| RunningClient {
                client: *client,
                retiring: true,
                launch: None,
            }),
            Self::Attach(client) => {
                let mut running = RunningClient {
                    client: *client,
                    retiring: false,
                    launch: None,
                };
                match tokio::time::timeout(STOP_LIMIT, clients.pause(slot, &mut running)).await {
                    Ok(Ok(())) => None,
                    _ => Some(running),
                }
            }
        }
    }
}

impl SessionLaunch {
    pub(super) fn remember_session(&mut self, client: &AcpClient) {
        self.rewrite_guidance = Arc::new(Mutex::new(None));
        if self.has_history
            && let Some(id) = client.session_id()
        {
            self.resume = Some(id.0.clone());
        }
    }

    async fn connect(
        &self,
        config: &AcpProviderConfig,
        model: Option<&str>,
        slot: &Slot,
    ) -> Result<(AcpClient, Value), ConnectionFailure> {
        let sandbox = self.sandbox.as_ref().map(|policy| SandboxOptions {
            policy: policy.clone(),
            run_id: Some(self.run_id.clone()),
        });
        let mut options = config.options(&self.cwd, sandbox);
        options.model = Some(model.unwrap_or(&self.model).to_owned());
        options.reasoning_effort = self.reasoning_effort.clone();
        let attach_limit = options.request_timeout.saturating_mul(3);
        let mut client = AcpClient::start_with_serving_stop(
            options,
            config.callbacks(self.daemon_port, self.websocket_port),
            slot.serving_stopped(),
        )
        .await
        .map_err(|failure| ConnectionFailure::Retain(failure.unconfirmed))?;
        match slot
            .before_serving_stop(tokio::time::timeout(
                attach_limit,
                self.attach(&mut client, model),
            ))
            .await
        {
            Ok(Ok(Ok((reply, fresh))))
                if client
                    .session_id()
                    .is_some_and(|id| !id.0.trim().is_empty()) =>
            {
                if fresh {
                    *self
                        .first_prompt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        self.system_prompt.clone();
                }
                Ok((client, reply))
            }
            Err(_) => Err(ConnectionFailure::Retain(Some(Box::new(client)))),
            _ => Err(ConnectionFailure::Attach(Box::new(client))),
        }
    }

    async fn attach(
        &self,
        client: &mut AcpClient,
        model: Option<&str>,
    ) -> Result<(Value, bool), ClientError> {
        if let Some(id) = self.resume.as_ref().filter(|id| !id.trim().is_empty()) {
            let result = client
                .session_request(
                    "session/resume",
                    json!({
                        "sessionId": id,
                        "cwd": self.cwd,
                        "model": model.unwrap_or(&self.model),
                        "reasoningEffort": self.reasoning_effort,
                    }),
                )
                .await;
            if !matches!(result, Err(ClientError::Unsupported(_))) {
                return result.map(|reply| (reply, false));
            }
            let result = client.load_session(&SessionId(id.clone()), None).await;
            if !matches!(result, Err(ClientError::Unsupported(_))) {
                return result.map(|reply| (reply, false));
            }
        }
        if self.has_history {
            return Err(ClientError::Unsupported(
                "session/resume or session/load".into(),
            ));
        }
        client.create_session(None).await.map(|reply| (reply, true))
    }
}

fn check_live_history(live: &mut RunningClient) -> Result<(), String> {
    let launch = live.launch.as_ref().ok_or(UNAVAILABLE)?;
    if !live.retiring
        && !live.client.process_has_exited()
        && launch.has_history
        && !live.client.can_resume_or_load()
    {
        return Err(UNAVAILABLE.into());
    }
    Ok(())
}

async fn reconnect(
    clients: &RunningClients,
    slot: &Slot,
    config: &AcpProviderConfig,
    running: &mut RunningClient,
    model: Option<&str>,
) -> Result<(), TurnStreamError> {
    tokio::time::timeout(STOP_LIMIT, clients.pause(slot, running))
        .await
        .map_err(|_| TurnStreamError::Internal)?
        .map_err(|_| TurnStreamError::Internal)?;
    let launch = running.launch.as_mut().ok_or(TurnStreamError::Internal)?;
    match launch.connect(config, model, slot).await {
        Ok((client, _)) => {
            running.client = client;
            launch.connection = Arc::new(());
            // A switch is published by its caller only after joining this task.
            running.retiring = model.is_some();
            launch.awaiting_prompt = true;
            Ok(())
        }
        Err(failure) => {
            if let Some(unconfirmed) = failure.retain(clients, slot).await {
                running.client = unconfirmed.client;
            }
            Err(TurnStreamError::Internal)
        }
    }
}

impl ProviderHost for ConfiguredAcpHost {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let model = launch
                .model
                .filter(|model| !model.trim().is_empty())
                .ok_or(UNAVAILABLE)?;
            if !launch.cwd.is_absolute() {
                return Err(UNAVAILABLE.into());
            }
            let sandbox = match launch.sandbox.policy {
                SandboxPolicy::Disabled => None,
                SandboxPolicy::Enabled(policy)
                    if policy["enabled"] == true && self.config.sandbox_prepare.is_some() =>
                {
                    Some(policy)
                }
                SandboxPolicy::Enabled(_) => return Err(UNAVAILABLE.into()),
            };
            let session_ref = launch
                .session_ref
                .unwrap_or_else(|| request.target.session_id.clone());
            let saved_history = launch
                .provider_resume_id
                .as_ref()
                .is_some_and(|id| !id.trim().is_empty());
            let settings = SessionLaunch {
                cwd: launch.cwd,
                model,
                reasoning_effort: launch.reasoning_effort,
                resume: launch.provider_resume_id,
                sandbox,
                run_id: request.target.session_id.clone(),
                daemon_port: launch.daemon_port,
                websocket_port: launch.websocket_port,
                system_prompt: launch.system_prompt_override,
                first_prompt: Arc::new(Mutex::new(None)),
                rewrite_guidance: Arc::new(Mutex::new(None)),
                connection: Arc::new(()),
                has_history: saved_history,
                awaiting_prompt: true,
            };
            let worktree_path = settings.cwd.to_str().map(str::to_owned);
            let config = self.config.clone();
            self.clients.discard_paused(&request.target).await?;
            let clients = self.clients.clone();
            let operations = self.operations.clone();
            let target = request.target.clone();
            let commands = self
                .clients
                .start(request.target.clone(), move |slot| async move {
                    slot.before_serving_stop(operations.finish_session(&target.session_id, true))
                        .await??;
                    let (client, reply) = match settings.connect(&config, None, &slot).await {
                        Ok(connection) => connection,
                        Err(failure) => {
                            let mut running =
                                failure.retain(&clients, &slot).await.ok_or(UNAVAILABLE)?;
                            running.launch = Some(settings);
                            return Ok((running, Err(UNAVAILABLE.to_owned())));
                        }
                    };
                    let commands = reply.get("availableCommands").map(|value| {
                        normalize_available_commands(value)
                            .into_iter()
                            .filter_map(|value| value["name"].as_str().map(str::to_owned))
                            .collect()
                    });
                    Ok((
                        RunningClient {
                            client,
                            retiring: false,
                            launch: Some(settings),
                        },
                        Ok(commands),
                    ))
                })
                .await??;
            Ok(TurnSession {
                config: LiveConfig {
                    mode: launch.permission_mode,
                    provider: Some(self.config.name.clone()),
                    agent_name: request
                        .pending
                        .as_ref()
                        .and_then(|pending| pending.agent_name.clone()),
                    workspace_generation: launch.workspace_generation,
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                session_ref,
                current_branch: None,
                worktree_path,
                plan_auto_switch: false,
                available_commands: commands,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let slot = self
                .clients
                .get(&request.target)
                .ok_or(TurnStreamError::Internal)?;
            let mut running = slot.lock_owned().await;
            if !self.clients.allows_turn(&request.target, &slot) {
                return Err(TurnStreamError::Internal);
            }
            slot.before_serving_stop(
                self.operations
                    .finish_session(&request.target.session_id, true),
            )
            .await
            .map_err(|_| TurnStreamError::Internal)?
            .map_err(|_| TurnStreamError::Internal)?;
            let live = running.as_mut().ok_or(TurnStreamError::Internal)?;
            if live.retiring || live.client.process_has_exited() {
                let clients = self.clients.clone();
                let reconnect_slot = slot.clone();
                let config = self.config.clone();
                // Stop joins this reservation even if the turn drops its future.
                running = tokio::spawn(async move {
                    let live = running.as_mut().ok_or(TurnStreamError::Internal)?;
                    reconnect(&clients, &reconnect_slot, &config, live, None).await?;
                    Ok::<_, TurnStreamError>(running)
                })
                .await
                .map_err(|_| TurnStreamError::Internal)??;
            }
            if !self.clients.allows_turn(&request.target, &slot) {
                return Err(TurnStreamError::Internal);
            }
            let live = running.as_mut().ok_or(TurnStreamError::Internal)?;
            let session_id = live
                .client
                .session_id()
                .ok_or(TurnStreamError::Internal)?
                .0
                .clone();
            let launch = live.launch.as_mut().ok_or(TurnStreamError::Internal)?;
            let first_prompt = launch.first_prompt.clone();
            let connection = launch.connection.clone();
            let rewrite_guidance = launch.rewrite_guidance.clone();
            let guidance = rewrite_guidance
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .filter(|_| {
                    request
                        .content
                        .trim()
                        .eq_ignore_ascii_case(output::AGY_REWRITE_RETRY)
                });
            let input = output::prompt_input(request, &first_prompt, guidance.as_deref());
            let tools = output::ToolObservations::new(&self.config.name);
            let permission = tools.permission(callbacks.clone(), request.request_id.clone());
            // A failed or cancelled write may already have reached the provider.
            launch.has_history = true;
            let prompt = slot
                .before_serving_stop(live.client.send_with_scoped_permissions(input, permission))
                .await
                .map_err(|_| TurnStreamError::Internal)?;
            if prompt.is_ok() {
                launch.awaiting_prompt = false;
            } else {
                let _ = tokio::time::timeout(STOP_LIMIT, self.clients.pause(&slot, live)).await;
            }
            drop(running);
            let prompt = prompt.map_err(output::stream_error)?;
            match output::stream(
                prompt,
                session_id,
                request,
                output,
                callbacks,
                tools,
                output::PromptContext {
                    first_prompt,
                    rewrite_guidance,
                },
            )
            .await
            {
                Ok(completion) => Ok(completion),
                Err(failure) => {
                    let error = match failure {
                        output::StreamFailure::Stream(error) => error,
                        output::StreamFailure::UnapprovedTool => {
                            tracing::warn!("ACP provider reported an unapproved tool event");
                            TurnStreamError::Internal
                        }
                    };
                    let _ = self
                        .clients
                        .pause_existing(&request.target, slot, &connection)
                        .await;
                    Err(error)
                }
            }
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(slot) = self.clients.get(target)
                && let Some(live) = slot.lock().await.as_mut()
            {
                if self.config.name == "agy"
                    || live
                        .launch
                        .as_ref()
                        .is_some_and(|launch| launch.awaiting_prompt)
                {
                    // The interrupted turn never took ownership of this launch.
                    return self.clients.pause(&slot, live).await;
                }
                if !live.retiring {
                    return slot
                        .before_serving_stop(live.client.cancel())
                        .await?
                        .map_err(|_| UNAVAILABLE.into());
                }
            }
            Ok(())
        })
    }

    fn check_effort_relaunch<'a>(
        &'a self,
        target: &'a TurnIdentity,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let Some(slot) = self.clients.get_for_turn(target)? else {
                return Ok(());
            };
            let mut running = tokio::time::timeout(STOP_LIMIT, slot.lock())
                .await
                .map_err(|_| UNAVAILABLE)?;
            if !self.clients.allows_turn(target, &slot) {
                return Err(UNAVAILABLE.into());
            }
            running.as_mut().map_or(Ok(()), check_live_history)
        })
    }

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if model.trim().is_empty() {
                return Err(UNAVAILABLE.into());
            }
            let slot = self.clients.get(target).ok_or(UNAVAILABLE)?;
            let mut running = tokio::time::timeout(STOP_LIMIT, slot.lock_owned())
                .await
                .map_err(|_| UNAVAILABLE)?;
            if !self.clients.allows_turn(target, &slot) {
                return Err(UNAVAILABLE.into());
            }
            slot.before_serving_stop(self.operations.finish_session(&target.session_id, true))
                .await??;
            let live = running.as_mut().ok_or(UNAVAILABLE)?;
            check_live_history(live)?;
            if !self.clients.allows_turn(target, &slot) {
                return Err(UNAVAILABLE.into());
            }
            let clients = self.clients.clone();
            let reconnect_slot = slot.clone();
            let config = self.config.clone();
            let model = model.to_owned();
            let switch = tokio::spawn(async move {
                let live = running.as_mut().ok_or(UNAVAILABLE)?;
                reconnect(&clients, &reconnect_slot, &config, live, Some(&model))
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                Ok::<_, &'static str>((running, model))
            });
            // The worker retains the slot and its child if the caller drops the handle.
            let (mut running, model) = switch.await.map_err(|_| UNAVAILABLE)??;
            if !self.clients.allows_turn(target, &slot) {
                return Err(UNAVAILABLE.into());
            }
            let live = running.as_mut().ok_or(UNAVAILABLE)?;
            live.launch.as_mut().ok_or(UNAVAILABLE)?.model = model;
            live.retiring = false;
            Ok(())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(self.clients.stop(target))
    }

    fn stop_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: tokio::time::Instant,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(self.clients.stop_serving(target, deadline))
    }
}
