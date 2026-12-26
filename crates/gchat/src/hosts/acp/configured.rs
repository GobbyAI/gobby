use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpLaunchOptions, ChildEnvironment, ClientError, SandboxOptions,
    SandboxPrepare, SessionId, SupervisorCommand, normalize_available_commands,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::output;
use super::running::{RunningClient, RunningClients};
use crate::acp_lifecycle::LifecycleError;
use crate::hosts::launch::{ProviderLaunch, SandboxPolicy};
use crate::hosts::state::{Callbacks, STOP_LIMIT};
use crate::hosts::{ProviderHost, StopOutcome, UNAVAILABLE};
use crate::turn_output::TurnStreamError;
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

/// Explicit launch configuration for a registered ACP provider.
pub struct AcpProviderConfig {
    pub name: String,
    pub display_name: String,
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub environment: ChildEnvironment,
    pub supervisor: SupervisorCommand,
    pub sandbox_prepare: Option<SandboxPrepare>,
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
    pub fn new(config: AcpProviderConfig) -> Result<Self, String> {
        if config.name.trim().is_empty()
            || !config.executable.is_absolute()
            || !config.supervisor.executable.is_absolute()
        {
            return Err("ACP requires a provider name and absolute executable paths".into());
        }
        Ok(Self {
            config: Arc::new(config),
            clients: Arc::new(RunningClients::default()),
            operations: Arc::new(RunningClients::default()),
            #[cfg(test)]
            stop_failures: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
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
            .stop_session(&target.session_id)
            .await
            .map_err(|_| LifecycleError::Internal)?;
        self.operations
            .stop(&target)
            .await
            .map_err(|_| LifecycleError::Internal)?;
        let mut retirement = OperationRetirement {
            clients: &self.operations,
            target: &target,
            armed: true,
        };
        self.operations
            .start(target.clone(), async move {
                let client = AcpClient::start(options, callbacks)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                Ok((
                    RunningClient {
                        client,
                        retiring: false,
                        launch: None,
                    },
                    (),
                ))
            })
            .await
            .map_err(|_| LifecycleError::Internal)?;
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
            request_timeout: Duration::from_secs(30),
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
    first_prompt: Arc<Mutex<Option<String>>>,
}

impl SessionLaunch {
    async fn connect(
        &self,
        config: &AcpProviderConfig,
    ) -> Result<(AcpClient, Result<Value, String>), String> {
        let sandbox = self.sandbox.as_ref().map(|policy| SandboxOptions {
            policy: policy.clone(),
            run_id: Some(self.run_id.clone()),
        });
        let mut options = config.options(&self.cwd, sandbox);
        options.model = Some(self.model.clone());
        options.reasoning_effort = self.reasoning_effort.clone();
        let mut client = AcpClient::start(
            options,
            config.callbacks(self.daemon_port, self.websocket_port),
        )
        .await
        .map_err(|_| UNAVAILABLE)?;
        let reply = self
            .attach(&mut client)
            .await
            .map_err(|_| UNAVAILABLE.to_owned())
            .and_then(|reply| {
                client
                    .session_id()
                    .filter(|id| !id.0.trim().is_empty())
                    .map(|_| reply)
                    .ok_or_else(|| UNAVAILABLE.to_owned())
            });
        Ok((client, reply))
    }

    async fn attach(&self, client: &mut AcpClient) -> Result<Value, ClientError> {
        if let Some(id) = self.resume.as_ref().filter(|id| !id.trim().is_empty()) {
            let result = client
                .session_request(
                    "session/resume",
                    json!({
                        "sessionId": id,
                        "cwd": self.cwd,
                        "model": self.model,
                        "reasoningEffort": self.reasoning_effort,
                    }),
                )
                .await;
            if !matches!(result, Err(ClientError::Unsupported(_))) {
                return result;
            }
            let result = client.load_session(&SessionId(id.clone()), None).await;
            if !matches!(result, Err(ClientError::Unsupported(_))) {
                return result;
            }
        }
        client.create_session(None).await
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
            let settings = SessionLaunch {
                cwd: launch.cwd,
                model,
                reasoning_effort: launch.reasoning_effort,
                resume: launch.provider_resume_id,
                sandbox,
                run_id: request.target.session_id.clone(),
                daemon_port: launch.daemon_port,
                websocket_port: launch.websocket_port,
                first_prompt: Arc::new(Mutex::new(launch.system_prompt_override)),
            };
            let worktree_path = settings.cwd.to_str().map(str::to_owned);
            let config = self.config.clone();
            let commands = self
                .clients
                .start(request.target.clone(), async move {
                    let (client, reply) = settings.connect(&config).await?;
                    let commands = reply.map(|reply| {
                        reply.get("availableCommands").map(|value| {
                            normalize_available_commands(value)
                                .into_iter()
                                .filter_map(|value| value["name"].as_str().map(str::to_owned))
                                .collect()
                        })
                    });
                    Ok((
                        RunningClient {
                            client,
                            retiring: false,
                            launch: Some(settings),
                        },
                        commands,
                    ))
                })
                .await?;
            let commands = match commands {
                Ok(commands) => commands,
                Err(error) => {
                    self.clients.stop(&request.target).await?;
                    return Err(error);
                }
            };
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
            let mut running = slot.lock().await;
            let live = running
                .as_mut()
                .filter(|live| !live.retiring)
                .ok_or(TurnStreamError::Internal)?;
            if live.client.session_id().is_none() {
                let launch = live.launch.as_ref().ok_or(TurnStreamError::Internal)?;
                let (client, reply) = launch
                    .connect(&self.config)
                    .await
                    .map_err(|_| TurnStreamError::Internal)?;
                live.client = client;
                if reply.is_err() {
                    drop(running);
                    let _ = self.clients.stop(&request.target).await;
                    return Err(TurnStreamError::Internal);
                }
            }
            let session_id = live
                .client
                .session_id()
                .ok_or(TurnStreamError::Internal)?
                .0
                .clone();
            let first_prompt = live
                .launch
                .as_ref()
                .ok_or(TurnStreamError::Internal)?
                .first_prompt
                .clone();
            let input = output::prompt_input(request, &first_prompt);
            let tools = output::ToolObservations::default();
            let permission = tools.permission(callbacks.clone(), request.request_id.clone());
            let prompt = live
                .client
                .send_with_scoped_permissions(input, permission)
                .await
                .map_err(output::stream_error)?;
            drop(running);
            match output::stream(
                prompt,
                session_id,
                request,
                output,
                callbacks,
                tools,
                first_prompt,
            )
            .await
            {
                Ok(completion) => Ok(completion),
                Err(output::StreamFailure::Stream(error)) => Err(error),
                Err(output::StreamFailure::UnapprovedTool) => {
                    let _ = self.clients.stop_existing(&request.target, slot).await;
                    Err(TurnStreamError::Internal)
                }
            }
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(slot) = self.clients.get(target)
                && let Some(live) = slot.lock().await.as_mut()
                && !live.retiring
            {
                return live.client.cancel().await.map_err(|_| UNAVAILABLE.into());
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
            if model.trim().is_empty() {
                return Err(UNAVAILABLE.into());
            }
            let slot = self.clients.get(target).ok_or(UNAVAILABLE)?;
            tokio::time::timeout(STOP_LIMIT, async {
                let mut slot = slot.lock().await;
                let live = slot
                    .as_mut()
                    .filter(|live| !live.retiring)
                    .ok_or(UNAVAILABLE)?;
                let resume = live.client.session_id().map(|id| id.0.clone());
                live.stop().await?;
                let launch = live.launch.as_mut().ok_or(UNAVAILABLE)?;
                launch.model = model.to_owned();
                if resume.is_some() {
                    launch.resume = resume;
                }
                live.retiring = false;
                Ok(())
            })
            .await
            .map_err(|_| UNAVAILABLE.to_owned())?
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(self.clients.stop(target))
    }
}
