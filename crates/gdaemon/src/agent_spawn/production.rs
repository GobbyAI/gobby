use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use gobby_agents::capture::{Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_ai::AiState;
use gobby_ai::llm::endpoint_prepare::{UNKNOWN, prepare_launch};
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_core::bootstrap::{HubDatabaseBootstrap, RunMode};
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::group::System;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_core::{break_glass, capability_signing_key::capability_signing_key_path};
use gobby_runtime::managed::ManagedCredentials;
use gobby_runtime::managed_credentials_for_home;
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::spawn_grant::{SpawnGrantRequest, issue_spawn_grant};
use gobby_terminals::local_spawn::ThemeSource;
use gobby_terminals::repository;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::hub_launch::composition::{AdmittedLaunch, LaunchOutcome, LaunchReceipt, LaunchRoute};
use crate::hub_launch::native::{NativeLaunches, Surroundings, route_launch};
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::{registry_hook::NativeToolsSlot, routing::Backend};
use crate::node_commands::{ExitReason, SpawnPayload};
use crate::nodes::agents::code_index;
use crate::nodes::agents::codex_prompt::PANE_LINES;
use crate::nodes::agents::commands::SEED_TIMEOUT;
use crate::nodes::agents::executable::find_on_path;
use crate::nodes::agents::launch::{LaunchContext, LaunchFailure, prepare};
use crate::nodes::agents::repair::{self, RepairEnv};
use crate::nodes::agents::sandbox::operator_bootstrap_path;
use crate::nodes::agents::sandbox::runtime::verify_srt_installation;
use crate::nodes::code_index_warning::append_warning;
use crate::nodes::{HubNodes, NativeRoutes};
use crate::run_terminal::{GtermRunHost, RunTerminals};
use crate::state::TerminalRouteSlot;
use crate::terminal_tools::terminal_for_session;

use super::{
    LaunchPlan, NoPromptRoute, PromptRoute, SpawnEndpoint, SpawnHost, SpawnIo, TerminalHealth,
    dispatch, isolation,
};

#[derive(Clone)]
pub(crate) struct Binding {
    slot: watch::Sender<Option<Arc<SpawnHost>>>,
    bootstrap_path: PathBuf,
}

impl Binding {
    pub(crate) fn install(extensions: &mut Extensions, bootstrap_path: &Path) {
        let (binding, receiver) = watch::channel::<Option<Arc<SpawnHost>>>(None);
        extensions.insert(receiver);
        extensions.insert(Self {
            slot: binding,
            bootstrap_path: bootstrap_path.to_owned(),
        });
    }

    pub(crate) async fn start(
        &self,
        context: &FamilyContext,
        pool: &Arc<Pool>,
        routes: &NativeRoutes,
        bootstrap: &HubDatabaseBootstrap,
        home: &Path,
        fence: WriteFence,
    ) {
        let native_spawn = context
            .extension::<NativeToolsSlot>()
            .and_then(|slot| slot.get())
            .is_some_and(|tools| {
                tools.table().backend("gobby-agents", "spawn_agent") == Backend::Native
            });
        if !native_spawn {
            return;
        }
        let nodes = match (routes, bootstrap.mode) {
            (NativeRoutes::Hub(nodes), _) => Arc::clone(nodes),
            // It starts its own agents and has no nodes, so another machine is never connected.
            (NativeRoutes::Standalone(_), RunMode::Standalone) => Arc::new(HubNodes {
                db: Arc::clone(pool),
                registry: Default::default(),
                timing: Default::default(),
            }),
            _ => {
                tracing::warn!(
                    stage = "activate",
                    reason = "run_mode",
                    "Native spawn host unavailable"
                );
                return;
            }
        };
        let Some(worker) = context.extension::<WorkerOps>() else {
            tracing::warn!(
                stage = "activate",
                reason = "worker",
                "Native spawn host unavailable"
            );
            return;
        };
        let Some(database_url) = &bootstrap.database_url else {
            tracing::warn!(
                stage = "activate",
                reason = "hub_database",
                "Native spawn host unavailable"
            );
            return;
        };
        let Some(machine) = gobby_core::machine::read_machine_id_from_home(home)
            .ok()
            .and_then(|id| id.parse().ok())
        else {
            tracing::warn!(
                stage = "activate",
                reason = "machine_identity",
                "Native spawn host unavailable"
            );
            return;
        };
        let config_home = home.to_owned();
        let Ok(Ok(installation)) =
            tokio::task::spawn_blocking(move || verify_srt_installation(&config_home)).await
        else {
            tracing::warn!(
                stage = "activate",
                reason = "sandbox",
                "Native spawn host unavailable"
            );
            return;
        };
        let front_door_url = format!("http://127.0.0.1:{}", bootstrap.daemon_port);
        let Some(user_home) = std::env::var_os("HOME").map(PathBuf::from) else {
            tracing::warn!(
                stage = "activate",
                reason = "user_home",
                "Native spawn host unavailable"
            );
            return;
        };
        let context_for_launch = LaunchContext {
            installation,
            front_door_url,
            home: user_home,
            path_env: std::env::var("PATH").unwrap_or_default(),
            ambient: std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
            cache_env: Default::default(),
            daemon_port: bootstrap.daemon_port,
            websocket_port: bootstrap.websocket_port,
            platform: match std::env::consts::OS {
                "macos" => "darwin",
                system => system,
            }
            .to_owned(),
        };
        let hub = GtermRunHost::new(Arc::clone(pool), home.to_owned(), machine);
        let terminals = RunTerminals::new(Arc::clone(pool), Arc::new(hub), Arc::new(System));
        let io = HostIo {
            worker,
            native: context.extension(),
            nodes,
            machine,
            home: home.to_owned(),
            pool: Arc::clone(pool),
            launch: context_for_launch,
            terminals,
            credentials: managed_credentials_for_home(
                Arc::clone(pool),
                database_url.clone(),
                machine,
                home,
            )
            .with_sql_timeout(gobby_runtime::spawn_grant::SPAWN_GRANT_SQL_TIMEOUT),
            bootstrap_path: self.bootstrap_path.clone(),
            config: context.subscribe_config(),
            ai: context.extension::<Arc<AiState>>().as_deref().cloned(),
            fence,
            capabilities: context.extension::<CapabilityCoordinator>(),
            write_route: context.extension(),
        };
        if let Ok(host) = SpawnHost::new(
            Arc::clone(pool),
            machine,
            Arc::new(io),
            Duration::from_secs(5),
        ) {
            let completion = context
                .extension::<Arc<dyn CompletionDelivery>>()
                .as_deref()
                .cloned();
            let occupancy = context.extension::<SpawnOccupancy>();
            let host = Arc::new(
                host.with_completion(completion)
                    .with_occupancy(occupancy)
                    .with_launch_attention(context.extension()),
            );
            host.start_retirement_sweep();
            self.slot.send_replace(Some(host));
        } else {
            tracing::warn!(
                stage = "activate",
                reason = "write_fence",
                "Native spawn host unavailable"
            );
        }
    }

    pub(crate) async fn stop(&self) {
        if let Some(host) = self.slot.send_replace(None) {
            host.shutdown().await;
        }
    }
}

struct HostIo {
    worker: Arc<WorkerOps>,
    native: Option<Arc<NativeLaunches>>,
    nodes: Arc<HubNodes>,
    machine: Uuid,
    home: PathBuf,
    pool: Arc<Pool>,
    launch: LaunchContext,
    terminals: Arc<RunTerminals>,
    credentials: ManagedCredentials,
    bootstrap_path: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    ai: Option<Arc<AiState>>,
    fence: WriteFence,
    capabilities: Option<Arc<CapabilityCoordinator>>,
    write_route: Option<TerminalRouteSlot>,
}

fn credential_authority_roots(home: &Path, bound_bootstrap: &Path) -> io::Result<Vec<String>> {
    let bound = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(bound_bootstrap)?;
    if !bound.metadata()?.is_file() {
        return Err(io::Error::other("the bound bootstrap is not a file"));
    }
    let bound_dir = bound_bootstrap
        .parent()
        .ok_or_else(|| io::Error::other("the bound bootstrap has no directory"))?;
    let mut roots = vec![
        home.join("bootstrap.yaml"),
        home.join(".secret_kek"),
        home.join("grants"),
        home.join("tools").join("srt"),
        home.join("session-credentials"),
        bound_bootstrap.to_owned(),
    ];
    for dir in [home, bound_dir] {
        roots.extend([
            break_glass::path(dir),
            break_glass::staging_path(dir),
            capability_signing_key_path(dir),
            dir.join(".capability_signing_key-staging"),
        ]);
    }
    if let Some(operator) = operator_bootstrap_path()? {
        if let Some(dir) = operator.parent() {
            roots.extend([break_glass::path(dir), break_glass::staging_path(dir)]);
        }
        roots.push(operator);
    }
    roots
        .into_iter()
        .map(|root| {
            root.into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("a credential authority path is not UTF-8"))
        })
        .collect()
}

