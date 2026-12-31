//! Spawn contracts through the dormant native tool with synthetic host effects.

use anyhow::Result;
use gobby_agents::capture::TerminalIncarnation;
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::agent_spawn::{
    LaunchPlan, NoPromptRoute, PromptRoute, SpawnEndpoint, SpawnHost, SpawnIo, TerminalHealth,
};
use gobby_daemon::hub_launch::HubLaunchReply;
use gobby_daemon::hub_launch::composition::{
    AdmittedLaunch, LaunchIdentity, LaunchOutcome, LaunchReceipt, LaunchRoute,
};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::node_commands::{ExitReason, PromptTransport, Sandbox, SpawnPayload};
use gobby_daemon::nodes::agents::launch::LaunchFailure;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

use crate::fixture_database::migrated_database;

#[cfg(unix)]
#[path = "mcp_spawn_checkout_admission.rs"]
mod checkout_admission;
#[path = "mcp_spawn_codex_prompt.rs"]
mod codex_prompt;
#[path = "mcp_spawn_endpoints.rs"]
mod endpoints;
#[path = "mcp_spawn_launch_errors.rs"]
mod launch_errors;
#[path = "mcp_spawn_lifecycle.rs"]
mod lifecycle;
#[path = "mcp_spawn_model_refresh.rs"]
mod model_refresh;
#[path = "mcp_spawn_recorded_cases.rs"]
mod recorded_cases;
#[path = "mcp_spawn_relaunch.rs"]
mod relaunch;
#[path = "mcp_spawn_task_state.rs"]
mod task_state;

use lifecycle::{Pause, TestSpawnBinding};

const CALLER: &str = "92000000-0000-4000-8000-000000000001";
const PARENT: &str = "92000000-0000-4000-8000-000000000002";
const PROJECT: &str = "91000000-0000-4000-8000-000000000001";
const MACHINE: &str = "95000000-0000-4000-8000-000000000001";
const NODE: &str = "95000000-0000-4000-8000-000000000002";
const USER: &str = "94000000-0000-4000-8000-000000000001";
const TASK: &str = "93000000-0000-4000-8000-000000000001";
const DEPLOYMENT: &str = "9700000000000001";
const FIXTURE_PROMPT: &str = "Synthetic prompt.";
const REFUSAL: &str =
    include_str!("../../../tests/contracts/v3/agents_mcp_ag1_spawn_agent_refused.json");
const LOCAL: &str =
    include_str!("../../../tests/contracts/agents_launch/cases/local_spawn_tool.json");

