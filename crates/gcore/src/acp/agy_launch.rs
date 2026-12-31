//! Launch-scoped hook settings and local receipt listener for AGY ACP.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;

use super::{AcpLaunchOptions, AgyReceipts, ClientError};
use crate::agy_tools::{ACP_FRAME_BYTES, ACP_GUARD_MAX_DEADLINE};

/// Executable and inner deadline pinned by the managed AGY host.
#[derive(Clone)]
pub struct AgyGuardConfig {
    executable: PathBuf,
    deadline: Duration,
}

impl AgyGuardConfig {
    pub fn new(executable: PathBuf, deadline: Duration) -> Result<Self, ClientError> {
        if !executable.is_absolute()
            || deadline.as_millis() == 0
            || deadline > ACP_GUARD_MAX_DEADLINE
        {
            return Err(ClientError::Refused(
                "Invalid AGY guard configuration".into(),
            ));
        }
        Ok(Self {
            executable,
            deadline,
        })
    }
}

pub(super) struct AgyGuardLaunch {
    pub(super) receipts: Arc<AgyReceipts>,
    receiver: JoinHandle<io::Result<()>>,
    _profile: tempfile::TempDir,
}

impl Drop for AgyGuardLaunch {
    fn drop(&mut self) {
        self.receiver.abort();
    }
}

impl AgyGuardLaunch {
    pub(super) async fn prepare(
        options: &mut AcpLaunchOptions,
        config: &AgyGuardConfig,
    ) -> Result<Self, ClientError> {
        let executable = tokio::fs::canonicalize(&config.executable).await?;
        let metadata = tokio::fs::metadata(&executable).await?;
        if !metadata.is_file() || !is_executable(&metadata) {
            return Err(ClientError::Refused("AGY guard is not executable".into()));
        }
        let command = quote_path(&executable)?;
        let profile = tempfile::Builder::new().prefix("agy-acp-").tempdir()?;
        let profile_path = tokio::fs::canonicalize(profile.path()).await?;
        let endpoint = endpoint(&profile_path);
        let endpoint_arg = quote_path(&endpoint)?;
        let millis = config.deadline.as_millis();
        let path = profile_path.join("settings.json");
        let timeout_seconds = ACP_GUARD_MAX_DEADLINE.as_secs() + 15;
        let settings = json!({"hooks": {"PreToolUse": [{
            "matcher": "*",
            "hooks": [{"type": "command", "timeout": timeout_seconds,
                       "command": format!("{command} agy-acp-guard --receipt-socket {endpoint_arg} --deadline-ms {millis}")}],
        }]}});
        tokio::fs::write(&path, settings.to_string()).await?;
        if let Some(sandbox) = options
            .sandbox
            .as_mut()
            .filter(|sandbox| sandbox.policy["enabled"] == true)
        {
            if sandbox.policy["backend"] == "srt" {
                #[cfg(unix)]
                add_sandbox_path(&mut sandbox.policy, "allow_unix_sockets", &endpoint)?;
                add_sandbox_path(&mut sandbox.policy, "extra_read_paths", &path)?;
                add_sandbox_path(&mut sandbox.policy, "extra_deny_write_paths", &profile_path)?;
                options.extra_args.push("--sandbox=false".into());
            }
        }
        let receipts = Arc::new(AgyReceipts::default());
        let receiver = listen(&endpoint, Arc::clone(&receipts), config.deadline).await?;
        options.extra_args.extend([
            OsString::from("--settings"),
            path.into_os_string(),
            OsString::from("--disable-slash-commands"),
            OsString::from("--add-dir"),
            options.cwd.clone().into_os_string(),
        ]);
        Ok(Self {
            receipts,
            receiver,
            _profile: profile,
        })
    }
}

fn add_sandbox_path(policy: &mut Value, key: &str, path: &Path) -> Result<(), ClientError> {
    let fields = policy
        .as_object_mut()
        .ok_or_else(|| ClientError::Refused("Invalid AGY sandbox policy".into()))?;
    let values = fields.entry(key.to_owned()).or_insert_with(|| json!([]));
    let paths = values
        .as_array_mut()
        .ok_or_else(|| ClientError::Refused("Invalid AGY sandbox path grants".into()))?;
    let path = json!(path);
    if !paths.contains(&path) {
        paths.push(path);
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    true
}

fn quote_path(path: &Path) -> Result<String, ClientError> {
    let path = path
        .to_str()
        .ok_or_else(|| ClientError::Refused("AGY guard path is not UTF-8".into()))?;
    #[cfg(windows)]
    {
        if path.contains(['"', '%', '!', '\r', '\n']) {
            return Err(ClientError::Refused(
                "AGY guard path cannot be quoted safely".into(),
            ));
        }
        Ok(format!("\"{path}\""))
    }
    #[cfg(not(windows))]
    Ok(crate::provider_hook_config::shell_quote(path))
}

#[cfg(not(windows))]
fn endpoint(profile: &Path) -> PathBuf {
    profile.join("receipt.sock")
}

#[cfg(windows)]
fn endpoint(_: &Path) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\gobby-agy-receipt-{}",
        uuid::Uuid::new_v4().simple()
    ))
}

#[cfg(unix)]
async fn listen(
    endpoint: &Path,
    receipts: Arc<AgyReceipts>,
    deadline: Duration,
) -> io::Result<JoinHandle<io::Result<()>>> {
    use std::os::unix::fs::PermissionsExt;
    let listener = tokio::net::UnixListener::bind(endpoint)?;
    tokio::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await?;
            let _ = tokio::time::timeout(deadline, exchange(stream, &receipts)).await;
        }
    }))
}

#[cfg(windows)]
async fn listen(
    endpoint: &Path,
    receipts: Arc<AgyReceipts>,
    deadline: Duration,
) -> io::Result<JoinHandle<io::Result<()>>> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let security = crate::child::OwnerOnlySecurity::new()?;
    let mut attributes = security.attributes();
    // SAFETY: The attributes and owner-only descriptor live through CreateNamedPipeW.
    let mut pipe = unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create_with_security_attributes_raw(endpoint, (&raw mut attributes).cast())?
    };
    Ok(tokio::spawn(async move {
        loop {
            pipe.connect().await?;
            let _ = tokio::time::timeout(deadline, exchange(&mut pipe, &receipts)).await;
            pipe.disconnect()?;
        }
    }))
}

#[cfg(not(any(unix, windows)))]
async fn listen(
    _: &Path,
    _: Arc<AgyReceipts>,
    _: Duration,
) -> io::Result<JoinHandle<io::Result<()>>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    receipts: &AgyReceipts,
) -> io::Result<()> {
    let mut request = Vec::new();
    BufReader::new(&mut stream)
        .take(ACP_FRAME_BYTES as u64 + 1)
        .read_until(b'\n', &mut request)
        .await?;
    let registered = request.len() <= ACP_FRAME_BYTES
        && request.last() == Some(&b'\n')
        && serde_json::from_slice::<Value>(&request)
            .is_ok_and(|receipt| receipts.register(&receipt));
    let reply = if registered {
        b"{\"registered\":true}\n".as_slice()
    } else {
        b"{\"registered\":false}\n".as_slice()
    };
    stream.write_all(reply).await?;
    stream.flush().await
}