/// The spawning session's own native pane, as Python's `spawner_theme_source` finds it.
async fn spawner_pane(pool: &Pool, spawner: Uuid) -> anyhow::Result<Option<ThemeSource>> {
    let session = pool
        .get()
        .await?
        .query_opt(
            "SELECT project_id, session_type, terminal_context FROM sessions WHERE id = $1",
            &[&spawner],
        )
        .await?;
    let Some(session) = session else {
        return Ok(None);
    };
    let terminal = terminal_for_session(
        pool,
        &spawner.to_string(),
        session.try_get(0)?,
        session.try_get(1)?,
        session.try_get::<_, Option<Value>>(2)?.as_ref(),
        true,
    )
    .await?;
    Ok(terminal.as_ref().and_then(ThemeSource::of))
}

async fn compensate_spawn(
    pool: &Arc<Pool>,
    credentials: &ManagedCredentials,
    machine: Uuid,
    run: Uuid,
    clean_isolation: bool,
) -> bool {
    let Ok(generations) = credentials.outstanding_agent_generations(run).await else {
        return false;
    };
    for generation in generations {
        if !credentials
            .revoke(run, Some(generation), "native_spawn_failed")
            .await
            .is_ok_and(|revoke| revoke.completed)
        {
            return false;
        }
    }
    !clean_isolation || isolation::compensate(pool, machine, run).await.is_ok()
}