#[derive(Default)]
pub(crate) struct FakeIo {
    hub: AtomicUsize,
    node: AtomicUsize,
    hub_refuses: bool,
    /// The error of a refused hub launch, in place of the usual one.
    refusal_text: Option<String>,
    lost_hub_replies: usize,
    node_offline: bool,
    lose_node_reply: bool,
    dead_after_launch: bool,
    uncertain_after_launch: bool,
    health_checks: AtomicUsize,
    absent_run: Option<Uuid>,
    uncertain_run: Option<Uuid>,
    scan_health: bool,
    dead_scan_run: Mutex<Option<Uuid>>,
    absence_checks: AtomicUsize,
    launch_pause: Option<Arc<Pause>>,
    health_pause: Option<Arc<Pause>>,
    inserted_user_content_in_argv: AtomicBool,
    launch_budget: Mutex<Option<Duration>>,
    compensated_run: Mutex<Option<(Uuid, bool)>>,
    stopped_terminal: Mutex<Option<Uuid>>,
    confirmed_stop: Mutex<Option<Uuid>>,
    stop_seen_at_compensation: Mutex<Option<Uuid>>,
    stop_unconfirmed: bool,
    refuse_next_stop: AtomicBool,
    cleanup_count: AtomicUsize,
    revoke_unavailable: bool,
    revoke_needs_retry: AtomicBool,
    bound_credential_roots: Vec<String>,
    received_credential_roots: Mutex<Vec<String>>,
    sandbox_settings: Option<Arc<Map<String, Value>>>,
    received_sandbox: Mutex<Option<Sandbox>>,
    received_prompt_transport: Mutex<Option<Value>>,
    received_nonempty_prompt: AtomicBool,
    prepared_hub_prompt: Mutex<Option<PreparedHubPrompt>>,
    node_prompt_contract_missing: bool,
    compensation_finished: tokio::sync::Notify,
    credentials: Option<Arc<gobby_runtime::managed::ManagedCredentials>>,
    last_launch: Mutex<Option<LaunchIdentity>>,
    capabilities: OnceLock<CapabilityCoordinator>,
    recollections: AtomicUsize,
    /// The definition's model after a recollection.
    model_switch: OnceLock<(Arc<Pool>, &'static str)>,
    preflight_modes: Mutex<Vec<Option<String>>>,
    /// The answer for every `endpoint:` model. A plain model has none.
    endpoint: Mutex<Option<Result<SpawnEndpoint, &'static str>>>,
    /// The agent's machine, the provider and the model.
    endpoint_requests: Mutex<Vec<(Uuid, String, String)>>,
    endpoint_pause: Option<Arc<Pause>>,
    /// One stored secret, its name and its value.
    secret: Option<(&'static str, &'static str)>,
    secret_pause: Option<Arc<Pause>>,
    /// What each launch was to start, on the hub or on a node.
    payloads: Mutex<Vec<SpawnPayload>>,
    prepare_refuses: bool,
    prepare_pause: Option<Arc<Pause>>,
    /// The only run whose credential can be revoked. `None` limits nothing.
    revoke_only: Mutex<Option<Uuid>>,
    /// Every preparation, launch, stop and completed revoke, in order.
    effects: Mutex<Vec<(&'static str, Uuid)>>,
    /// The provider session and prompt of the last hub preparation.
    prepared_resume: Mutex<Option<(Option<String>, String)>>,
    /// The next node launch's outcome, in place of a plain acceptance.
    node_outcome: Mutex<Option<LaunchOutcome>>,
    /// The screen and keyboard of every hub terminal. Without it the write route is retired, so
    /// no prompt is typed and no run fails for that.
    pane: Option<codex_prompt::Pane>,
}

#[cfg(unix)]
impl FakeIo {
    pub(crate) fn for_http(hub_refuses: bool) -> Self {
        Self {
            hub_refuses,
            ..Self::default()
        }
    }

    pub(crate) fn for_http_remote_in_doubt() -> (Self, &'static str) {
        (
            Self {
                lose_node_reply: true,
                ..Self::default()
            },
            NODE,
        )
    }

    pub(crate) fn dispatches(&self) -> usize {
        self.hub.load(Ordering::SeqCst) + self.node.load(Ordering::SeqCst)
    }

    pub(crate) fn last_launch(&self) -> Option<LaunchIdentity> {
        self.last_launch.lock().expect("launch log").clone()
    }
}

struct PreparedHubPrompt {
    transport: Option<PromptTransport>,
    empty: bool,
    resume_session_id: Option<String>,
}

impl SpawnIo for FakeIo {
    fn prepare_hub<'a>(
        &'a self,
        payload: &'a SpawnPayload,
        cwd: &'a str,
    ) -> BoxFut<'a, Result<LaunchPlan, LaunchFailure>> {
        Box::pin(async move {
            self.preflight_modes
                .lock()
                .unwrap()
                .push(payload.code_index_preflight.clone());
            self.payloads.lock().unwrap().push(payload.clone());
            let run = payload.run_id.parse().expect("fixture run id");
            self.effects.lock().unwrap().push(("prepare", run));
            *self.prepared_resume.lock().unwrap() =
                Some((payload.resume_session_id.clone(), payload.prompt.clone()));
            if let Some(pause) = &self.prepare_pause {
                pause.entered.notify_one();
                pause.release.notified().await;
            }
            if self.prepare_refuses {
                return Err(LaunchFailure::new(
                    ExitReason::PrepareFailed,
                    launch_errors::PREPARATION_DETAIL,
                ));
            }
            Ok(LaunchPlan::new(
                Vec::new(),
                Default::default(),
                cwd.to_owned(),
            ))
        })
    }

    fn node_connected(&self, machine: Uuid) -> bool {
        machine.to_string() == NODE && !self.node_offline
    }

    fn node_private_prompt_supported(&self, machine: Uuid) -> bool {
        self.node_connected(machine) && !self.node_prompt_contract_missing
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        Box::pin(async { Some(self.bound_credential_roots.clone()) })
    }

    fn sandbox_settings(&self) -> Option<Arc<Map<String, Value>>> {
        self.sandbox_settings.clone()
    }

