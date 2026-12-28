//! Claude Code stream-json session client: the pinned Claude Agent SDK 0.2.144
//! transport and control protocol, driven without the SDK.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::diagnostics::credential_values;
use super::launch::{SandboxCleanup, env_get};
use super::transport::{ShutdownStep, StderrDrain, Writer, next_shutdown_step};
use super::{CallbackFuture, ChildEnvironment, ClientError, PromptInput, SandboxLaunch, SessionId};

#[cfg(test)]
mod deadlines;
mod launch;
mod reader;

/// `_DEFAULT_MAX_BUFFER_SIZE` (`subprocess_cli.py:35`).
const DEFAULT_MAX_BUFFER_SIZE: usize = 1024 * 1024;
/// Each wait in `SubprocessCLITransport.close` (`subprocess_cli.py:1012,1019,1025`).
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// `SubprocessCLITransport.close` (`subprocess_cli.py:1004-1026`): stdin EOF, wait
/// 5 s, terminate, wait 5 s, kill, wait 5 s. Python may then leave the child
/// unreaped; the native client still reaps it.
const CLOSE_STEPS: [ShutdownStep; 7] = [
    ShutdownStep::CloseStdin,
    ShutdownStep::Wait(Some(CLOSE_GRACE)),
    ShutdownStep::Terminate,
    ShutdownStep::Wait(Some(CLOSE_GRACE)),
    ShutdownStep::Kill,
    ShutdownStep::Wait(Some(CLOSE_GRACE)),
    ShutdownStep::Wait(None),
];

#[derive(Default)]
pub struct ClaudeLaunchOptions {
    pub cli_path: Option<PathBuf>,
    pub cwd: PathBuf,
    pub prepared_launch: Option<SandboxLaunch>,
    pub parent_env: ChildEnvironment,
    pub env_overrides: ChildEnvironment,
    pub required_env: ChildEnvironment,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub system_prompt: Option<String>,
    /// Passes the prompt by path, which keeps its text out of the process list.
    pub system_prompt_file: Option<PathBuf>,
    pub allowed_tools: Vec<String>,
    pub permission_mode: Option<String>,
    pub mcp_servers: Option<Value>,
    /// Loads only `mcp_servers`, never a server the project or user configured.
    pub strict_mcp_config: bool,
    pub settings: Option<PathBuf>,
    pub setting_sources: Vec<String>,
    pub hooks: Option<Value>,
    pub resume: Option<SessionId>,
    pub continue_conversation: bool,
    pub include_partial_messages: bool,
    pub max_buffer_size: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub enum ClaudeControlRequest {
    Permission(Value),
    Hook(Value),
    Mcp(Value),
}

pub type ClaudeControlCallback =
    Arc<dyn Fn(ClaudeControlRequest) -> CallbackFuture<Value> + Send + Sync>;

#[derive(Default)]
pub struct ClaudeCallbacks {
    pub control: Option<ClaudeControlCallback>,
}

#[derive(Debug, PartialEq)]
pub enum ClaudeEvent {
    System(Value),
    Assistant(Value),
    User(Value),
    Partial(Value),
    Result(Value),
    Provider { kind: String, data: Value },
}

/// A connected Claude Code CLI in stream-json mode.
pub struct ClaudeClient {
    shared: Arc<reader::Shared>,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<ClaudeEvent, ClientError>>>,
    child: Arc<tokio::sync::Mutex<Child>>,
    stderr: StderrDrain,
    reader: Mutex<Option<JoinHandle<()>>>,
    cleanup: Mutex<SandboxCleanup>,
    disconnected: tokio::sync::OnceCell<()>,
}

impl ClaudeClient {
    /// Spawn the CLI and complete the `initialize` control exchange. A prepared
    /// launch's cleanup runs once on every failure after it was handed over.
    pub async fn connect(
        mut options: ClaudeLaunchOptions,
        callbacks: ClaudeCallbacks,
    ) -> Result<Self, ClientError> {
        let mut cleanup = SandboxCleanup::default();
        let prepared = options.prepared_launch.take().map(|launch| {
            cleanup = SandboxCleanup(Some(launch.cleanup));
            (launch.argv, launch.environment_overlay)
        });
        let (prepared_argv, overlay) = prepared.unzip();
        let env = launch::compose_env(&options, overlay.as_ref());
        let mut argv = launch::cli_command(&options, prepared_argv, &env)?;
        launch::check_version(&options.parent_env, &argv, &env).await;
        argv.extend(launch::build_flags(&options, callbacks.control.is_some())?);
        let mut command = tokio::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if !options.cwd.as_os_str().is_empty() {
            command.current_dir(&options.cwd);
        }
        let mut child = command
            .spawn()
            .map_err(|error| spawn_error(&options, &argv, error))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(ClientError::Launch(
                "Claude Code stdio was not piped".into(),
            ));
        };
        let shared = Arc::new(reader::Shared::new(
            Writer::new(stdin),
            callbacks.control,
            options.hooks.as_ref(),
            options.mcp_servers.as_ref(),
            credential_values(&env),
        ));
        let child = Arc::new(tokio::sync::Mutex::new(child));
        let (sender, events) = mpsc::unbounded_channel();
        let frames = reader::FrameReader::new(
            stdout,
            options.max_buffer_size.unwrap_or(DEFAULT_MAX_BUFFER_SIZE),
        );
        let reader = tokio::spawn(reader::run(shared.clone(), frames, child.clone(), sender));
        let client = Self {
            shared,
            events: tokio::sync::Mutex::new(events),
            child,
            stderr: StderrDrain::start(stderr),
            reader: Mutex::new(Some(reader)),
            cleanup: Mutex::new(cleanup),
            disconnected: tokio::sync::OnceCell::new(),
        };
        let hooks = options
            .hooks
            .filter(|hooks| hooks.as_object().is_some_and(|hooks| !hooks.is_empty()));
        let initialize = json!({"subtype": "initialize", "hooks": hooks});
        let initialize_override = env_get(&options.parent_env, "CLAUDE_CODE_STREAM_CLOSE_TIMEOUT");
        if let Err(error) = client.shared.request(initialize, initialize_override).await {
            let _ = client.disconnect().await;
            return Err(error);
        }
        Ok(client)
    }

