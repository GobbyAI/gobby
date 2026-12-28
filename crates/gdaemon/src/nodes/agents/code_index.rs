//! Best-effort code-index preparation before the provider reads its prompt.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use gobby_core::degradation::redact_terminal_output;
use tokio::{process::Command, time};

use super::{NodeAgents, launch::LaunchContext};
use crate::node_commands::{
    CONTRACT_VERSION, CodeIndexWarning, CodeIndexWarningBody, CodeIndexWarningResult, SpawnMode,
    SpawnPayload,
};
use crate::nodes::hooks::drain;

pub(crate) const BOOTSTRAP: &str = "GOBBY_MANAGED_EXECUTION_BOOTSTRAP";
pub(crate) const MACHINE_ID: &str = "GOBBY_MACHINE_ID";
const PROBE_BUDGET: Duration = Duration::from_secs(120);
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn warning(
    home: &Path,
    context: &LaunchContext,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Option<CodeIndexWarning> {
    let Some(mode @ "best_effort") = payload.code_index_preflight.as_deref() else {
        return None;
    };
    if !matches!(
        payload.workspace.mode,
        SpawnMode::Worktree | SpawnMode::Clone
    ) {
        return None;
    }
    probe(home, context, payload, cwd)
        .await
        .err()
        .map(|message| CodeIndexWarning {
            preflight: mode.to_owned(),
            cwd: redact_terminal_output(&cwd.to_string_lossy()),
            message: redact_terminal_output(message),
        })
}

async fn probe(
    home: &Path,
    context: &LaunchContext,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Result<(), &'static str> {
    let machine = match context.cache_env.get(MACHINE_ID) {
        Some(machine) => machine.clone(),
        None => gobby_core::machine::read_machine_id_from_home(home)
            .map_err(|_| "gcode_machine_identity_unavailable")?,
    };
    let envelope = context.cache_env.get(BOOTSTRAP);
    let bin = home.join("bin/gcode");
    let deadline = time::Instant::now() + PROBE_BUDGET;
    let command = |arguments: &[&str]| {
        let mut command = Command::new(&bin);
        command
            .env_clear()
            .env("HOME", &context.home)
            .env("PATH", &context.path_env)
            .env("GOBBY_HOME", home)
            .env("GOBBY_DAEMON_URL", &context.front_door_url)
            .env("GOBBY_AGENT_RUN_ID", &payload.run_id)
            .env("GOBBY_PROJECT_ID", &payload.project_id)
            .env("GOBBY_SESSION_ID", &payload.session_id)
            .env(MACHINE_ID, &machine)
            .current_dir(cwd)
            .args(arguments)
            .arg("--project")
            .arg(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(envelope) = envelope {
            command.env(BOOTSTRAP, envelope);
        }
        command
    };
    run(
        command(&["status", "--quiet", "--format", "json", "--allow-stale"]),
        deadline.min(time::Instant::now() + STATUS_TIMEOUT),
        "gcode_index_unavailable",
        "gcode_index_unavailable_timeout",
    )
    .await?;
    // Enrolled nodes use the front-door index route. The managed path also
    // performs pin, which opens the database directly.
    if envelope.is_some() {
        run(
            command(&["pin", "--quiet"]),
            deadline,
            "gcode_pin_failed",
            "gcode_pin_timeout",
        )
        .await?;
    }
    run(
        command(&["index", "--quiet"]),
        deadline,
        "gcode_index_failed",
        "gcode_index_timeout",
    )
    .await?;
    run(
        command(&[
            "search-content",
            "__gobby_code_index_smoke__",
            "--limit",
            "1",
            "--quiet",
            "--allow-stale",
        ]),
        deadline.min(time::Instant::now() + SEARCH_TIMEOUT),
        "gcode_search_content_failed",
        "gcode_search_content_timeout",
    )
    .await
}

async fn run(
    mut command: Command,
    deadline: time::Instant,
    failure: &'static str,
    timeout: &'static str,
) -> Result<(), &'static str> {
    if time::Instant::now() >= deadline {
        return Err(timeout);
    }
    match time::timeout_at(deadline, command.status()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("gcode_not_installed")
        }
        Ok(_) => Err(failure),
        Err(_) => Err(timeout),
    }
}

pub(super) async fn hub_prompt(
    agents: &NodeAgents,
    payload: &SpawnPayload,
    warning: &CodeIndexWarning,
) -> Result<String> {
    let node = agents
        .services
        .get()
        .and_then(std::sync::Weak::upgrade)
        .context("code-index warning relay unavailable")?;
    let max_body = payload
        .prompt
        .len()
        .saturating_mul(6)
        .saturating_add(16_384);
    let body = serde_json::to_value(warning_body(payload, warning.clone()))?;
    let request = drain::request(&node, "/api/nodes/runs/code-index-warning", &body, None).await?;
    let prompt = time::timeout(RELAY_TIMEOUT, async {
        let response = node.relay.forward(request).await;
        ensure!(
            response.status().is_success(),
            "code-index warning relay refused"
        );
        let bytes = axum::body::to_bytes(response.into_body(), max_body).await?;
        let result: CodeIndexWarningResult = serde_json::from_slice(&bytes)?;
        Ok::<_, anyhow::Error>(result.prompt)
    })
    .await
    .context("code-index warning relay timed out")??;
    Ok(prompt)
}

pub(crate) fn warning_body(
    payload: &SpawnPayload,
    warning: CodeIndexWarning,
) -> CodeIndexWarningBody {
    CodeIndexWarningBody {
        v: CONTRACT_VERSION,
        run_id: payload.run_id.clone(),
        warning,
        prompt: payload.prompt.clone(),
    }
}