    fn recollect_capabilities<'a>(&'a self, provider: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            self.recollections.fetch_add(1, Ordering::SeqCst);
            let Some(coordinator) = self.capabilities.get() else {
                return false;
            };
            let refreshed = coordinator.refresh_provider(provider).await;
            if let Some((pool, model)) = self.model_switch.get() {
                pool.get()
                    .await
                    .expect("definition connection")
                    .execute(
                        "UPDATE agent_definitions SET definition_json = definition_json || $1
                         WHERE name = 'synthetic-open-recipient'",
                        &[&json!({"model": model})],
                    )
                    .await
                    .expect("switch the definition's model");
            }
            refreshed
        })
    }

    fn local_endpoint<'a>(
        &'a self,
        machine: Uuid,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<Option<SpawnEndpoint>, &'static str>> {
        Box::pin(async move {
            if !model.starts_with("endpoint:") {
                return Ok(None);
            }
            self.endpoint_requests.lock().unwrap().push((
                machine,
                provider.to_owned(),
                model.to_owned(),
            ));
            if let Some(pause) = &self.endpoint_pause {
                pause.entered.notify_one();
                pause.release.notified().await;
            }
            self.endpoint.lock().unwrap().clone().transpose()
        })
    }

    fn secret<'a>(&'a self, name: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            if let Some(pause) = &self.secret_pause {
                pause.entered.notify_one();
                pause.release.notified().await;
            }
            self.secret
                .filter(|(stored, _)| *stored == name)
                .map(|(_, value)| value.to_owned())
        })
    }

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        deadline: Instant,
    ) -> BoxFut<'a, LaunchReceipt> {
        Box::pin(async move {
            let identity = launch.identity;
            *self.last_launch.lock().expect("launch log") = Some(identity.clone());
            self.effects
                .lock()
                .unwrap()
                .push(("launch", identity.run_id));
            *self.launch_budget.lock().unwrap() =
                Some(deadline.saturating_duration_since(Instant::now()));
            if let Some(pause) = &self.launch_pause {
                pause.entered.notify_one();
                pause.release.notified().await;
            }
            let outcome = match launch.route {
                LaunchRoute::Hub(request) => {
                    let carries_user_content = request.argv.iter().any(|arg| {
                        arg.contains(FIXTURE_PROMPT)
                            || request.env.iter().any(|(key, value)| {
                                (key.ends_with("_TOKEN") || key.ends_with("_API_KEY"))
                                    && !value.is_empty()
                                    && arg.contains(value)
                            })
                    });
                    self.inserted_user_content_in_argv
                        .fetch_or(carries_user_content, Ordering::SeqCst);
                    let dispatch = self.hub.fetch_add(1, Ordering::SeqCst);
                    if dispatch < self.lost_hub_replies {
                        return LaunchReceipt {
                            identity,
                            outcome: LaunchOutcome::InDoubt,
                        };
                    }
                    LaunchOutcome::HubReply(Box::new(HubLaunchReply {
                        success: !self.hub_refuses,
                        status: if self.hub_refuses {
                            "failed"
                        } else {
                            "running"
                        }
                        .into(),
                        run_id: identity.run_id.to_string(),
                        child_session_id: Some(identity.child_session_id.to_string()),
                        terminal_id: identity.terminal_id.map(|id| id.to_string()),
                        pid: (!self.hub_refuses).then_some(12345),
                        backend: Some("native".into()),
                        error: self
                            .hub_refuses
                            .then(|| self.refusal_text.clone())
                            .map(|text| {
                                text.unwrap_or_else(|| {
                                    format!("Synthetic refusal: {FIXTURE_PROMPT}")
                                })
                            }),
                        error_detail: None,
                        message: None,
                        codex_session_id: None,
                        locator: None,
                        retryable_infrastructure: false,
                        prior_attempt: None,
                    }))
                }
                LaunchRoute::Node(payload) => {
                    let wire =
                        serde_json::to_value(&payload).expect("fixture spawn payload serializes");
                    *self.received_prompt_transport.lock().unwrap() =
                        wire.get("prompt_transport").cloned();
                    self.received_nonempty_prompt
                        .store(!payload.prompt.is_empty(), Ordering::SeqCst);
                    *self.received_credential_roots.lock().unwrap() =
                        payload.credential_authority_roots.clone();
                    *self.received_sandbox.lock().unwrap() = Some(payload.sandbox.clone());
                    self.payloads.lock().unwrap().push((*payload).clone());
                    self.node.fetch_add(1, Ordering::SeqCst);
                    if self.lose_node_reply {
                        LaunchOutcome::InDoubt
                    } else {
                        let outcome = self.node_outcome.lock().unwrap().take();
                        outcome.unwrap_or(LaunchOutcome::NodeAccepted(None))
                    }
                }
            };
            if let Some(pause) = &self.launch_pause {
                pause.returned.notify_one();
            }
            LaunchReceipt { identity, outcome }
        })
    }

    fn compensate(&self, run: Uuid, clean_isolation: bool) -> BoxFut<'_, bool> {
        Box::pin(async move {
            *self.stop_seen_at_compensation.lock().unwrap() = *self.confirmed_stop.lock().unwrap();
            let only = *self.revoke_only.lock().unwrap();
            if self.revoke_unavailable || only.is_some_and(|only| only != run) {
                self.revoke_needs_retry.store(true, Ordering::SeqCst);
                self.compensation_finished.notify_one();
                return false;
            }
            if let Some(credentials) = &self.credentials {
                let outcome = credentials
                    .revoke(run, None, "synthetic-spawn")
                    .await
                    .unwrap();
                if !outcome.completed {
                    self.revoke_needs_retry.store(true, Ordering::SeqCst);
                    self.compensation_finished.notify_one();
                    return false;
                }
            }
            self.effects.lock().unwrap().push(("revoke", run));
            *self.compensated_run.lock().unwrap() = Some((run, clean_isolation));
            if clean_isolation {
                self.cleanup_count.fetch_add(1, Ordering::SeqCst);
            }
            self.compensation_finished.notify_one();
            true
        })
    }

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool> {
        Box::pin(async move {
            *self.stopped_terminal.lock().unwrap() = Some(terminal.terminal_id);
            if self.stop_unconfirmed || self.refuse_next_stop.swap(false, Ordering::SeqCst) {
                return false;
            }
            self.effects.lock().unwrap().push(("stop", run));
            *self.confirmed_stop.lock().unwrap() = Some(terminal.terminal_id);
            true
        })
    }

    fn prompt_route(&self) -> Result<PromptRoute, NoPromptRoute> {
        let pane = self.pane.as_ref().ok_or(NoPromptRoute::Retired)?;
        pane.route().ok_or(NoPromptRoute::Unpublished)
    }

    fn pane_text(&self, _: Uuid, _: Uuid) -> BoxFut<'_, Option<String>> {
        Box::pin(async { self.pane.as_ref().map(codex_prompt::Pane::text) })
    }

    fn health(&self, run: Uuid, _: Uuid) -> BoxFut<'_, TerminalHealth> {
        Box::pin(async move {
            if let Some(pane) = &self.pane {
                return pane.health();
            }
            if self.scan_health {
                return if *self.dead_scan_run.lock().unwrap() == Some(run) {
                    TerminalHealth::Dead { snapshot: None }
                } else {
                    TerminalHealth::Uncertain
                };
            }
            if self.uncertain_run == Some(run) {
                return TerminalHealth::Uncertain;
            }
            if self.absent_run == Some(run) {
                self.absence_checks.fetch_add(1, Ordering::SeqCst);
                return TerminalHealth::Dead { snapshot: None };
            }
            let check = self.health_checks.fetch_add(1, Ordering::SeqCst);
            if check == 0 {
                return TerminalHealth::Live;
            }
            if let Some(pause) = &self.health_pause {
                pause.entered.notify_one();
                pause.release.notified().await;
                pause.returned.notify_one();
            }
            if self.uncertain_after_launch {
                TerminalHealth::Uncertain
            } else if self.dead_after_launch {
                TerminalHealth::Dead {
                    snapshot: Some(format!(
                        "{}\npassword=spawn-fixture-secret\nprovider exited",
                        "x".repeat(2048)
                    )),
                }
            } else {
                TerminalHealth::Live
            }
        })
    }
}