/// Whether unfinished runs of `machine` use a local model: `count_active_local_agents`
/// (agents/local_model.py). An unreadable answer counts as yes, so no model is taken away.
async fn local_model_in_use(pool: &Pool, machine: Uuid) -> bool {
    let Ok(client) = pool.get().await else {
        return true;
    };
    client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM agent_runs
             WHERE machine_id = $1 AND is_local AND status IN ('queued', 'running', 'pending'))",
            &[&machine],
        )
        .await
        .map_or(true, |row| row.get(0))
}

impl SpawnIo for HostIo {
    fn sandbox_settings(&self) -> Option<Arc<Map<String, Value>>> {
        Some(Arc::clone(&self.config.borrow().active_values))
    }

    fn local_endpoint<'a>(
        &'a self,
        machine: Uuid,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<Option<SpawnEndpoint>, &'static str>> {
        Box::pin(async move {
            let Some(ai) = &self.ai else {
                let selector = model.trim().starts_with("endpoint:");
                return if selector { Err(UNKNOWN) } else { Ok(None) };
            };
            let busy = Box::pin(local_model_in_use(&self.pool, self.machine));
            let elsewhere = machine != self.machine;
            let Some(launch) = prepare_launch(ai, provider, model, elsewhere, busy).await? else {
                return Ok(None);
            };
            let mut observed = None;
            if let (Some(route), Some(service)) = (&launch.route, ai.local_context()) {
                service.refresh(route.clone()).await;
                observed = service.get_observation(route).await;
            }
            let local_context = launch.stored_route().map(|route| (route, json!(observed)));
            Ok(Some(SpawnEndpoint {
                launch,
                local_context,
            }))
        })
    }

    fn secret<'a>(&'a self, name: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let store = SecretStore::new(Arc::clone(&self.pool), self.home.clone());
            store.secret(name).await.ok().flatten()
        })
    }

    fn node_connected(&self, machine: Uuid) -> bool {
        self.nodes.registry.is_connected(machine)
    }

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        deadline: Instant,
    ) -> BoxFut<'a, LaunchReceipt> {
        Box::pin(async move {
            let native = match (self.native.as_deref(), &launch.route) {
                (Some(native), LaunchRoute::Hub(request)) => {
                    let pane = async {
                        spawner_pane(&self.pool, request.parent_session_id.parse()?).await
                    };
                    let Ok(Ok(theme_from)) = timeout_at(deadline, pane).await else {
                        tracing::warn!(stage = "spawner_pane", "Native launch not dispatched");
                        return LaunchReceipt {
                            identity: launch.identity,
                            outcome: LaunchOutcome::NotDispatched,
                        };
                    };
                    let ambient = &self.launch.ambient;
                    Some((
                        native,
                        Surroundings {
                            ambient,
                            theme_from,
                        },
                    ))
                }
                _ => None,
            };
            let worker = self.worker.under_lease(&self.pool).current();
            route_launch(
                native,
                worker.as_ref(),
                &self.nodes.registry,
                self.machine,
                launch,
                deadline,
            )
            .await
        })
    }

    fn prepare_hub<'a>(
        &'a self,
        payload: &'a SpawnPayload,
        cwd: &'a str,
    ) -> BoxFut<'a, Result<LaunchPlan, LaunchFailure>> {
        let plan = async move {
            let (cwd, branch) =
                isolation::prepare(&self.pool, &self.home, self.machine, payload, cwd)
                    .await
                    .map_err(unprepared)?;
            if branch.is_some() {
                let hooks_dir = self.home.join("hooks");
                let claude_json = self.launch.home.join(".claude.json");
                let uv = find_on_path(&self.launch.path_env, "uv");
                let repair = RepairEnv {
                    home: &self.home,
                    hooks_dir: &hooks_dir,
                    claude_json: &claude_json,
                    uv: uv.as_deref(),
                    seed_timeout: SEED_TIMEOUT,
                };
                repair::repair(
                    Path::new(&payload.source_root),
                    &cwd,
                    &payload.provider,
                    &repair,
                )
                .await
                .map_err(unprepared)?;
            }
            let run = payload.run_id.parse::<Uuid>().map_err(unprepared)?;
            let child = payload.session_id.parse::<Uuid>().map_err(unprepared)?;
            let project = payload.project_id.parse::<Uuid>().map_err(unprepared)?;
            let runtime = issue_spawn_grant(
                &self.pool,
                &self.credentials,
                SpawnGrantRequest {
                    fence: &self.fence,
                    home: &self.home,
                    user_home: &self.launch.home,
                    workspace: utf8(&cwd)?,
                    machine: self.machine,
                    project,
                    child,
                    run,
                },
            )
            .await;
            let Ok(runtime) = runtime else {
                tracing::warn!(run_id = %run, stage = "credential_grant", "Agent launch credential unavailable");
                return Err(unprepared("the launch credential is unavailable"));
            };
            let (home, mut context, mut payload) =
                (self.home.clone(), self.launch.clone(), payload.clone());
            dispatch::add_isolation_context(
                &mut payload.prompt,
                payload.workspace.mode,
                branch.as_deref(),
                utf8(&cwd)?,
                &payload.source_root,
            );
            context.cache_env.insert(
                code_index::BOOTSTRAP.to_owned(),
                utf8(&runtime.grant_path)?.to_owned(),
            );
            context
                .cache_env
                .insert(code_index::MACHINE_ID.to_owned(), self.machine.to_string());
            if let Some(warning) = code_index::warning(&home, &context, &payload, &cwd).await {
                payload.prompt = append_warning(
                    &self.pool,
                    self.machine,
                    run,
                    code_index::warning_body(&payload, warning),
                )
                .await
                .map_err(unprepared)?
                .ok_or_else(|| unprepared("the run has no child session on this machine"))?;
            }
            let prompt_path = super::launch_prompt_source(&payload)
                .and_then(|_| runtime.grant_path.parent())
                .map(|root| root.join("assets/prompt.md"));
            let (plan, socket_root) = tokio::task::spawn_blocking(move || {
                let (argv, mut env, socket_root) =
                    prepare(&home, &context, &payload.run_id, &payload, &cwd)?;
                env.extend(runtime.env);
                let plan = LaunchPlan {
                    argv,
                    env,
                    cwd: utf8(&cwd)?.to_owned(),
                    prompt_path,
                };
                Ok::<_, LaunchFailure>((plan, socket_root))
            })
            .await
            .map_err(unprepared)??;
            record_socket_root(&self.pool, child, socket_root.as_deref())
                .await
                .ok_or_else(|| unprepared("the run's socket root was not recorded"))?;
            Ok(plan)
        };
        Box::pin(plan)
    }

    fn compensate(&self, run: Uuid, clean_isolation: bool) -> BoxFut<'_, bool> {
        Box::pin(compensate_spawn(
            &self.pool,
            &self.credentials,
            self.machine,
            run,
            clean_isolation,
        ))
    }

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool> {
        Box::pin(async move {
            let port = self.terminals.terminal(run, terminal.terminal_id);
            matches!(
                port.stop(Some(&terminal), Duration::from_secs(10)).await,
                Ok(Held::Attempt(StopOutcome::Confirmed))
            )
        })
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        Box::pin(async move {
            let home = self.home.clone();
            let bound = self.bootstrap_path.clone();
            tokio::task::spawn_blocking(move || credential_authority_roots(&home, &bound))
                .await
                .ok()
                .and_then(Result::ok)
        })
    }

    fn recollect_capabilities<'a>(&'a self, provider: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match &self.capabilities {
                Some(capabilities) => capabilities.refresh_provider(provider).await,
                None => false,
            }
        })
    }

    fn build_root<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<String>> {
        let home = self.home.clone();
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                crate::agent_effects::cargo_target::build_root(&home, &pool)
                    .ok()?
                    .into_os_string()
                    .into_string()
                    .ok()
            })
            .await
            .ok()
            .flatten()
        })
    }

    fn health(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, TerminalHealth> {
        Box::pin(async move {
            let row = self
                .pool
                .read_snapshot(async |tx| repository::get(tx, terminal).await)
                .await;
            let Ok(Some(row)) = row else {
                return TerminalHealth::Uncertain;
            };
            if row.agent_run_id != Some(run) || row.machine_id != self.machine {
                return TerminalHealth::Uncertain;
            }
            let port = self.terminals.terminal(run, terminal);
            let bound = TerminalIncarnation::from(&row);
            match port.present(Some(&bound)).await {
                Ok(Held::Attempt(true)) => TerminalHealth::Live,
                Ok(Held::Attempt(false)) => {
                    let snapshot = match port.capture(Some(&bound)).await {
                        Ok(Held::Attempt(snapshot)) => snapshot.map(|capture| capture.text),
                        _ => None,
                    };
                    TerminalHealth::Dead { snapshot }
                }
                _ => TerminalHealth::Uncertain,
            }
        })
    }

    fn prompt_route(&self) -> Result<PromptRoute, NoPromptRoute> {
        let slot = self
            .write_route
            .as_ref()
            .ok_or(NoPromptRoute::Unpublished)?;
        let slot = slot.read().unwrap_or_else(PoisonError::into_inner);
        let route = slot.as_ref().ok_or(NoPromptRoute::Unpublished)?;
        let fence = route.capture_fence().ok_or(NoPromptRoute::Retired)?;
        Ok(PromptRoute {
            coordinator: Arc::clone(route.coordinator()),
            fence: Some(fence),
        })
    }

    fn pane_text(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, Option<String>> {
        Box::pin(async move {
            let row = self
                .pool
                .read_snapshot(async |tx| repository::get(tx, terminal).await)
                .await
                .ok()??;
            if row.agent_run_id != Some(run) || row.machine_id != self.machine {
                return None;
            }
            let port = self.terminals.terminal(run, terminal);
            // A resumed session shows the composer mark in its older output too.
            match port.capture_tail(&row, PANE_LINES).await {
                Ok(Held::Attempt(capture)) => capture.map(|capture| capture.text),
                _ => None,
            }
        })
    }
}

fn unprepared(error: impl std::fmt::Display) -> LaunchFailure {
    LaunchFailure::new(ExitReason::PrepareFailed, format!("{error:#}"))
}

fn utf8(path: &Path) -> Result<&str, LaunchFailure> {
    path.to_str()
        .ok_or_else(|| unprepared("a launch path is not valid UTF-8"))
}

/// `record_run_socket_root`: the child session carries the socket root this launch was granted.
/// A launch without one withdraws an earlier root. `None` when the write fails, so the launch
/// is refused.
async fn record_socket_root(pool: &Pool, child: Uuid, root: Option<&str>) -> Option<()> {
    gobby_sessions::variables::set_srt_run_socket_root(pool, child, root)
        .await
        .inspect_err(|error| {
            tracing::warn!(session_id = %child, %error, "Run socket root not recorded; launch refused");
        })
        .ok()
}

#[cfg(test)]
mod tests;
