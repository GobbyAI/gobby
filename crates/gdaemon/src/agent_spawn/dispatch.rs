use std::num::NonZeroU32;
use std::time::Duration;

use gobby_agents::spawn_eligibility::MAX_AGENT_DEPTH;
use gobby_ai::llm::endpoint_prepare::LaunchEndpoint;
use gobby_runtime::reserved_names::is_daemon_credential;
use gobby_runtime::secret_write::normalize_secret_name;
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::hub_launch::HubLaunchRequest;
use crate::hub_launch::composition::{AdmittedLaunch, LaunchOutcome, LaunchReceipt, LaunchRoute};
use crate::node_commands::{
    DroidMode, ExitReason, Sandbox, SandboxBackend, SandboxMode, SpawnMode, SpawnMonitor,
    SpawnPayload, SpawnWorkspace,
};
use crate::nodes::agents::commands::PREPARE_TIMEOUT;
use crate::nodes::agents::launch::LaunchFailure;

use super::admission::Attempt;
use super::preflight::Selection;
use super::request::SpawnArgs;
use super::{SpawnHost, SpawnIo};

const SECRET_REFERENCE: &str = "$secret:";
const NO_SECRET: &str = "The secret that the agent definition's api_token names is unavailable";

const STANDING_SEAT_SUFFIX: &str = concat!(
    "\n\nThis is an interactive standing seat. Remain available between turns and tasks. ",
    "An idle prompt, completed task, or finished runbook does not end this seat. ",
    "Call gobby-agents:end_agent_run only when explicitly directed to end the seat.",
);

pub(super) fn add_isolation_context(
    prompt: &mut String,
    mode: SpawnMode,
    branch: Option<&str>,
    cwd: &str,
    source: &str,
) {
    let (title, path_label, source_label, action) = match mode {
        SpawnMode::Worktree => (
            "Worktree context",
            "Worktree path",
            "Main repo",
            "Commit your changes to the worktree branch when done.",
        ),
        SpawnMode::Clone => (
            "Clone context",
            "Clone path",
            "Source repo",
            "Push your changes when ready to share with the original repository.",
        ),
        SpawnMode::None | SpawnMode::Existing => return,
    };
    let branch = branch.unwrap_or("unknown");
    let context = format!(
        "{title}\n- Branch: {branch}\n- {path_label}: {cwd}\n- {source_label}: {source}\n\n{action}\n\n---\n\n"
    );
    prompt.insert_str(0, &context);
}

pub(super) fn resolve_sandbox(
    selected: &Selection,
    settings: Option<&Map<String, Value>>,
    write_grant: Option<&Value>,
) -> Option<Sandbox> {
    let mut config = serde_json::to_value(Sandbox {
        enabled: true,
        backend: SandboxBackend::Srt,
        mode: SandboxMode::Restrictive,
        allow_network: false,
        extra_read_paths: Vec::new(),
        extra_write_paths: Vec::new(),
        extra_deny_read_paths: Vec::new(),
        extra_deny_write_paths: Vec::new(),
        allowed_domains: Vec::new(),
        denied_domains: Vec::new(),
        allow_git_network: false,
        allow_package_registries: false,
        allow_unix_sockets: Vec::new(),
    })
    .ok()?;
    if let Some(settings) = settings {
        for (field, value) in config.as_object_mut()? {
            if let Some(active) = settings.get(&format!("agent_sandbox.{field}")) {
                *value = active.clone();
            }
        }
    }
    let mut sandbox: Sandbox = serde_json::from_value(config).ok()?;
    if !sandbox.enabled || sandbox.backend != SandboxBackend::Srt {
        return None;
    }
    let trusted = selected
        .network
        .as_deref()
        .or_else(|| selected.body["network"].as_str())
        == Some("trusted");
    if trusted {
        let seed = serde_json::from_str::<Value>(include_str!(
            "../../../../src/gobby/data/sandbox/trusted_domains.json"
        ))
        .ok()?;
        for domains in seed["categories"].as_object()?.values() {
            for domain in domains.as_array()? {
                sandbox.allowed_domains.push(domain.as_str()?.to_owned());
            }
        }
        sandbox.allow_git_network = true;
        sandbox.allow_package_registries = true;
    }
    for root in grant_roots(write_grant)? {
        if !sandbox.extra_write_paths.contains(&root) {
            sandbox.extra_write_paths.push(root);
        }
    }
    Some(sandbox)
}