struct PausedPreparation {
    effects: Arc<FakeIo>,
    pause: Arc<Pause>,
    succeeds: bool,
}

impl SpawnIo for PausedPreparation {
    fn prepare_hub<'a>(
        &'a self,
        payload: &'a gobby_daemon::node_commands::SpawnPayload,
        cwd: &'a str,
    ) -> BoxFut<'a, Result<LaunchPlan, LaunchFailure>> {
        Box::pin(async move {
            *self.effects.prepared_hub_prompt.lock().unwrap() = Some(PreparedHubPrompt {
                transport: payload.prompt_transport,
                empty: payload.prompt.is_empty(),
                resume_session_id: payload.resume_session_id.clone(),
            });
            self.pause.entered.notify_one();
            self.pause.release.notified().await;
            self.pause.returned.notify_one();
            if self.succeeds {
                self.effects.prepare_hub(payload, cwd).await
            } else {
                Err(LaunchFailure::new(ExitReason::PrepareFailed, ""))
            }
        })
    }

    fn node_connected(&self, machine: Uuid) -> bool {
        self.effects.node_connected(machine)
    }

    fn node_private_prompt_supported(&self, machine: Uuid) -> bool {
        self.effects.node_private_prompt_supported(machine)
    }

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        deadline: Instant,
    ) -> BoxFut<'a, LaunchReceipt> {
        self.effects.launch(launch, deadline)
    }

    fn health(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, TerminalHealth> {
        self.effects.health(run, terminal)
    }

    fn compensate(&self, run: Uuid, clean_isolation: bool) -> BoxFut<'_, bool> {
        self.effects.compensate(run, clean_isolation)
    }

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool> {
        self.effects.stop_unsettled_launch(run, terminal)
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        self.effects.credential_authority_roots()
    }

    fn sandbox_settings(&self) -> Option<Arc<Map<String, Value>>> {
        self.effects.sandbox_settings()
    }

    fn local_endpoint<'a>(
        &'a self,
        machine: Uuid,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<Option<SpawnEndpoint>, &'static str>> {
        self.effects.local_endpoint(machine, provider, model)
    }
}

async fn call(registry: &ToolRegistry, caller: &str, args: Value) -> Result<Value> {
    Ok(registry
        .call("gobby-agents", "spawn_agent", context(caller), args)
        .await?)
}