    /// Send one user turn (`ClaudeSDKClient.query`, default `session_id`).
    pub async fn query(&mut self, prompt: PromptInput) -> Result<(), ClientError> {
        let content = match prompt {
            PromptInput::Text(text) => Value::String(text),
            PromptInput::Blocks(blocks) => Value::Array(blocks),
        };
        let message = json!({
            "type": "user",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "session_id": "default",
        });
        Ok(self.shared.writer.write_message(&message).await?)
    }

    /// The next provider message; an `Err` ends the stream, and `None` follows EOF.
    pub async fn receive(&self) -> Option<Result<ClaudeEvent, ClientError>> {
        self.events.lock().await.recv().await
    }

    pub async fn interrupt(&self) -> Result<(), ClientError> {
        self.shared
            .request(json!({"subtype": "interrupt"}), None)
            .await?;
        Ok(())
    }

    pub async fn set_model(&self, model: Option<&str>) -> Result<(), ClientError> {
        self.shared
            .request(json!({"subtype": "set_model", "model": model}), None)
            .await?;
        Ok(())
    }

    pub async fn set_permission_mode(&self, mode: &str) -> Result<(), ClientError> {
        self.shared
            .request(
                json!({"subtype": "set_permission_mode", "mode": mode}),
                None,
            )
            .await?;
        Ok(())
    }

    /// Retire waiters, stop the reader and handlers, run the EOF, terminate and
    /// kill ladder, then clean up a prepared launch. Concurrent callers wait for
    /// the same teardown; a cancelled call leaves it for the next caller, and later
    /// calls return `Ok` at once.
    pub async fn disconnect(&self) -> Result<(), ClientError> {
        self.disconnected.get_or_init(|| self.teardown()).await;
        Ok(())
    }

    /// Every step tolerates a repeat, so a teardown cut short by cancellation
    /// can run again from the start.
    async fn teardown(&self) {
        self.shared
            .retire(|| ClientError::UnexpectedEof("Claude client disconnected".into()));
        self.shared.abort_handlers();
        let reader = self
            .reader
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(reader) = reader {
            reader.abort();
            let _ = reader.await;
        }
        self.stderr.stop();
        let writer = &self.shared.writer;
        let mut child = self.child.lock().await;
        if matches!(child.try_wait(), Ok(None)) {
            let mut steps = CLOSE_STEPS.into_iter();
            let mut exited = false;
            while let Some(step) = next_shutdown_step(&mut steps, exited) {
                exited = match step {
                    ShutdownStep::CloseStdin => {
                        writer.close().await;
                        false
                    }
                    ShutdownStep::Wait(Some(limit)) => {
                        tokio::time::timeout(limit, child.wait()).await.is_ok()
                    }
                    ShutdownStep::Wait(None) => {
                        let _ = child.wait().await;
                        true
                    }
                    ShutdownStep::Terminate => {
                        terminate(&mut child);
                        false
                    }
                    ShutdownStep::Kill => {
                        let _ = child.start_kill();
                        false
                    }
                };
            }
        } else {
            writer.close().await;
        }
        drop(child);
        self.cleanup
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .run();
    }
}

impl Drop for ClaudeClient {
    fn drop(&mut self) {
        self.shared.abort_handlers();
        if let Some(reader) = self
            .reader
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            reader.abort();
        }
        self.stderr.stop();
    }
}

/// `connect`'s `FileNotFoundError` split (`subprocess_cli.py:881-895`).
fn spawn_error(
    options: &ClaudeLaunchOptions,
    argv: &[std::ffi::OsString],
    error: std::io::Error,
) -> ClientError {
    if error.kind() == std::io::ErrorKind::NotFound {
        if !options.cwd.as_os_str().is_empty() && !options.cwd.exists() {
            return ClientError::Launch(format!(
                "Working directory does not exist: {}",
                options.cwd.display()
            ));
        }
        return ClientError::Launch(format!(
            "Claude Code not found at: {}",
            argv[0].to_string_lossy()
        ));
    }
    ClientError::Launch(format!("Failed to start Claude Code: {error}"))
}

/// asyncio `Process.terminate`: SIGTERM on POSIX, `TerminateProcess` on Windows.
pub(super) fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        // SAFETY: `pid` is this unreaped child, so the signal reaches only it.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        return;
    }
    let _ = child.start_kill();
}