/// The canonical roots of a write grant, empty without one. `None` is a grant that cannot be read.
pub(super) fn grant_roots(write_grant: Option<&Value>) -> Option<Vec<String>> {
    let Some(roots) = write_grant.and_then(|grant| grant["canonical_roots"].as_array()) else {
        return Some(Vec::new());
    };
    let roots = roots.iter().map(|root| root.as_str().map(str::to_owned));
    roots.collect()
}

pub(super) fn payload(
    attempt: &Attempt,
    selected: &Selection,
    args: &SpawnArgs,
    sandbox: Sandbox,
) -> SpawnPayload {
    let id = &attempt.identity;
    let timeout = selected.run_timeout(args).unwrap_or_default() as u64;
    let execution_mode = selected.execution_mode(args);
    let mut prompt = args.prompt.clone();
    if execution_mode == "interactive" {
        prompt.push_str(STANDING_SEAT_SUFFIX);
    }
    let mode = if selected.checkout.cwd == selected.root {
        selected.checkout.mode
    } else {
        SpawnMode::Existing
    };
    let workspace = SpawnWorkspace {
        mode,
        path: (mode == SpawnMode::Existing).then(|| selected.checkout.cwd.clone()),
        branch_name: match mode {
            SpawnMode::Worktree | SpawnMode::Clone => Some(
                selected
                    .checkout
                    .branch
                    .clone()
                    .unwrap_or_else(|| "agent".to_owned()),
            ),
            SpawnMode::None | SpawnMode::Existing => None,
        },
        base_branch: args.base_branch.clone(),
    };
    SpawnPayload {
        project_name: selected.project_name.clone(),
        run_id: id.run_id.to_string(),
        session_id: id.child_session_id.to_string(),
        parent_session_id: Some(id.parent_session_id.to_string()),
        project_id: id.project_id.to_string(),
        terminal_id: id.terminal_id.map_or_else(String::new, |id| id.to_string()),
        agent_depth: u64::try_from(selected.depth).unwrap_or(0),
        max_agent_depth: MAX_AGENT_DEPTH as u64,
        workflow_name: args.workflow.clone().or_else(|| {
            selected.body["workflows"]["pipeline"]
                .as_str()
                .map(str::to_owned)
        }),
        provider: selected.provider.clone(),
        model: selected.model.clone(),
        model_lookup: None,
        prompt_transport: None,
        prompt,
        provider_args: Vec::new(),
        reasoning_effort: selected.reasoning(args).effective_effort,
        sandbox,
        timeout_seconds: timeout,
        source_root: selected.root.clone(),
        build_root: selected.build_root.clone(),
        credential_authority_roots: Vec::new(),
        external_write_roots: None,
        workspace,
        agent_name: Some(args.agent.clone()),
        api_base: None,
        api_token: None,
        codex_oss_provider: None,
        resume_session_id: selected
            .resume
            .as_ref()
            .map(|resume| resume.target.provider_thread.clone()),
        execution_mode: Some(execution_mode.to_owned()),
        code_index_preflight: (matches!(mode, SpawnMode::Worktree | SpawnMode::Clone)
            && !attempt.docs_task)
            .then(|| "best_effort".to_owned()),
        task_id: args.task_id.clone(),
        extra_env: Default::default(),
        codex_config_overrides: Vec::new(),
        droid_mode: if args.droid_mode == "interactive" {
            DroidMode::Interactive
        } else {
            DroidMode::Exec
        },
        prewarm_pre_commit_store: false,
        monitor: SpawnMonitor {
            auto_enter_agent_terminals: false,
            auto_enter_agent_interval_seconds: 1,
            auto_enter_approval_prompts: false,
            init_timeout_seconds: PREPARE_TIMEOUT.as_secs(),
        },
    }
}

/// Whether an agent definition names a variable or a secret that is reserved for the daemon's own
/// credentials. It also chooses the address, so it could send them anywhere. Nothing is read.
pub(super) fn names_daemon_credentials(body: &Value) -> bool {
    let fields = ["api_base", "api_token"].map(|field| body[field].as_str().unwrap_or_default());
    let variable = fields
        .iter()
        .flat_map(|text| text.split("${").skip(1))
        .filter_map(|reference| reference.split('}').next())
        .any(is_daemon_credential);
    let secret = fields
        .iter()
        .flat_map(|text| text.split(SECRET_REFERENCE).skip(1))
        .map(normalize_secret_name)
        .any(|name| is_daemon_credential(&name));
    variable || secret
}

