use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::atomic::Ordering;

use gobby_core::acp::codex::{
    CodexClient, CodexLaunchOptions, CodexSandboxAuthority, CodexThread, CodexThreadOptions,
};
use gobby_core::acp::{
    ChildEnvironment, ClientError, SandboxOptions, SandboxPrepare, SandboxRequest, SessionId,
    SupervisorCommand,
};
use gobby_core::child::{BASE_ENV_ALLOW, EnvPolicy, compose_env};
use serde_json::json;
use tokio::time::Instant;

use super::Authority;
use super::approvals::Approvals;
use crate::hosts::connect_task::ConnectCancel;
use crate::hosts::launch::{ProviderLaunch, SandboxPolicy};
use crate::ws_turn::TurnIdentity;

#[derive(Clone, Default)]
pub(super) struct ProcessConfig {
    pub(super) executable: PathBuf,
    pub(super) supervisor: Option<SupervisorCommand>,
    pub(super) sandbox_prepare: Option<SandboxPrepare>,
    pub(super) parent_env: Option<ChildEnvironment>,
}

pub(super) struct Connection {
    pub(super) client: CodexClient,
    pub(super) thread: CodexThread,
    pub(super) authority: Arc<Authority>,
    pub(super) approvals: Arc<Approvals>,
    pub(super) retired: AtomicBool,
    pub(super) transcript_root: Option<PathBuf>,
    #[cfg(test)]
    pub(super) refuse_next_stop: AtomicBool,
}

pub(super) enum ConnectFailure {
    Unavailable,
    Unreaped(Box<CodexClient>),
}

impl Connection {
    pub(super) async fn stop(&self, deadline: Option<Instant>) -> Result<(), ClientError> {
        #[cfg(test)]
        if self.refuse_next_stop.swap(false, Ordering::AcqRel) {
            return Err(ClientError::Io(std::io::Error::other(
                "fixture stop refused",
            )));
        }
        stop_client(&self.client, deadline).await
    }
}

pub(super) async fn stop_client(
    client: &CodexClient,
    deadline: Option<Instant>,
) -> Result<(), ClientError> {
    if let Some(deadline) = deadline {
        client.stop_serving(deadline).await
    } else {
        client.stop().await
    }
}

async fn retire_failed(client: CodexClient, cancel: &ConnectCancel) -> ConnectFailure {
    let stopped = tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        result = client.stop() => result.is_ok(),
    };
    if stopped {
        ConnectFailure::Unavailable
    } else {
        ConnectFailure::Unreaped(Box::new(client))
    }
}

