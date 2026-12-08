//! ACP terminal lifecycle (`acp_terminal.py`).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use super::ChildEnvironment;
use super::filesystem::{FsError, py_os_error, resolve_lenient};
use super::launch::{env_key_eq, resolve_executable};

const DEFAULT_OUTPUT_BYTE_LIMIT: i64 = 20_000;
const MAX_OUTPUT_BYTE_LIMIT: i64 = 16 * 1024 * 1024;
const READ_CHUNK: usize = 8192;
const READER_JOIN: Duration = Duration::from_secs(1);
const ENV_ALLOWLIST: [&str; 7] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "UV_CACHE_DIR",
];
const WINDOWS_PLATFORM_KEYS: [&str; 3] = ["SystemRoot", "ComSpec", "PATHEXT"];

#[derive(Default)]
struct Output {
    data: Vec<u8>,
    truncated: bool,
}

struct Terminal {
    child: Child,
    status: Option<ExitStatus>,
    reader: Option<JoinHandle<()>>,
    output: Arc<std::sync::Mutex<Output>>,
}

impl Terminal {
    fn refresh(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            self.status = self.child.try_wait().ok().flatten();
        }
        self.status
    }

    async fn wait(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            self.status = self.child.wait().await.ok();
        }
        self.status
    }

    async fn kill(&mut self) {
        if self.refresh().is_none() {
            let _ = self.child.start_kill();
            self.wait().await;
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(reader) = &self.reader {
            reader.abort();
        }
    }
}

async fn join_reader(reader: &mut Option<JoinHandle<()>>) {
    if let Some(task) = reader.as_mut()
        && tokio::time::timeout(READER_JOIN, &mut *task).await.is_err()
    {
        task.abort();
        let _ = task.await;
    }
    *reader = None;
}

#[cfg(unix)]
fn output_pipe() -> io::Result<(tokio::net::unix::pipe::Receiver, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())?;
    Ok((reader, writer))
}

#[cfg(windows)]
async fn output_pipe() -> io::Result<(
    tokio::net::windows::named_pipe::NamedPipeServer,
    std::fs::File,
)> {
    use std::os::windows::fs::OpenOptionsExt;

    use tokio::net::windows::named_pipe::ServerOptions;

    let name = format!(
        r"\\.\pipe\gobby-acp-terminal-{}",
        uuid::Uuid::new_v4().simple()
    );
    let reader = {
        let security = super::supervisor::OwnerOnlySecurity::new()?;
        let mut attributes = security.attributes();
        // SAFETY: The attributes and descriptor live through CreateNamedPipeW.
        unsafe {
            ServerOptions::new()
                .access_outbound(false)
                .first_pipe_instance(true)
                .create_with_security_attributes_raw(&name, (&raw mut attributes).cast())?
        }
    };
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&name)?;
    reader.connect().await?;
    Ok((reader, writer))
}

fn start_output_reader(
    mut reader: impl AsyncRead + Send + Unpin + 'static,
    sink: Arc<std::sync::Mutex<Output>>,
    limit: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = vec![0_u8; READ_CHUNK];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => return,
                Ok(count) => {
                    let mut output = sink.lock().unwrap_or_else(|poison| poison.into_inner());
                    output.data.extend_from_slice(&chunk[..count]);
                    trim_output(&mut output, limit);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    log::debug!("ACP terminal reader failed: {error}");
                    return;
                }
            }
        }
    })
}

/// Owns ACP terminal IDs and their child processes.
#[derive(Default)]
pub(crate) struct TerminalManager {
    state: Mutex<TerminalState>,
}

#[derive(Default)]
struct TerminalState {
    closed: bool,
    terminals: HashMap<String, Arc<Mutex<Terminal>>>,
}

fn invalid(message: impl Into<String>) -> FsError {
    (-32602, message.into())
}

fn output_limit(value: &Value) -> Result<usize, FsError> {
    let error = || invalid("terminal/create outputByteLimit must be an integer");
    let parsed = match value {
        Value::Null => DEFAULT_OUTPUT_BYTE_LIMIT,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|_| i64::MAX))
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|float| float.is_finite())
                    .map(|float| float.trunc() as i64)
            })
            .ok_or_else(error)?,
        Value::String(text) => text.trim().parse::<i64>().map_err(|_| error())?,
        _ => return Err(error()),
    };
    Ok(usize::try_from(parsed.clamp(0, MAX_OUTPUT_BYTE_LIMIT)).unwrap_or(0))
}

