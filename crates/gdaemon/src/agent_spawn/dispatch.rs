use std::num::NonZeroU32;

use gobby_agents::spawn_eligibility::MAX_AGENT_DEPTH;
use serde_json::Value;
use tokio::time::Instant;

use crate::hub_launch::HubLaunchRequest;
use crate::hub_launch::composition::{AdmittedLaunch, LaunchOutcome, LaunchReceipt, LaunchRoute};
use crate::node_commands::{
    DroidMode, Sandbox, SandboxBackend, SandboxMode, SpawnMode, SpawnMonitor, SpawnPayload,
    SpawnWorkspace,
};
use crate::nodes::agents::commands::PREPARE_TIMEOUT;

use super::SpawnHost;
use super::admission::Attempt;
use super::preflight::Selection;
use super::request::SpawnArgs;

pub(super) fn payload(
    attempt: &Attempt,
    selected: &Selection,
    args: &SpawnArgs,
    write_grant: Option<&Value>,
) -> SpawnPayload {
    let id = &attempt.identity;
    let trusted = selected
        .network
        .as_deref()
        .or_else(|| selected.body["network"].as_str())
        == Some("trusted");
    let allowed_domains = if trusted {
        serde_json::from_str::<Value>(include_str!(
            "../../../../src/gobby/data/sandbox/trusted_domains.json"
        ))
        .ok()
        .and_then(|seed| {
            seed["categories"].as_object().map(|categories| {
                categories
                    .values()
                    .filter_map(Value::as_array)
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let timeout = selected.run_timeout(args).unwrap_or_default() as u64;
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
        prompt: args.prompt.clone(),
        provider_args: Vec::new(),
        reasoning_effort: selected.reasoning(args).effective_effort,
        sandbox: Sandbox {
            enabled: true,
            backend: SandboxBackend::Srt,
            mode: SandboxMode::Restrictive,
            allow_network: false,
            extra_read_paths: Vec::new(),
            extra_write_paths: write_grant
                .and_then(|grant| grant["canonical_roots"].as_array())
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            extra_deny_read_paths: Vec::new(),
            extra_deny_write_paths: Vec::new(),
            allowed_domains,
            denied_domains: Vec::new(),
            allow_git_network: trusted,
            allow_package_registries: trusted,
            allow_unix_sockets: Vec::new(),
        },
        timeout_seconds: timeout,
        source_root: selected.root.clone(),
        build_root: selected.build_root.clone(),
        credential_authority_roots: Vec::new(),
        workspace,
        agent_name: Some(args.agent.clone()),
        api_base: None,
        api_token: None,
        codex_oss_provider: None,
        resume_session_id: selected
            .resume
            .as_ref()
            .map(|resume| resume.target.provider_thread.clone()),
        execution_mode: args.execution_mode.clone(),
        code_index_preflight: None,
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

pub(super) async fn run(
    host: &SpawnHost,
    attempt: &Attempt,
    payload: SpawnPayload,
) -> LaunchOutcome {
    let deadline = Instant::now() + PREPARE_TIMEOUT;
    let plan;
    let machine = attempt.identity.machine_id.to_string();
    let route = if attempt.identity.machine_id == host.machine {
        let cwd = payload
            .workspace
            .path
            .as_deref()
            .unwrap_or(&payload.source_root);
        plan = match tokio::time::timeout_at(deadline, host.io.prepare_hub(&payload, cwd)).await {
            Ok(Some(plan)) => plan,
            Ok(None) | Err(_) => return LaunchOutcome::NotDispatched,
        };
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
        return LaunchOutcome::InDoubt;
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
    match result {
        Ok(LaunchReceipt { identity, outcome }) if identity == attempt.identity => outcome,
        _ => LaunchOutcome::InDoubt,
    }
}
