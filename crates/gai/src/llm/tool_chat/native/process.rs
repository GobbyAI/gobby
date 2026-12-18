use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::child::{
    ChildSpec, EnvPolicy, LookupMode, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec,
    StopLadder, Watchdog, resolve_executable,
};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;

const FRAME_LIMIT: usize = 1024 * 1024;
const RESULT_LIMIT: u64 = 8 * 1024 * 1024;
const AUTH_FILE_LIMIT: u64 = 1024 * 1024;
fn stop_ladder() -> StopLadder {
    StopLadder::immediate_force(Duration::from_secs(1))
}

pub(super) struct Launch {
    work: Arc<TempDir>,
    program: OsString,
    env: ProviderEnvironment,
}

impl Launch {
    pub(super) async fn prepare(provider: &str) -> io::Result<Self> {
        let (program, auth_vars, home_var, auth_files): (&str, &[&str], Option<&str>, &[&str]) =
            match provider {
                "claude" => (
                    "claude",
                    &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
                    None,
                    &[".claude/.credentials.json"],
                ),
                "codex" => (
                    "codex",
                    &["OPENAI_API_KEY"],
                    Some("CODEX_HOME"),
                    &[".codex/auth.json"],
                ),
                "droid" => (
                    "droid",
                    &["FACTORY_API_KEY"],
                    None,
                    &[
                        ".factory/auth.json",
                        ".factory/auth.v2.file",
                        ".factory/auth.v2.key",
                        ".factory/auth.v2.keyring",
                    ],
                ),
                "grok" => (
                    "grok",
                    &["XAI_API_KEY"],
                    Some("GROK_HOME"),
                    &[".grok/auth.json"],
                ),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "unknown chat provider",
                    ));
                }
            };
        tokio::task::spawn_blocking(move || {
            let work = tempfile::Builder::new()
                .prefix("gobby-tool-chat-")
                .tempdir()?;
            let path = std::env::var_os("PATH");
            let program = resolve_executable(
                OsStr::new(program),
                work.path(),
                path.as_deref(),
                LookupMode::AbsolutePathOnly,
            )
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "chat executable is unavailable")
            })?;
            let mut env: ProviderEnvironment = auth_vars
                .iter()
                .filter_map(|key| {
                    std::env::var_os(key)
                        .filter(|value| !value.is_empty())
                        .map(|value| ((*key).into(), value))
                })
                .collect();
            if env.is_empty()
                && let Some(home) =
                    std::env::var_os("HOME").filter(|home| Path::new(home).is_absolute())
            {
                let provider_home = home_var
                    .and_then(std::env::var_os)
                    .filter(|home| Path::new(home).is_absolute());
                for file in auth_files {
                    let source = provider_home
                        .as_ref()
                        .and_then(|home| {
                            Path::new(file)
                                .file_name()
                                .map(|name| Path::new(home).join(name))
                        })
                        .unwrap_or_else(|| Path::new(&home).join(file));
                    copy_auth(&source, &work.path().join(file))?;
                }
            }
            if let Some(var) = home_var {
                let dir = work.path().join(if var == "CODEX_HOME" {
                    ".codex"
                } else {
                    ".grok"
                });
                fs::create_dir_all(&dir)?;
                env.insert(var.into(), dir.into_os_string());
            }
            // The provider has a neutral cwd and private home. The managed tool lease is
            // passed exclusively to Gobby's executor, never to this process.
            for key in [
                "HOME",
                "TMPDIR",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
            ] {
                env.insert(key.into(), work.path().as_os_str().to_owned());
            }
            if let Some(path) = path {
                let absolute = std::env::split_paths(&path).filter(|path| path.is_absolute());
                if let Ok(path) = std::env::join_paths(absolute) {
                    env.insert("PATH".into(), path);
                }
            }
            env.insert("GOBBY_HOOKS_DISABLED".into(), "1".into());
            Ok(Self {
                work: Arc::new(work),
                program,
                env,
            })
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn cwd(&self) -> &Path {
        self.work.path()
    }

    pub(super) async fn write_private(
        &self,
        relative: &'static str,
        bytes: Vec<u8>,
    ) -> io::Result<PathBuf> {
        let work = Arc::clone(&self.work);
        tokio::task::spawn_blocking(move || {
            let path = work.path().join(relative);
            create_private(&path)?.write_all(&bytes)?;
            Ok(path)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn spawn(&self, args: Vec<OsString>) -> io::Result<OwnedChild> {
        let spec = ChildSpec::new(&self.program, self.cwd())
            .args(args)
            .env(
                ProviderEnvironment::new(),
                EnvPolicy::Clear {
                    allow: &[],
                    overlay: self.env.clone(),
                },
            )
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stop(stop_ladder());
        OwnedChild::spawn(
            spec,
            OwnerLoss::ReapTree {
                watchdog: Watchdog::new(std::env::current_exe()?),
            },
        )
        .await
        .map_err(io::Error::other)
    }

    pub(super) async fn output(
        &self,
        args: Vec<OsString>,
        input: &[u8],
    ) -> io::Result<(bool, Vec<u8>)> {
        let mut child = self.spawn(args).await?;
        let (mut stdin, stdout) = pipes(&mut child)?;
        let feed = async {
            stdin.write_all(input).await?;
            stdin.shutdown().await
        };
        let mut output = Vec::new();
        let mut stdout = stdout.take(RESULT_LIMIT + 1);
        let result = tokio::try_join!(feed, stdout.read_to_end(&mut output));
        let result = match result {
            Ok(((), count)) if count as u64 <= RESULT_LIMIT => child
                .wait()
                .await
                .map(|status| (status.success(), output))
                .map_err(io::Error::other),
            Ok(_) => Err(invalid("chat provider output exceeded its limit")),
            Err(error) => Err(error),
        };
        finish(child, result).await
    }
}

pub(super) fn pipes(child: &mut OwnedChild) -> io::Result<(ChildStdin, ChildStdout)> {
    Ok((
        child
            .take_stdin()
            .ok_or_else(|| io::Error::other("chat stdin unavailable"))?,
        child
            .take_stdout()
            .ok_or_else(|| io::Error::other("chat stdout unavailable"))?,
    ))
}

pub(super) async fn finish<T>(mut child: OwnedChild, result: io::Result<T>) -> io::Result<T> {
    child.stop(stop_ladder()).await.map_err(io::Error::other)?;
    result
}

pub(super) struct Rpc {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Rpc {
    pub(super) fn new(child: &mut OwnedChild) -> io::Result<Self> {
        let (input, output) = pipes(child)?;
        Ok(Self {
            input,
            output: BufReader::new(output),
        })
    }

    pub(super) async fn send(&mut self, value: &Value) -> io::Result<()> {
        send(&mut self.input, value).await
    }

    pub(super) async fn receive(&mut self) -> io::Result<Value> {
        receive(&mut self.output).await
    }

    pub(super) async fn bridge<T>(
        &mut self,
        mut outgoing: mpsc::Receiver<T>,
        incoming: mpsc::Sender<T>,
        decode: impl Fn(T) -> io::Result<Value>,
        encode: impl Fn(Value) -> io::Result<T>,
    ) -> io::Result<()> {
        let input = &mut self.input;
        let output = &mut self.output;
        let write = async move {
            while let Some(frame) = outgoing.recv().await {
                send(input, &decode(frame)?).await?;
            }
            Ok(())
        };
        let read = async move {
            loop {
                let frame = match receive(output).await {
                    Ok(frame) => frame,
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(error) => return Err(error),
                };
                if incoming.send(encode(frame)?).await.is_err() {
                    return Ok(());
                }
            }
        };
        tokio::try_join!(write, read).map(|_| ())
    }

    pub(super) async fn request(&mut self, request: &Value) -> io::Result<Value> {
        self.send(request).await?;
        loop {
            let frame = self.receive().await?;
            if frame.get("id").is_none() {
                continue;
            }
            if frame["id"] != request["id"]
                || frame.get("method").is_some()
                || !frame["error"].is_null()
            {
                return Err(invalid("chat initialization request refused"));
            }
            return frame
                .get("result")
                .cloned()
                .ok_or_else(|| invalid("chat initialization omitted result"));
        }
    }
}

async fn send(input: &mut ChildStdin, value: &Value) -> io::Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    if frame.len() >= FRAME_LIMIT {
        return Err(invalid("chat request frame exceeded its limit"));
    }
    frame.push(b'\n');
    input.write_all(&frame).await
}

async fn receive(output: &mut BufReader<ChildStdout>) -> io::Result<Value> {
    let mut frame = Vec::new();
    let count = output
        .take(FRAME_LIMIT as u64)
        .read_until(b'\n', &mut frame)
        .await?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "chat provider disconnected",
        ));
    }
    if frame.last() != Some(&b'\n') {
        return Err(invalid("unterminated or oversized chat frame"));
    }
    serde_json::from_slice(&frame).map_err(io::Error::other)
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn copy_auth(source: &Path, target: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(source) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("chat authentication is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(AUTH_FILE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > AUTH_FILE_LIMIT {
        return Err(invalid("chat authentication file exceeded its limit"));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    create_private(target)?.write_all(&bytes)
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
