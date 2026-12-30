use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use gobby_core::installed_set::native_bin_name;
#[cfg(unix)]
use gobby_core::{
    bootstrap::{read_daemon_endpoint_at, DaemonEndpoint},
    daemon_url::local_daemon_url,
    pid_file::{read_checked_daemon, CheckedDaemonIdentity},
};
#[cfg(unix)]
use reqwest::StatusCode;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

#[cfg(unix)]
use super::super::daemon_probe::{listener_owner, ListenerOwner, HEALTH_PATH};
#[cfg(unix)]
use super::super::operator::{probe::Probe, OperatorClient};
use super::super::operator_dispatch::OperatorContext;

#[cfg(unix)]
const STATUS_PATH: &[&str] = &["api", "admin", "status"];
#[cfg(unix)]
const HTTP_DEADLINE: Duration = Duration::from_secs(3);
const HUB_DEADLINE: Duration = Duration::from_secs(8);
const HUB_OUTPUT_LIMIT: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Runtime {
    pub data: Value,
    pub running: bool,
    pub http_port: Option<u16>,
    pub control_plane_error: Option<String>,
    pub status_details_error: Option<String>,
    pub listener_verified: bool,
    pub pid: Option<u64>,
    pub uptime_seconds: Option<f64>,
}

#[cfg(unix)]
pub(super) async fn runtime(context: &OperatorContext, has_lock: bool) -> Runtime {
    if !has_lock {
        return Runtime::default();
    }
    let mut runtime = Runtime {
        running: true,
        ..Runtime::default()
    };
    if let Err(reason) = read_runtime(context, &mut runtime).await {
        runtime.control_plane_error = Some(reason.into());
    }
    runtime
}

#[cfg(not(unix))]
pub(super) async fn runtime(_context: &OperatorContext, _has_lock: bool) -> Runtime {
    Runtime::default()
}