/// Starts a spawn on this machine whose launch is held at `reached`, and gives its run and child.
/// The caller stops waiting there; the launch goes on without it.
async fn held_launch(
    pool: &Pool,
    registry: &ToolRegistry,
    args: Value,
    reached: &tokio::sync::Notify,
) -> Result<(Uuid, Uuid)> {
    let limit = Duration::from_secs(10);
    {
        let mut pending = Box::pin(call(registry, PARENT, args));
        tokio::select! {
            held = tokio::time::timeout(limit, reached.notified()) => held?,
            answer = &mut pending => {
                let answer = answer?;
                anyhow::ensure!(answer["success"] == true, "fixture spawn: {answer}");
                tokio::time::timeout(limit, reached.notified()).await?;
            }
        }
    }
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT id, child_session_id FROM agent_runs
             WHERE resume_metadata_json ? 'native_spawn_phase'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            &[],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

#[tokio::test]
async fn spawn_agent_refuses_an_absent_host_without_connecting_to_a_hub() -> Result<()> {
    let pool = super::lazy_pool();
    let registry = registry(&pool, &mut Extensions::new())?;
    let answer = registry
        .call(
            "gobby-agents",
            "spawn_agent",
            context(PARENT),
            spawn_arguments(),
        )
        .await;
    assert!(matches!(answer, Err(ToolError::Failed { code, message })
        if code == "native_spawn_unavailable" && message == "Native agent spawn is unavailable"));
    assert_eq!(pool.status().size, 0);
    Ok(())
}

#[test]
fn spawn_agent_replays_authority_refusal_before_model_and_task_resolution() -> Result<()> {
    let case: Value = serde_json::from_str(REFUSAL)?;
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let mut args = case["invocation"]["arguments"].clone();
        assert_eq!(
            call(registry, CALLER, args.clone()).await?,
            case["response"]
        );
        args["parent_session_id"] = json!(PARENT);
        assert_eq!(call(registry, CALLER, args).await?, case["response"]);
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(
            io.hub.load(Ordering::SeqCst) + io.node.load(Ordering::SeqCst),
            0
        );
        Ok(())
    })
}

#[test]
fn spawn_agent_replays_missing_placement_and_live_resume() -> Result<()> {
    let recording: Value = serde_json::from_str(LOCAL)?;
    let cases = recording["cases"].as_array().expect("local spawn cases");
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        for id in [
            "local-placed-preflight-refused",
            "local-resume-session-refused",
        ] {
            let case = cases.iter().find(|case| case["id"] == id).expect(id);
            let mut args = spawn_arguments();
            let mut expected = case["expect"]["result"]["spawn"].clone();
            let error = expected["error"].as_str().expect("refusal message");
            if let Some(workspace) = case["input"]["placement"]["tab"]["workspace"].as_str() {
                expected["error"] = json!(error.replace("@uuid:1@", workspace));
                args["placement"] = case["input"]["placement"].clone();
            } else {
                expected["error"] = json!(error.replace("@session:seat@", CALLER));
                args["resume_session_id"] = json!(CALLER);
            }
            assert_eq!(call(registry, PARENT, args).await?, expected, "{id}");
            assert_eq!(launch_rows(pool).await?, before, "{id}");
        }
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn spawn_agent_replays_hub_launch_and_records_the_transferred_claim() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let mut args = spawn_arguments();
        args["task_id"] = json!(TASK);
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], true);
        assert_eq!(answer["status"], "starting");
        let run = read_id(&answer, "run_id");
        let child = read_id(&answer, "child_session_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool.get().await?.query_one(
            "SELECT t.claimed_by_session_id, m.metadata_json FROM tasks t
             JOIN inter_session_messages m ON m.from_session = $1 AND m.message_type = 'agent_started'
             WHERE t.id = $2::text::uuid AND m.to_session = $3::text::uuid",
            &[&child, &TASK, &PARENT],
        ).await?;
        assert_eq!(row.get::<_, Option<Uuid>>(0), Some(child));
        let receipt: Value = row.get(1);
        assert_eq!(
            receipt,
            json!({"run_id": run, "child_session_id": child, "claim": true})
        );
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        assert_eq!(io.node.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn spawn_agent_refuses_a_remote_interactive_prompt_without_a_composer_ledger() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let mut args = spawn_arguments();
        args["provider"] = json!("claude");
        args["machine"] = json!(NODE);
        args["execution_mode"] = json!("interactive");
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "remote_composer_ledger_unavailable");
        assert!(!serde_json::to_string(&answer)?.contains(FIXTURE_PROMPT));
        assert_eq!(io.node.load(Ordering::SeqCst), 0);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(launch_rows(pool).await?, before);
        Ok(())
    })
}

#[test]
fn native_spawn_marks_the_prompt_transport_on_its_node_payload() -> Result<()> {
    fixture(FakeIo::default(), async |_, registry, io| {
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(
            answer["success"], true,
            "connected fixture node accepts launch"
        );
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        assert_eq!(
            *io.received_prompt_transport.lock().unwrap(),
            Some(json!("private_v1")),
            "the native producer must opt into private prompt delivery"
        );
        Ok(())
    })
}

#[test]
fn native_spawn_marks_an_interactive_suffix_without_a_raw_prompt() -> Result<()> {
    fixture(FakeIo::default(), async |_, registry, io| {
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        args["execution_mode"] = json!("interactive");
        args["prompt"] = json!("");
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], true);
        assert!(io.received_nonempty_prompt.load(Ordering::SeqCst));
        assert_eq!(
            *io.received_prompt_transport.lock().unwrap(),
            Some(json!("private_v1"))
        );
        Ok(())
    })
}