impl ProcessConfig {
    pub(super) async fn connect(
        &self,
        target: &TurnIdentity,
        launch: &ProviderLaunch,
        resume: Option<&str>,
        model: Option<String>,
        cancel: &ConnectCancel,
    ) -> Result<Connection, ConnectFailure> {
        if !self.executable.is_absolute() || cancel.is_cancelled() {
            return Err(ConnectFailure::Unavailable);
        }
        let supervisor = self
            .supervisor
            .as_ref()
            .ok_or(ConnectFailure::Unavailable)?;
        let cwd = tokio::fs::canonicalize(&launch.cwd)
            .await
            .map_err(|_| ConnectFailure::Unavailable)?;
        let cwd_text = cwd.to_str().ok_or(ConnectFailure::Unavailable)?;
        let allow: Vec<_> = BASE_ENV_ALLOW
            .iter()
            .copied()
            .chain(["CODEX_HOME"])
            .collect();
        let parent_env = match &self.parent_env {
            Some(env) => compose_env(
                env,
                &EnvPolicy::Clear {
                    allow: &allow,
                    overlay: ChildEnvironment::new(),
                },
            ),
            None => compose_env(
                &std::env::vars_os().collect(),
                &EnvPolicy::Clear {
                    allow: &allow,
                    overlay: ChildEnvironment::new(),
                },
            ),
        };
        let transcript_root = parent_env
            .get(OsStr::new("CODEX_HOME"))
            .map(PathBuf::from)
            .or_else(|| {
                parent_env
                    .get(OsStr::new("HOME"))
                    .map(|home| PathBuf::from(home).join(".codex"))
            })
            .filter(|root| root.is_absolute())
            .map(|root| root.join("sessions"));
        let mut options = CodexLaunchOptions {
            command: self.executable.clone(),
            parent_env,
            experimental_api: true,
            ..CodexLaunchOptions::default()
        };
        let mut sandbox = CodexSandboxAuthority::WorkspaceWrite {
            exclude_slash_tmp: false,
            exclude_tmpdir_env_var: false,
        };
        let mut sandbox_mode = "workspace-write";
        if let SandboxPolicy::Enabled(policy) = &launch.sandbox.policy {
            let prepare = self
                .sandbox_prepare
                .as_ref()
                .ok_or(ConnectFailure::Unavailable)?;
            let argv = options.app_server_argv();
            let prepared = prepare(SandboxRequest {
                options: SandboxOptions {
                    policy: policy.clone(),
                    run_id: None,
                },
                provider: "codex".into(),
                workspace: cwd.clone(),
                prompt_file: None,
                daemon_port: launch.daemon_port,
                websocket_port: launch.websocket_port,
                api_base: None,
                argv: argv.clone(),
                env: options.parent_env.clone(),
            })
            .await
            .map_err(|_| ConnectFailure::Unavailable)?;
            if prepared.argv.len() > argv.len() && prepared.argv.ends_with(&argv) {
                sandbox = CodexSandboxAuthority::DangerFullAccess;
                sandbox_mode = "danger-full-access";
            } else if policy["mode"].as_str() == Some("restrictive") {
                sandbox = CodexSandboxAuthority::ReadOnly;
                sandbox_mode = "read-only";
            }
            options.prepared_launch = Some(prepared);
        }
        if cancel.is_cancelled() {
            if let Some(prepared) = options.prepared_launch.take() {
                (prepared.cleanup)();
            }
            return Err(ConnectFailure::Unavailable);
        }
        let resume = resume.map(|id| SessionId(id.into()));
        let authority = Authority::new(cwd_text.into(), resume.clone(), sandbox);
        let approvals = Arc::new(Approvals::default());
        // Permit approval decisions in fake-provider tests until the live wire is verified.
        let (mut client, initialize) = CodexClient::spawn_supervised(
            options,
            approvals.callbacks(cfg!(all(test, unix))),
            supervisor,
        )
        .await
        .map_err(|_| ConnectFailure::Unavailable)?;
        let initialized = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            result = initialize.run(&mut client) => result.is_ok(),
        };
        if !initialized {
            return Err(retire_failed(client, cancel).await);
        }
        client.register_notification_observer("thread/settings/updated", authority.observer());
        client.register_notification_observer("item/started", approvals.file_observer());
        let thread_options = CodexThreadOptions {
            cwd: Some(cwd),
            terminal_context: Some(json!({
                "gobby_session_id": target.session_id,
                "gobby_web_chat_child": "1",
            })),
            model,
            approval_policy: Some("on-request".into()),
            approvals_reviewer: Some("user".into()),
            sandbox: Some(sandbox_mode.into()),
            experimental_raw_events: true,
            ..CodexThreadOptions::default()
        };
        let thread = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            thread = async {
                match resume {
                    Some(id) => client.resume_thread_with_options(&id, thread_options).await,
                    None => client.start_thread(thread_options).await,
                }
            } => thread.ok(),
        };
        if let Some(thread) = thread
            && !cancel.is_cancelled()
            && let Some(sandbox) = thread.sandbox_authority
            && authority.bind(thread.id.clone(), sandbox)
        {
            return Ok(Connection {
                client,
                thread,
                authority,
                approvals,
                retired: AtomicBool::new(false),
                transcript_root,
                #[cfg(test)]
                refuse_next_stop: AtomicBool::new(false),
            });
        }
        Err(retire_failed(client, cancel).await)
    }
}