fn args(value: &Value) -> Result<Vec<OsString>, FsError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(OsString::from)
                    .ok_or_else(|| invalid("terminal/create args must be strings"))
            })
            .collect(),
        _ => Err(invalid("terminal/create args must be an array")),
    }
}

fn expand_user(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), dirs::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(path),
    }
}

fn cwd(value: &Value, default_cwd: Option<&Path>) -> Result<PathBuf, FsError> {
    let error = || invalid("terminal/create cwd must be an absolute path");
    let path = match value {
        Value::Null => match default_cwd.filter(|cwd| !cwd.as_os_str().is_empty()) {
            Some(cwd) => cwd.to_path_buf(),
            None => std::env::current_dir().map_err(|_| error())?,
        },
        Value::String(text) if text.is_empty() => std::env::current_dir().map_err(|_| error())?,
        Value::String(text) => {
            let path = expand_user(text);
            if !path.is_absolute() {
                return Err(error());
            }
            path
        }
        _ => return Err(error()),
    };
    Ok(resolve_lenient(&path))
}

fn set_env(env: &mut Vec<(OsString, OsString)>, key: OsString, value: OsString) {
    match env.iter_mut().find(|(name, _)| env_key_eq(name, &key)) {
        Some(entry) => *entry = (key, value),
        None => env.push((key, value)),
    }
}

fn environment(
    value: &Value,
    base_env: &ChildEnvironment,
) -> Result<Vec<(OsString, OsString)>, FsError> {
    let mut env = Vec::new();
    let platform: &[&str] = if cfg!(windows) {
        &WINDOWS_PLATFORM_KEYS
    } else {
        &[]
    };
    for key in ENV_ALLOWLIST.iter().chain(platform) {
        if let Some((name, value)) = base_env
            .iter()
            .find(|(name, _)| env_key_eq(name, std::ffi::OsStr::new(key)))
        {
            set_env(&mut env, name.clone(), value.clone());
        }
    }
    let value_error = || invalid("terminal/create env values must be strings");
    match value {
        Value::Null => {}
        Value::Object(map) => {
            for (name, value) in map {
                let value = value.as_str().ok_or_else(value_error)?;
                set_env(&mut env, name.into(), value.into());
            }
        }
        Value::Array(items) => {
            for item in items {
                let entry = item
                    .as_object()
                    .ok_or_else(|| invalid("terminal/create env entries must be objects"))?;
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| invalid("terminal/create env entries require a name"))?;
                let value = match entry.get("value") {
                    None => "",
                    Some(value) => value.as_str().ok_or_else(value_error)?,
                };
                set_env(&mut env, name.into(), value.into());
            }
        }
        _ => return Err(invalid("terminal/create env must be an array")),
    }
    set_env(&mut env, "GOBBY_HOOKS_DISABLED".into(), "1".into());
    set_env(&mut env, "GOBBY_ACP_CHILD_TOOL".into(), "1".into());
    Ok(env)
}

fn trim_output(output: &mut Output, limit: usize) {
    if output.data.len() <= limit {
        return;
    }
    output.truncated = true;
    let mut start = output.data.len() - limit;
    while start < output.data.len() && output.data[start] & 0b1100_0000 == 0b1000_0000 {
        start += 1;
    }
    output.data.drain(..start);
}

/// UTF-8 decode that omits malformed sequences (Python `errors="ignore"`).
fn decode_ignoring_invalid(mut bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                text.push_str(valid);
                return text;
            }
            Err(error) => {
                let (valid, rest) = bytes.split_at(error.valid_up_to());
                text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                let skip = error.error_len().unwrap_or(rest.len());
                bytes = &rest[skip..];
            }
        }
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    const NAMES: &[(i32, &str)] = &[
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGCHLD, "SIGCHLD"),
        (libc::SIGCONT, "SIGCONT"),
        (libc::SIGSTOP, "SIGSTOP"),
        (libc::SIGTSTP, "SIGTSTP"),
        (libc::SIGTTIN, "SIGTTIN"),
        (libc::SIGTTOU, "SIGTTOU"),
        (libc::SIGURG, "SIGURG"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
        (libc::SIGVTALRM, "SIGVTALRM"),
        (libc::SIGPROF, "SIGPROF"),
        (libc::SIGWINCH, "SIGWINCH"),
        (libc::SIGIO, "SIGIO"),
        (libc::SIGSYS, "SIGSYS"),
    ];
    NAMES
        .iter()
        .find(|(number, _)| *number == signal)
        .map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).into())
}

