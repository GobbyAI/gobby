use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use gobby_core::installed_set::native_bin_name;
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use super::super::daemon_probe::HEALTH_PATH;
use super::super::operator::{probe::Probe, OperatorClient};
use super::super::operator_dispatch::OperatorContext;

const STATUS_PATH: &[&str] = &["api", "admin", "status"];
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
    pub pid: Option<u64>,
    pub uptime_seconds: Option<f64>,
}

pub(super) async fn runtime(
    context: &OperatorContext,
    has_lock: bool,
    pid: Option<u32>,
) -> Runtime {
    let uptime_seconds = pid
        .and_then(gobby_core::process_identity::process_birth_identity)
        .map(|process| chrono::Utc::now().timestamp_millis() as f64 / 1000.0 - process.created_at)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
    let mut runtime = Runtime {
        running: has_lock,
        pid: pid.map(u64::from),
        uptime_seconds,
        ..Runtime::default()
    };
    let Some((client, port)) = loopback_client(context) else {
        runtime.control_plane_error = Some("local daemon address unavailable".into());
        return runtime;
    };
    runtime.http_port = port;
    let status = match client.probe(STATUS_PATH, HTTP_DEADLINE).await {
        Probe::Answered {
            status: StatusCode::OK,
            body: Some(body),
        } if body.is_object() => {
            runtime.running = true;
            runtime.data = body;
            return runtime;
        }
        probe => probe,
    };

    let health = client.probe(HEALTH_PATH, HTTP_DEADLINE).await;
    if !has_lock && matches!(status, Probe::Refused) && matches!(health, Probe::Refused) {
        return runtime;
    }
    runtime.running |=
        matches!(status, Probe::Answered { .. }) || matches!(health, Probe::Answered { .. });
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
    runtime
}

fn loopback_client(context: &OperatorContext) -> Option<(OperatorClient, Option<u16>)> {
    let mut url = Url::parse(&context.daemon_url().ok()?).ok()?;
    // A literal loopback address keeps DNS out of the decision to send credentials.
    let host = url.host_str()?;
    if host == "localhost" {
        url.set_host(Some("127.0.0.1")).ok()?;
    } else if !host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
    {
        return None;
    }
    let token = gobby_core::local_token::read_api_key_for(&context.gobby_home).ok();
    let client = OperatorClient::new(url.as_str(), token.as_deref().map(str::trim)).ok()?;
    Some((client, url.port_or_known_default()))
}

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
    .ok_or("native status reader unavailable")?;
    let report: Value =
        serde_json::from_slice(&bytes).map_err(|_| "native status reader returned invalid data")?;
    if !report.is_object() {
        return Err("native status reader returned invalid data");
    }
    Ok(report)
}

pub(super) async fn capture(
    executable: &Path,
    args: &[&str],
    context: &OperatorContext,
    deadline: Duration,
    output_limit: usize,
) -> Option<Vec<u8>> {
    if !executable.is_absolute() {
        return None;
    }
    let mut child = Command::new(executable)
        .args(args)
        .current_dir(&context.cwd)
        .env("GOBBY_HOME", &context.gobby_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?.take(output_limit as u64 + 1);
    let result = timeout(deadline, async {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() > output_limit || !child.wait().await?.success() {
            return Ok(None);
        }
        Ok::<_, io::Error>(Some(bytes))
    })
    .await;
    if child.id().is_some() {
        let _ = child.kill().await;
    }
    result.ok()?.ok()?
}
