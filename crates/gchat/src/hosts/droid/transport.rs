use std::ffi::OsString;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use gobby_core::acp::{SandboxOptions, SandboxPrepare, SandboxRequest};
use gobby_core::child::{
    BASE_ENV_ALLOW, ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec,
    StopLadder, Watchdog, compose_env,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::time::{Instant, timeout, timeout_at};

use super::super::connect_task::ConnectCancel;
use super::super::launch::{ProviderLaunch, SandboxPolicy};
use super::wire;
use crate::turn_output::TurnStreamError;
use crate::ws_turn::TurnIdentity;

const HOOKS_DISABLED: &str = "GOBBY_HOOKS_DISABLED";
const WEB_CHAT_CHILD: &str = "GOBBY_WEB_CHAT_CHILD";
const CHILD_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
const INIT_ID: &str = "gobby-init-1";
const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const START_LIMIT: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(3);
const REAP_LIMIT: Duration = Duration::from_secs(2);

pub(super) struct Connector {
    pub(super) program: PathBuf,
    pub(super) watchdog: PathBuf,
    pub(super) sandbox: Option<SandboxPrepare>,
    #[cfg(test)]
    pub(super) stop_failures: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Cleanup(Option<Box<dyn FnOnce() + Send>>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

pub(super) struct Connection {
    child: Option<OwnedChild>,
    cleanup: Cleanup,
    pipes: Option<(ChildStdin, BufReader<ChildStdout>)>,
    partial: Vec<u8>,
    sequence: u64,
    pub(super) sdk_session: String,
    pub(super) model: Option<String>,
    pub(super) active: bool,
    pub(super) writing: bool,
    pub(super) retiring: bool,
    pub(super) pending_permission: Option<Value>,
    #[cfg(test)]
    stop_failures: Arc<AtomicUsize>,
}

impl Connector {
    pub(super) async fn spawn(
        &self,
        launch: &ProviderLaunch,
        target: &TurnIdentity,
        cancel: &ConnectCancel,
    ) -> Result<Connection, TurnStreamError> {
        if !self.program.is_absolute() || !self.watchdog.is_absolute() {
            return Err(TurnStreamError::Internal);
        }
        let mut argv = vec![self.program.clone().into_os_string()];
        argv.extend(
            [
                "exec",
                "--input-format",
                "stream-jsonrpc",
                "--output-format",
                "stream-jsonrpc",
                "--auto",
                "low",
            ]
            .map(OsString::from),
        );
        let mut env = compose_env(
            &std::env::vars_os().collect(),
            &EnvPolicy::Clear {
                allow: BASE_ENV_ALLOW,
                overlay: ProviderEnvironment::new(),
            },
        );
        child_markers(&mut env);
        let mut cleanup = Cleanup::default();
        match &launch.sandbox.policy {
            SandboxPolicy::Disabled => {}
            SandboxPolicy::Enabled(policy) if policy["enabled"] == true => {
                let prepare = self.sandbox.as_ref().ok_or(TurnStreamError::Internal)?;
                let prepared = timeout(
                    START_LIMIT,
                    prepare(SandboxRequest {
                        options: SandboxOptions {
                            policy: policy.clone(),
                            run_id: Some(target.session_id.clone()),
                        },
                        provider: "droid".into(),
                        workspace: launch.cwd.clone(),
                        prompt_file: None,
                        daemon_port: launch.daemon_port,
                        websocket_port: launch.websocket_port,
                        api_base: None,
                        argv,
                        env: env.clone(),
                    }),
                )
                .await
                .map_err(|_| TurnStreamError::Timeout)?
                .map_err(|_| TurnStreamError::Internal)?;
                cleanup.0 = Some(prepared.cleanup);
                argv = prepared.argv;
                env.extend(prepared.environment_overlay);
                child_markers(&mut env);
            }
            SandboxPolicy::Enabled(_) => return Err(TurnStreamError::Internal),
        }
        let (program, args) = argv.split_first().ok_or(TurnStreamError::Internal)?;
        if !std::path::Path::new(program).is_absolute() {
            return Err(TurnStreamError::Internal);
        }
        let spec = ChildSpec::new(program.clone(), launch.cwd.clone())
            .args(args.iter().cloned())
            .env(
                ProviderEnvironment::new(),
                EnvPolicy::Clear {
                    allow: &[],
                    overlay: env,
                },
            )
            .stop(StopLadder::immediate_force(REAP_LIMIT))
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stderr(StdioSpec::Null);
        if cancel.is_cancelled() {
            return Err(TurnStreamError::Connection);
        }
        let mut child = OwnedChild::spawn(
            spec,
            OwnerLoss::ReapTree {
                watchdog: Watchdog::new(&self.watchdog),
            },
        )
        .await
        .map_err(|_| TurnStreamError::Connection)?;
        // Keep the child attached even when a required pipe is missing. Initialization will
        // fail and the session will retain it until checked shutdown confirms cleanup.
        let pipes = child
            .take_stdin()
            .zip(child.take_stdout().map(BufReader::new));
        Ok(Connection {
            child: Some(child),
            cleanup,
            pipes,
            partial: Vec::new(),
            sequence: 1,
            sdk_session: String::new(),
            model: None,
            active: false,
            writing: false,
            retiring: false,
            pending_permission: None,
            #[cfg(test)]
            stop_failures: self.stop_failures.clone(),
        })
    }
}

fn child_markers(env: &mut ProviderEnvironment) {
    *env = compose_env(
        env,
        &EnvPolicy::Inherit {
            remove: &[CHILD_TOKEN, HOOKS_DISABLED, WEB_CHAT_CHILD],
            overlay: ProviderEnvironment::new(),
        },
    );
    env.insert(HOOKS_DISABLED.into(), "1".into());
    env.insert(WEB_CHAT_CHILD.into(), "1".into());
}

impl Connection {
    pub(super) async fn initialize(
        &mut self,
        launch: &ProviderLaunch,
        resume: Option<&str>,
        model: Option<&str>,
    ) -> Result<(), TurnStreamError> {
        let mut params = json!({"machineId":"gobby-web-chat", "cwd":launch.cwd});
        if let Some(resume) = resume {
            params["sessionId"] = json!(resume);
        }
        if let Some(model) = model {
            params["modelId"] = json!(model);
        }
        if let Some(effort) = launch
            .reasoning_effort
            .as_deref()
            .filter(|value| *value != "auto")
        {
            params["reasoningEffort"] = json!(effort);
        }
        self.send(wire::request(INIT_ID, "droid.initialize_session", params))
            .await?;
        let deadline = Instant::now() + START_LIMIT;
        loop {
            let frame = self.receive(deadline).await?;
            if let Some(initialized) = wire::initialization(&frame, INIT_ID)? {
                if resume.is_some_and(|id| id != initialized.session_id) {
                    return Err(TurnStreamError::Internal);
                }
                self.sdk_session = initialized.session_id.into();
                self.model = initialized
                    .model
                    .map(str::to_owned)
                    .or_else(|| model.map(str::to_owned));
                return Ok(());
            }
        }
    }

    pub(super) fn next_id(&mut self, kind: &str) -> String {
        self.sequence += 1;
        format!("gobby-{kind}-{}", self.sequence)
    }

    pub(super) fn can_reuse(&mut self) -> bool {
        !self.retiring
            && !self.sdk_session.is_empty()
            && self
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    #[cfg(all(test, unix))]
    pub(super) fn child_id(&self) -> Option<u32> {
        self.child.as_ref().and_then(OwnedChild::id)
    }

    pub(super) async fn send(&mut self, frame: Value) -> Result<(), TurnStreamError> {
        let (writer, _) = self.pipes.as_mut().ok_or(TurnStreamError::Connection)?;
        let mut line = serde_json::to_vec(&frame).map_err(|_| TurnStreamError::Internal)?;
        if line.len() >= FRAME_LIMIT {
            return Err(TurnStreamError::Internal);
        }
        line.push(b'\n');
        self.writing = true;
        timeout(WRITE_LIMIT, async {
            writer.write_all(&line).await?;
            writer.flush().await
        })
        .await
        .map_err(|_| TurnStreamError::Timeout)?
        .map_err(|_| TurnStreamError::Connection)?;
        self.writing = false;
        Ok(())
    }

    pub(super) async fn receive(&mut self, deadline: Instant) -> Result<Value, TurnStreamError> {
        if Instant::now() >= deadline {
            return Err(TurnStreamError::Timeout);
        }
        let remaining = FRAME_LIMIT.saturating_sub(self.partial.len());
        let (_, reader) = self.pipes.as_mut().ok_or(TurnStreamError::Connection)?;
        let mut bounded = reader.take(remaining as u64);
        let read = timeout_at(deadline, bounded.read_until(b'\n', &mut self.partial))
            .await
            .map_err(|_| TurnStreamError::Timeout)?
            .map_err(|_| TurnStreamError::Connection)?;
        if read == 0 && self.partial.is_empty() {
            return Err(TurnStreamError::Connection);
        }
        if self.partial.last() != Some(&b'\n') {
            return Err(TurnStreamError::Internal);
        }
        let parsed = serde_json::from_slice(&self.partial).map_err(|_| TurnStreamError::Internal);
        self.partial.clear();
        parsed
    }

    pub(super) async fn shutdown(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(), TurnStreamError> {
        self.retiring = true;
        #[cfg(test)]
        if self
            .stop_failures
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_sub(1)
            })
            .is_ok()
        {
            return Err(TurnStreamError::Connection);
        }
        if let Some(child) = self.child.as_mut() {
            let wait = deadline.map_or(REAP_LIMIT, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            child
                .stop_checked(StopLadder::immediate_force(wait))
                .await
                .map_err(|_| TurnStreamError::Connection)?;
        }
        self.child.take();
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Cancellation can drop a connection while initialization or a write is pending.
        if let Some(mut child) = self.child.take()
            && let Some(cleanup) = self.cleanup.0.take()
        {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let cleanup = Cleanup(Some(cleanup));
                    let _ = child
                        .stop_checked(StopLadder::immediate_force(REAP_LIMIT))
                        .await;
                    drop(cleanup);
                });
            } else {
                drop(child);
                cleanup();
            }
        }
    }
}