fn exit_status(status: Option<ExitStatus>) -> Value {
    let Some(status) = status else {
        return Value::Null;
    };
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return json!({"exitCode": null, "signal": signal_name(signal)});
    }
    json!({"exitCode": status.code(), "signal": null})
}

impl TerminalManager {
    /// Validate and spawn. Validation failures are -32602; spawn failures -32000.
    pub(crate) async fn create(
        &self,
        command: &str,
        params: &serde_json::Map<String, Value>,
        default_cwd: Option<&Path>,
        base_env: &ChildEnvironment,
    ) -> Result<Value, FsError> {
        let null = Value::Null;
        let field = |key: &str| params.get(key).unwrap_or(&null);
        let limit = output_limit(field("outputByteLimit"))?;
        let args = args(field("args"))?;
        let cwd_input = field("cwd").clone();
        let env_input = field("env").clone();
        let default_cwd = default_cwd.map(Path::to_path_buf);
        let base_env = base_env.clone();
        let command = OsString::from(command);
        let (cwd, env, program) = tokio::task::spawn_blocking(move || {
            let cwd = cwd(&cwd_input, default_cwd.as_deref())?;
            let env = environment(&env_input, &base_env)?;
            let path = env
                .iter()
                .find(|(name, _)| env_key_eq(name, OsStr::new("PATH")))
                .map(|(_, value)| value.as_os_str());
            let program = resolve_executable(&command, &cwd, path);
            Ok::<_, FsError>((cwd, env, program))
        })
        .await
        .map_err(|error| {
            (
                -32000,
                format!("failed to prepare terminal command: {error}"),
            )
        })??;
        let spawn_error = |error: io::Error| (-32000, py_os_error(&error, Path::new(&program)));
        #[cfg(unix)]
        let (reader, writer) = output_pipe().map_err(spawn_error)?;
        #[cfg(windows)]
        let (reader, writer) = output_pipe().await.map_err(spawn_error)?;
        let stderr = writer.try_clone().map_err(spawn_error)?;
        let mut process = tokio::process::Command::new(&program);
        process
            .args(&args)
            .current_dir(&cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(stderr)
            .kill_on_drop(true);

        // Shutdown closes admission under the same lock that commits the spawn.
        let mut state = self.state.lock().await;
        if state.closed {
            return Err((-32000, "terminal admission is closed".into()));
        }
        let child = process.spawn().map_err(spawn_error)?;
        drop(process);

        let output = Arc::new(std::sync::Mutex::new(Output::default()));
        let reader = start_output_reader(reader, output.clone(), limit);
        let id = format!("term_{}", uuid::Uuid::new_v4().simple());
        let terminal = Terminal {
            child,
            status: None,
            reader: Some(reader),
            output,
        };
        state
            .terminals
            .insert(id.clone(), Arc::new(Mutex::new(terminal)));
        Ok(json!({"terminalId": id}))
    }

    async fn get(&self, id: &str) -> Result<Arc<Mutex<Terminal>>, FsError> {
        self.state
            .lock()
            .await
            .terminals
            .get(id)
            .cloned()
            .ok_or_else(|| invalid(format!("Unknown terminalId: {id}")))
    }

    pub(crate) async fn output(&self, id: &str) -> Result<Value, FsError> {
        let terminal = self.get(id).await?;
        let mut terminal = terminal.lock().await;
        let status = terminal.refresh();
        let (text, truncated) = {
            let output = terminal
                .output
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (decode_ignoring_invalid(&output.data), output.truncated)
        };
        Ok(json!({"output": text, "truncated": truncated, "exitStatus": exit_status(status)}))
    }

    pub(crate) async fn wait_for_exit(&self, id: &str) -> Result<Value, FsError> {
        let terminal = self.get(id).await?;
        let mut terminal = terminal.lock().await;
        let status = terminal.wait().await;
        join_reader(&mut terminal.reader).await;
        let status = exit_status(status);
        Ok(if status.is_null() {
            json!({"exitCode": null, "signal": null})
        } else {
            status
        })
    }

    pub(crate) async fn kill(&self, id: &str) -> Result<Value, FsError> {
        let terminal = self.get(id).await?;
        let mut terminal = terminal.lock().await;
        terminal.kill().await;
        join_reader(&mut terminal.reader).await;
        Ok(json!({}))
    }

    pub(crate) async fn release(&self, id: &str) -> Result<Value, FsError> {
        self.kill(id).await?;
        self.state.lock().await.terminals.remove(id);
        Ok(json!({}))
    }

    pub(crate) async fn release_all(&self) {
        let ids: Vec<String> = {
            let mut state = self.state.lock().await;
            state.closed = true;
            state.terminals.keys().cloned().collect()
        };
        for id in ids {
            if let Err((_, message)) = self.release(&id).await {
                log::debug!("Failed to release ACP terminal {id}: {message}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn join_closes_a_started_output_reader_with_a_live_writer() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;
        use tokio::io::AsyncWriteExt;

        // An in-process duplex cannot inherit an OS pipe reader into another test's child.
        let (reader, mut writer) = tokio::io::duplex(64);
        let output = Arc::new(std::sync::Mutex::new(Output::default()));
        let mut reader = Some(start_output_reader(reader, output.clone(), READ_CHUNK));
        writer.write_all(b"ready").await.unwrap();
        while output.lock().unwrap().data != b"ready" {
            tokio::task::yield_now().await;
        }

        let mut join = std::pin::pin!(join_reader(&mut reader));
        assert!(poll_fn(|cx| Poll::Ready(join.as_mut().poll(cx).is_pending())).await);
        tokio::time::advance(READER_JOIN).await;
        join.await;

        let result = writer.write_all(b"late").await;
        drop(writer);
        assert_eq!(
            result
                .expect_err("joined reader still owns the pipe")
                .kind(),
            std::io::ErrorKind::BrokenPipe,
        );
    }

    #[tokio::test]
    async fn release_all_refuses_a_create_while_draining() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let manager = TerminalManager::default();
        let scratch = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let params = serde_json::Map::from_iter([("args".into(), serde_json::json!(["--list"]))]);
        let base_env = ChildEnvironment::default();
        let create = || {
            manager.create(
                executable.to_str().unwrap(),
                &params,
                Some(scratch.path()),
                &base_env,
            )
        };

        let first = create().await.unwrap();
        let first_id = first["terminalId"].as_str().unwrap();
        let terminal = manager.get(first_id).await.unwrap();
        let held = terminal.lock().await;
        let mut drain = std::pin::pin!(manager.release_all());
        let draining = poll_fn(|cx| Poll::Ready(drain.as_mut().poll(cx).is_pending())).await;
        assert!(
            draining,
            "the existing terminal must keep the drain pending"
        );

        let created = create().await;
        drop(held);
        drain.await;
        if let Ok(terminal) = &created {
            manager
                .release(terminal["terminalId"].as_str().unwrap())
                .await
                .unwrap();
        }

        assert!(created.is_err(), "the drain admitted a new terminal");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_batch_rejects_an_argument_with_a_line_break() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("inert-fixture.cmd");
        std::fs::write(&script, "@exit /b 0\r\n").unwrap();
        let argument = "first line\nsecond line";
        let native = tokio::process::Command::new(&script)
            .arg(argument)
            .spawn()
            .unwrap_err();
        assert_eq!(native.kind(), std::io::ErrorKind::InvalidInput);

        let manager = TerminalManager::default();
        let params = serde_json::Map::from_iter([("args".into(), serde_json::json!([argument]))]);
        let result = manager
            .create(
                script.to_str().unwrap(),
                &params,
                Some(scratch.path()),
                &ChildEnvironment::default(),
            )
            .await;
        if let Ok(terminal) = &result {
            manager
                .release(terminal["terminalId"].as_str().unwrap())
                .await
                .unwrap();
        }
        assert_eq!(result.unwrap_err(), (-32000, native.to_string()));
    }
}