#[test]
fn native_spawn_marks_an_empty_fresh_prompt() -> Result<()> {
    assert_eq!(
        native_local_empty_prompt_transport(false)?,
        Some(PromptTransport::PrivateV1),
        "native fresh launch must mark an empty final prompt"
    );
    Ok(())
}

#[test]
fn native_spawn_marks_an_empty_resume_prompt() -> Result<()> {
    assert_eq!(
        native_local_empty_prompt_transport(true)?,
        Some(PromptTransport::PrivateV1),
        "native resume must mark an empty final prompt"
    );
    Ok(())
}

fn native_local_empty_prompt_transport(resume: bool) -> Result<Option<PromptTransport>> {
    fixture_with_binding(
        FakeIo::default(),
        async move |pool, registry, _, binding, _| {
            let io = Arc::new(FakeIo::default());
            let preparation = Arc::new(Pause::default());
            preparation.release.notify_one();
            let host = SpawnHost::new(
                Arc::clone(pool),
                MACHINE.parse()?,
                Arc::new(PausedPreparation {
                    effects: Arc::clone(&io),
                    pause: Arc::clone(&preparation),
                    succeeds: true,
                }),
                Duration::from_millis(10),
            )?;
            binding.send_replace(Some(Arc::new(host)));
            let mut args = spawn_arguments();
            args["provider"] = json!("claude");
            args["execution_mode"] = json!("one_shot");
            args["prompt"] = json!("");
            if resume {
                let client = pool.get().await?;
                client
                    .execute(
                        "UPDATE sessions SET status = 'paused', source = 'claude',
                             external_id = 'fixture-claude-thread'
                         WHERE id = $1::text::uuid",
                        &[&CALLER],
                    )
                    .await?;
                client
                    .execute(
                        "UPDATE agent_runs SET status = 'completed', provider = 'claude'
                         WHERE child_session_id = $1::text::uuid",
                        &[&CALLER],
                    )
                    .await?;
                args["resume_session_id"] = json!(CALLER);
            }

            let answer = call(registry, PARENT, args).await?;

            assert_eq!(
                answer["success"], true,
                "the fixture must reach local launch"
            );
            tokio::time::timeout(Duration::from_secs(5), preparation.returned.notified()).await?;
            let prepared = io.prepared_hub_prompt.lock().unwrap();
            let prepared = prepared.as_ref().expect("local preparation was observed");
            assert!(prepared.empty, "the final prompt must be empty");
            assert_eq!(
                prepared.resume_session_id.as_deref(),
                resume.then_some("fixture-claude-thread")
            );
            Ok(prepared.transport)
        },
    )
}

#[test]
fn native_spawn_refuses_an_empty_autonomous_prompt_to_an_unproved_node() -> Result<()> {
    fixture(
        FakeIo {
            node_prompt_contract_missing: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let before = launch_rows(pool).await?;
            let answer = call(registry, PARENT, empty_autonomous_node_arguments()).await?;
            assert_eq!(answer["error_code"], "remote_prompt_transport_unavailable");
            assert_eq!(answer["success"], false);
            assert_eq!(launch_rows(pool).await?, before);
            assert_eq!(io.node.load(Ordering::SeqCst), 0);
            assert_eq!(io.hub.load(Ordering::SeqCst), 0);
            Ok(())
        },
    )
}

#[test]
fn native_spawn_marks_an_empty_autonomous_prompt_to_a_proved_node() -> Result<()> {
    fixture(FakeIo::default(), async |_, registry, io| {
        let answer = call(registry, PARENT, empty_autonomous_node_arguments()).await?;
        assert_eq!(answer["success"], true);
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        assert!(!io.received_nonempty_prompt.load(Ordering::SeqCst));
        assert_eq!(
            *io.received_prompt_transport.lock().unwrap(),
            Some(json!("private_v1")),
            "a proved node receives the native marker even without a prompt"
        );
        Ok(())
    })
}

fn empty_autonomous_node_arguments() -> Value {
    let mut args = spawn_arguments();
    args["machine"] = json!(NODE);
    args["execution_mode"] = json!("one_shot");
    args["prompt"] = json!("");
    args
}

#[test]
fn native_spawn_refuses_unproved_node_prompt_transport_before_reservation() -> Result<()> {
    fixture(
        FakeIo {
            node_prompt_contract_missing: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            assert!(io.node_prompt_contract_missing);
            let before = launch_rows(pool).await?;
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            let answer = call(registry, PARENT, args).await?;
            assert_eq!(answer["error_code"], "remote_prompt_transport_unavailable");
            assert_eq!(answer["success"], false);
            assert_eq!(io.node.load(Ordering::SeqCst), 0);
            assert_eq!(io.hub.load(Ordering::SeqCst), 0);
            assert_eq!(launch_rows(pool).await?, before);
            Ok(())
        },
    )
}