/// The key of an agent definition: the secret `$secret:NAME`, the daemon's variable `${NAME}`
/// when that is the whole text, as in Python, or the text itself.
pub(super) async fn own_key(
    io: &dyn SpawnIo,
    body: &Value,
) -> Result<Option<String>, &'static str> {
    let Some(token) = body["api_token"].as_str() else {
        return Ok(None);
    };
    if let Some(name) = token.strip_prefix(SECRET_REFERENCE) {
        let key = io.secret(name).await.filter(|key| !key.is_empty());
        return key.map(Some).ok_or(NO_SECRET);
    }
    Ok(
        match token
            .strip_prefix("${")
            .and_then(|name| name.strip_suffix('}'))
        {
            Some(name) => std::env::var(name).ok(),
            None => Some(token.to_owned()),
        },
    )
}

/// Give a launch on this machine the address of its agent definition and the key read for it.
pub(super) fn use_own_endpoint(payload: &mut SpawnPayload, body: &Value, key: Option<String>) {
    payload.api_base = body["api_base"].as_str().map(str::to_owned);
    payload.api_token = key;
}

/// Run a launch on a generation endpoint. Its address and key are replaced together, so that no
/// other key reaches its server.
pub(super) fn use_endpoint(payload: &mut SpawnPayload, endpoint: &LaunchEndpoint) {
    payload.model = Some(endpoint.model.clone());
    payload.model_lookup = endpoint.lookup.clone();
    if endpoint.api_base.is_some() {
        payload.api_base = endpoint.api_base.clone();
        payload.api_token = endpoint.api_token.clone();
    }
    payload.codex_config_overrides = endpoint.codex_config_overrides.clone();
    let host = endpoint.sandbox_host.clone();
    payload.sandbox.allowed_domains.extend(host);
    payload.extra_env.extend(endpoint.child_env.clone());
}

/// Prepare and launch once. The error is a preparation on this machine that failed.
pub(super) async fn run(
    host: &SpawnHost,
    attempt: &Attempt,
    payload: SpawnPayload,
    budget: Duration,
    prompt: Option<&mut crate::wake_host::LaunchRegistration<'_>>,
) -> Result<LaunchOutcome, LaunchFailure> {
    let deadline = Instant::now() + budget;
    let plan;
    let machine = attempt.identity.machine_id.to_string();
    let route = if attempt.identity.machine_id == host.machine {
        let cwd = payload
            .workspace
            .path
            .as_deref()
            .unwrap_or(&payload.source_root);
        let mut preparation = host.io.prepare_hub(&payload, cwd);
        plan = match tokio::time::timeout_at(deadline, &mut preparation).await {
            Ok(prepared) => prepared?,
            Err(_) => {
                tracing::warn!(run_id = %attempt.identity.run_id, stage = "prepare", "Agent launch preparation timed out");
                // Preparation may still be issuing credentials. Keep dispatch closed and wait
                // for preparation to finish before allowing same-lease retirement.
                let detail = preparation.await.err().map(|failure| failure.detail);
                return Err(LaunchFailure::new(
                    ExitReason::PrepareTimeout,
                    detail.unwrap_or_default(),
                ));
            }
        };
        if let Some(prompt) = prompt {
            let Some(path) = plan.prompt_path.clone() else {
                return Ok(LaunchOutcome::NotDispatched);
            };
            prompt.attach_prompt(path);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        LaunchRoute::Hub(HubLaunchRequest {
            argv: &plan.argv,
            env: &plan.env,
            project_id: &payload.project_id,
            machine_id: &machine,
            child_session_id: &payload.session_id,
            parent_session_id: payload.parent_session_id.as_deref().unwrap_or_default(),
            agent_run_id: &payload.run_id,
            title: payload.agent_name.as_deref(),
            auth_cli: &payload.provider,
            cwd: &plan.cwd,
            timeout_ms: NonZeroU32::new(remaining.as_millis() as u32).unwrap_or(NonZeroU32::MIN),
            retry_terminal_id: Some(&payload.terminal_id),
        })
    } else {
        LaunchRoute::Node(Box::new(payload))
    };
    if !host.authorized().await {
        return Ok(LaunchOutcome::InDoubt);
    }
    if attempt.identity.machine_id == host.machine && !host.record_dispatch(attempt).await {
        return Ok(LaunchOutcome::NotDispatched);
    }
    if Instant::now() >= deadline {
        return Ok(LaunchOutcome::NotDispatched);
    }
    let result = tokio::time::timeout_at(
        deadline,
        host.io.launch(
            AdmittedLaunch {
                identity: attempt.identity.clone(),
                route,
            },
            deadline,
        ),
    )
    .await;
    Ok(match result {
        Ok(LaunchReceipt { identity, outcome }) if identity == attempt.identity => outcome,
        _ => LaunchOutcome::InDoubt,
    })
}