#[cfg(unix)]
async fn read_runtime(
    context: &OperatorContext,
    runtime: &mut Runtime,
) -> Result<(), &'static str> {
    let endpoint = read_daemon_endpoint_at(&context.gobby_home.join("bootstrap.yaml"))
        .map_err(|_| "local daemon address unavailable")?;
    runtime.http_port = Some(endpoint.port);
    let pid_file = context.gobby_home.join("gobby.pid");
    let identity = checked_identity(&pid_file)
        .await
        .ok_or("daemon lock identity could not be verified")?;
    runtime.pid = Some(u64::from(identity.pid));
    let elapsed = chrono::Utc::now().timestamp_millis() as f64 / 1000.0
        - f64::from_bits(identity.birth_time_bits);
    runtime.uptime_seconds = (elapsed.is_finite() && elapsed >= 0.0).then_some(elapsed);

    let status = match owned_probe(context, &endpoint, &pid_file, &identity, STATUS_PATH).await? {
        Probe::Answered {
            status: StatusCode::OK,
            body: Some(body),
        } if body.is_object() => {
            runtime.listener_verified = true;
            runtime.data = body;
            return Ok(());
        }
        probe => probe,
    };
    let health = owned_probe(context, &endpoint, &pid_file, &identity, HEALTH_PATH).await?;
    runtime.listener_verified = true;
    let status_failure = describe("/api/admin/status", &status);
    match health {
        Probe::Answered {
            status: StatusCode::OK,
            body,
        } => {
            runtime.status_details_error = Some(format!(
                "temporarily unavailable; {status_failure}; fallback /api/health is healthy"
            ));
            runtime.data = body.filter(Value::is_object).unwrap_or(Value::Null);
        }
        _ => {
            runtime.control_plane_error = Some(format!(
                "{status_failure}; {}",
                describe("/api/health", &health)
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn checked_identity(pid_file: &Path) -> Option<CheckedDaemonIdentity> {
    let pid_file = pid_file.to_path_buf();
    tokio::task::spawn_blocking(move || read_checked_daemon(&pid_file))
        .await
        .ok()?
        .ok()?
}

#[cfg(unix)]
async fn owned_probe(
    context: &OperatorContext,
    endpoint: &DaemonEndpoint,
    pid_file: &Path,
    identity: &CheckedDaemonIdentity,
    path: &[&str],
) -> Result<Probe, &'static str> {
    match listener_owner(identity.pid, endpoint.port).await {
        Ok(ListenerOwner::Daemon) => {}
        Ok(ListenerOwner::Foreign) => return Err("local HTTP port has a foreign listener"),
        Ok(ListenerOwner::Unobserved) | Err(_) => {
            return Err("local HTTP listener ownership could not be verified");
        }
    }
    if checked_identity(pid_file).await.as_ref() != Some(identity) {
        return Err("daemon lock identity changed before the HTTP probe");
    }
    // Only the local bootstrap bind address and port participate in these probes.
    let url = local_daemon_url(&endpoint.host, endpoint.port);
    let token = gobby_core::local_token::read_api_key_for(&context.gobby_home).ok();
    let client = OperatorClient::new(&url, token.as_deref().map(str::trim))
        .map_err(|_| "local daemon client unavailable")?;
    Ok(client.probe(path, HTTP_DEADLINE).await)
}

#[cfg(unix)]
fn describe(path: &str, probe: &Probe) -> String {
    match probe {
        Probe::Answered { status, .. } if *status == StatusCode::OK => {
            format!("endpoint {path} returned unusable status data")
        }
        Probe::Answered { status, .. } => {
            format!("endpoint {path} returned HTTP {}", status.as_u16())
        }
        Probe::Refused => format!("endpoint {path} refused the connection"),
        Probe::Unanswered(_) => format!("endpoint {path} did not respond"),
    }
}

pub(super) async fn hub(context: &OperatorContext) -> Result<Value, &'static str> {
    let daemon = context.bin_dir.join(native_bin_name("gdaemon"));
    let bytes = capture(
        &daemon,
        &["status-read"],
        context,
        HUB_DEADLINE,
        HUB_OUTPUT_LIMIT,
    )
    .await
    .map_err(|_| "native status reader unavailable")?;
    let report: Value =
        serde_json::from_slice(&bytes).map_err(|_| "native status reader returned invalid data")?;
    if !report.is_object() {
        return Err("native status reader returned invalid data");
    }
    Ok(report)
}

pub(super) enum CaptureFailure {
    TimedOut,
    Unavailable,
}

pub(super) async fn capture(
    executable: &Path,
    args: &[&str],
    context: &OperatorContext,
    deadline: Duration,
    output_limit: usize,
) -> Result<Vec<u8>, CaptureFailure> {
    capture_output(
        local_command(executable, args, context)?,
        deadline,
        output_limit,
        false,
    )
    .await
    .map(|(stdout, _)| stdout)
}

pub(super) async fn capture_with_stderr(
    executable: &Path,
    args: &[&str],
    context: &OperatorContext,
    deadline: Duration,
    output_limit: usize,
) -> Result<(Vec<u8>, Vec<u8>), CaptureFailure> {
    capture_output(
        local_command(executable, args, context)?,
        deadline,
        output_limit,
        true,
    )
    .await
}

pub(super) async fn succeeds(
    executable: &Path,
    args: &[&str],
    context: &OperatorContext,
    deadline: Duration,
) -> bool {
    match local_command(executable, args, context) {
        Ok(command) => capture_output(command, deadline, 0, false).await.is_ok(),
        Err(_) => false,
    }
}

pub(super) async fn last_source_commit(
    git: &Path,
    root: &Path,
    paths: &[&str],
    deadline: Duration,
) -> Option<u64> {
    if !git.is_absolute() {
        return None;
    }
    // This read stays in the verified checkout, even inside an inherited Git hook.
    let mut command = Command::new(git);
    command
        .current_dir(root)
        .env_clear()
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "log",
            "--no-show-signature",
            "-1",
            "--format=%ct",
            "--",
        ])
        .args(paths);
    let (stdout, _) = capture_output(command, deadline, 64, false).await.ok()?;
    std::str::from_utf8(&stdout).ok()?.trim().parse().ok()
}

fn local_command(
    executable: &Path,
    args: &[&str],
    context: &OperatorContext,
) -> Result<Command, CaptureFailure> {
    if !executable.is_absolute() {
        return Err(CaptureFailure::Unavailable);
    }
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(&context.cwd)
        .env("GOBBY_HOME", &context.gobby_home);
    Ok(command)
}

async fn capture_output(
    mut command: Command,
    deadline: Duration,
    output_limit: usize,
    capture_stderr: bool,
) -> Result<(Vec<u8>, Vec<u8>), CaptureFailure> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(if output_limit == 0 {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| CaptureFailure::Unavailable)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let result = timeout(deadline, async {
        let (stdout, stderr) = tokio::try_join!(
            read_output(stdout, output_limit),
            read_output(stderr, output_limit)
        )?;
        Ok::<_, io::Error>(child.wait().await?.success().then_some((stdout, stderr)))
    })
    .await;
    if child.id().is_some() {
        let _ = child.kill().await;
    }
    match result {
        Ok(Ok(Some(output))) => Ok(output),
        Ok(_) => Err(CaptureFailure::Unavailable),
        Err(_) => Err(CaptureFailure::TimedOut),
    }
}

async fn read_output(stream: Option<impl AsyncRead + Unpin>, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(stream) = stream {
        stream
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
    }
    if bytes.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}