#[test]
fn native_spawn_selects_code_index_preflight_for_non_docs_isolation() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        for (mode, task_id, category) in [
            ("worktree", Some(TASK), None),
            ("clone", Some(TASK), Some("code")),
            ("worktree", None, None),
            ("worktree", Some(TASK), Some("docs")),
            ("clone", Some(TASK), Some("docs")),
            ("none", None, None),
        ] {
            let mut args = spawn_arguments();
            args["checkout_mode"] = json!(mode);
            args["claim"] = json!(false);
            if let Some(task_id) = task_id {
                pool.get()
                    .await?
                    .execute(
                        "UPDATE tasks SET category = $2 WHERE id = $1::text::uuid",
                        &[&task_id, &category],
                    )
                    .await?;
                args["task_id"] = json!(task_id);
            }
            let answer = call(registry, PARENT, args).await?;
            assert_eq!(
                answer["success"], true,
                "{mode}, task category: {category:?}"
            );
            wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
        }
        let observed = io.preflight_modes.lock().unwrap();
        assert_eq!(
            observed.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                Some("best_effort"),
                Some("best_effort"),
                Some("best_effort"),
                None,
                None,
                None
            ]
        );
        Ok(())
    })
}

#[test]
fn spawn_agent_does_not_redispatch_or_compensate_a_remote_launch_in_doubt() -> Result<()> {
    fixture(
        FakeIo {
            lose_node_reply: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            args["task_id"] = json!(TASK);
            args["provider"] = json!("codex");
            let first = call(registry, PARENT, args.clone()).await?;
            let run = read_id(&first, "run_id");
            let terminal = read_id(&first, "terminal_id");
            assert_eq!(
                first,
                json!({
                    "success": false,
                    "error_code": "spawn_in_doubt",
                    "error": "node_reply_lost",
                    "stage": null,
                    "run_id": run,
                    "terminal_id": terminal
                })
            );
            assert_eq!(io.node.load(Ordering::SeqCst), 1);
            assert_eq!(call(registry, PARENT, args).await?["success"], false);
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT r.machine_id, r.status, t.id, t.state, d.run_id
                     FROM agent_runs r JOIN terminals t ON r.id = t.agent_run_id
                     JOIN task_dispatch_mutex d ON d.task_id = r.task_id WHERE r.id = $1",
                    &[&run],
                )
                .await?;
            assert_eq!(row.get::<_, Uuid>(0).to_string(), NODE);
            assert_eq!(row.get::<_, String>(1), "pending");
            assert_eq!(row.get::<_, Uuid>(2), terminal);
            assert_ne!(row.get::<_, String>(3), "exited");
            assert_eq!(row.get::<_, Uuid>(4), run);
            assert_eq!(io.node.load(Ordering::SeqCst), 1);
            assert_eq!(io.hub.load(Ordering::SeqCst), 0);
            Ok(())
        },
    )
}

#[test]
fn spawn_agent_health_fails_a_dead_attempt_with_a_bounded_redacted_tail() -> Result<()> {
    fixture(
        FakeIo {
            dead_after_launch: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            assert_eq!(answer["success"], true);
            let run = read_id(&answer, "run_id");
            wait_for_status(pool, run, "error").await?;
            let row = pool
                .get()
                .await?
                .query_one("SELECT error FROM agent_runs WHERE id = $1", &[&run])
                .await?;
            let error: String = row.get(0);
            let tail = error
                .split_once("\nPane output:\n")
                .expect("bounded pane tail")
                .1;
            let tail = tail
                .split_once("\ncapture_id=")
                .map_or(tail, |(text, _)| text);
            assert!(tail.chars().count() <= 1_024);
            assert!(tail.contains("provider exited"));
            assert!(!error.contains("spawn-fixture-secret"));
            assert_eq!(io.health_checks.load(Ordering::SeqCst), 2);
            Ok(())
        },
    )
}

#[test]
fn spawn_agent_refuses_revoked_and_superseded_authority() -> Result<()> {
    for revoked in [true, false] {
        fixture(FakeIo::default(), async |pool, registry, io| {
            let before = launch_rows(pool).await?;
            let capture = pool.capture_fence();
            if revoked {
                pool.revoke_fence();
            } else {
                store_epoch(pool, 2).await?;
            }
            let answer = capture
                .clone()
                .scope(call(registry, PARENT, spawn_arguments()))
                .await;
            assert!(capture.refused(), "the captured lease must refuse spawn");
            if let Ok(answer) = answer {
                assert_eq!(answer["success"], false);
            }
            assert_eq!(launch_rows(pool).await?, before);
            assert_eq!(io.hub.load(Ordering::SeqCst), 0);
            Ok(())
        })?;
    }
    Ok(())
}

fn read_id(answer: &Value, field: &str) -> Uuid {
    Uuid::parse_str(answer[field].as_str().expect(field)).expect("spawn UUID")
}

async fn wait_for_status(pool: &Pool, run: Uuid, status: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = pool
                .get()
                .await?
                .query_one("SELECT status FROM agent_runs WHERE id = $1", &[&run])
                .await?;
            if row.get::<_, String>(0) == status {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?
}

fn fixture<T>(
    io: FakeIo,
    test: impl AsyncFnOnce(&Pool, &ToolRegistry, &FakeIo) -> Result<T>,
) -> Result<T> {
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        test(pool, registry, io).await
    })
}

fn fixture_with_binding<T>(
    io: FakeIo,
    test: impl AsyncFnOnce(&Arc<Pool>, &ToolRegistry, &FakeIo, &TestSpawnBinding, &str) -> Result<T>,
) -> Result<T> {
    let url = database_url_for_tests().expect("isolated hub URL");
    let guard =
        check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).expect("isolated hub");
    let database = migrated_database(&guard).expect("migrate spawn fixture");
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-spawn-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let checkout = tempfile::tempdir()?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            seed(
                &pool,
                checkout.path().to_str().expect("UTF-8 fixture checkout"),
            )
            .await?;
            store_epoch(&pool, 1).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let io = Arc::new(io);
            let (binding, receiver) = tokio::sync::watch::channel(Some(test_host(&pool, &io)?));
            let mut services = Extensions::new();
            services.insert(receiver);
            let registry = registry(&pool, &mut services)?;
            test(&pool, &registry, &io, &binding, database.url()).await
        });
    drop(pool);
    database.teardown().expect("drop spawn fixture");
    result
}

fn test_host(pool: &Arc<Pool>, io: &Arc<FakeIo>) -> Result<Arc<SpawnHost>> {
    let host = SpawnHost::new(
        Arc::clone(pool),
        MACHINE.parse()?,
        io.clone(),
        Duration::from_millis(50),
    )?;
    Ok(Arc::new(host))
}

fn registry(pool: &Arc<Pool>, services: &mut Extensions) -> Result<ToolRegistry> {
    Ok(production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::clone(pool),
        services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })?)
}

fn context(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.into()),
        machine_id: Some(MACHINE.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(ToolCaller::Session {
            session_id: session.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
        }),
        ..ToolContext::default()
    }
}

fn spawn_arguments() -> Value {
    // These lifecycle fixtures have a launch runtime but no interactive provider hook.
    json!({
        "agent": "synthetic-open-recipient",
        "prompt": FIXTURE_PROMPT,
        "parent_session_id": PARENT,
        "provider": "codex"
    })
}

async fn seed(pool: &Pool, path: &str) -> Result<()> {
    let client = pool.get().await?;
    let definition = json!({
        "name": "synthetic-open-recipient",
        "surfaces": ["spawn"],
        "provider": "codex",
        "model": "synthetic-model",
        "reasoning_effort": "medium",
        "prompts": {"agent": "Synthetic caller."},
        "spawnable_agents": ["synthetic-allowed-child"],
        "workflows": {"rule_selectors": {}}
    });
    client.execute(
        "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
         VALUES ('96000000-0000-4000-8000-000000000001', 'synthetic-open-recipient', true, $1, 'custom')",
        &[&definition],
    ).await?;
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
            VALUES ('{USER}', 'spawn@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'spawn-hub', '{USER}'), ('{NODE}', 'spawn-node', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'spawn-fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
            VALUES ('{CALLER}', 'spawn-caller', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active'),
                   ('{PARENT}', 'spawn-parent', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                provider, prompt, agent_name, status)
            VALUES ('97000000-0000-4000-8000-000000000001', '{MACHINE}', '{PARENT}', '{CALLER}',
                    'codex', 'Synthetic caller.', 'synthetic-open-recipient', 'running');
         UPDATE sessions SET agent_run_id = '97000000-0000-4000-8000-000000000001',
                             agent_depth = 1, parent_session_id = '{PARENT}' WHERE id = '{CALLER}';
         INSERT INTO session_variables (session_id, variables)
             VALUES ('{CALLER}', jsonb_build_object('_agent_type', 'synthetic-open-recipient'));
         INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
            VALUES ('{TASK}', '{PROJECT}', 'Synthetic task', 1, '{PARENT}');"
        ))
        .await?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $3::text::uuid, $4), ($2::text::uuid, $3::text::uuid, $4)",
            &[&MACHINE, &NODE, &PROJECT, &path],
        )
        .await?;
    Ok(())
}

async fn store_epoch(pool: &Pool, epoch: i64) -> Result<()> {
    pool.get().await?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, $2, 'synthetic') ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = $2",
        &[&DEPLOYMENT, &epoch],
    ).await?;
    Ok(())
}

async fn launch_rows(pool: &Pool) -> Result<[i64; 4]> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT count(*) FROM agent_runs), (SELECT count(*) FROM terminals),
                (SELECT count(*) FROM sessions), (SELECT count(*) FROM task_dispatch_mutex)",
            &[],
        )
        .await?;
    Ok([row.get(0), row.get(1), row.get(2), row.get(3)])
}
