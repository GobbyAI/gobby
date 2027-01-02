//! Bootstrap and admission for the owned daemon listeners.

mod task_tools;

#[cfg(unix)]
use super::fd_limit::{NOFILE_TARGET, raise_nofile_limit};
use super::{
    ListenerShared, ServeExit, ServingConsumer, ServingRegistration, TARGET, admin_ports, ai,
    backend_table, bind, browser_testing_for,
    doors::{bind_listeners, serve_doors, shutdown_signal, signal_stop},
    ending, entry, hook_door, load_enabled_bootstrap,
    mcp_runtime::McpBindHost,
    native_reload, native_templates,
    owned::{Doors, Owner, serve_owned},
    publish_start_outcome,
    routed::{RoutedActivation, routed_backend_command},
    with_memory_tools,
};
use crate::front_door::{
    FrontDoor,
    admission::{agent::HubAgentAuthority, cookie::SessionCookieVerifier},
    auth::{AuthState, KeyResolver, PostgresKeyResolver},
    compare::CompareLog,
    internal_call::InternalCaller,
    registry::{activation_plan, selected_backend},
    routes::terminal_route_latch,
    tls,
};
use crate::lifecycle::{
    pid_file::{InheritedClaimInput, adopt_inherited_claim},
    recovery::{RECOVERY_ORDER, driver::RecoveryDriver},
    worker_handshake::RunnerMode,
};
use crate::mcp::{
    self, caller_sessions::HubCallerSessions, in_process::cron::CronTools, intercept::NativeTools,
    preflight::WorkerHandle, routing::ToolKey, surface::GatewayMount,
};
use crate::nodes::NativeRoutes;
use crate::startup::{
    StartForm,
    hub::PgHubConnector,
    readiness::{ReadinessProbes, StoredConfigReader},
    sequence::{BeforeBind, NativeContentSteps, PgHubStep},
};
use crate::websocket::{broker::BroadcastBrokerPublisher, transport::NativeWs};
use anyhow::{Context, Result};
use gobby_core::{
    bootstrap::{RouteBackend, RunMode, backend_ports, runtime_bootstrap_path},
    recovery_step::{RecoveryProgress, RecoveryRegistry},
};
use gobby_runtime::{active_credentials::ActiveCredentials, secrets::SecretStore};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// The native owner can be enabled once every bundled kind, including skills, is ready.
const NATIVE_BUNDLED_CONTENT: bool = false;
const NATIVE_LANDED_IMPORT: bool = false;
const NATIVE_EXTERNAL_MCP: bool = true;

#[derive(Clone, Copy)]
pub(super) struct TemplateFixture {
    pub published: fn() -> Result<()>,
    pub imported: Option<fn() -> Result<()>>,
}

/// How often the configuration poller reads the active configuration.
const CONFIG_POLL: Duration = Duration::from_secs(5);

pub(super) enum ServeFixture {
    #[cfg(unix)]
    PublishTemplates(TemplateFixture),
    /// Pool policy for the isolated harness and optional leg-free socket coverage.
    NativeExternalMcp {
        config: crate::mcp_client::PoolConfig,
        leg_free_ws: bool,
    },
    #[cfg(all(unix, feature = "memory-recovery-fixture"))]
    MemoryRecords,
    #[cfg(all(unix, feature = "memory-recovery-fixture"))]
    ObserveMemoryContext(fn(gobby_core::family::FamilyContext)),
}

#[cfg(all(unix, feature = "memory-recovery-fixture"))]
fn memory_recovery_fixture_owners() -> Vec<crate::lifecycle::ownership::OwnerRow> {
    use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerRow};
    use gobby_core::recovery_step::RecoverySlot;

    OWNER_TABLE
        .iter()
        .map(|row| OwnerRow {
            keys: row.keys,
            family: row.family,
            cut: if row
                .keys
                .contains(&OwnerKey::Recovery(RecoverySlot::MemoryDreamReconcile))
            {
                |_| true
            } else {
                row.cut
            },
        })
        .collect()
}

/// The serve body. `inherited` is the handoff tuple `main` captured; it is adopted before any
/// startup effect, and a refusal ends the start before anything is written. `native_tools`
/// are compiled Native.
pub(super) fn run_adopting<P, F>(
    form: StartForm,
    runner: RunnerMode,
    mount: GatewayMount,
    native_tools: &[ToolKey],
    probes: F,
    inherited: Option<InheritedClaimInput>,
    fixture: Option<ServeFixture>,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    #[cfg(windows)]
    anyhow::ensure!(
        form == StartForm::NoWorker,
        "worker startup is unsupported on Windows"
    );
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::RngCore;
    crate::startup::progress::shared();
    let home = gobby_core::gobby_home().context("cannot resolve the Gobby home directory")?;
    // The signing key, admission and sandbox policy use the same absolute state directory.
    let home = std::path::absolute(home).context("cannot make the Gobby home absolute")?;
    let home = home.as_path();
    let path = std::path::absolute(runtime_bootstrap_path(home))
        .context("cannot make the bootstrap path absolute")?;
    let pid_file = home.join("gobby.pid");
    let adopted = adopt_inherited_claim(&pid_file, inherited)?;
    let bootstrap = load_enabled_bootstrap(&path)?;
    #[cfg(unix)]
    if adopted.is_none() {
        super::service_recovery::recover_before_service_start(&pid_file)?;
    }
    #[cfg(unix)]
    match raise_nofile_limit(NOFILE_TARGET) {
        Ok((before, after)) => {
            tracing::warn!(target: TARGET, "gdaemon serve: fd soft limit {before} -> {after}");
        }
        Err(error) => tracing::warn!(
            target: TARGET,
            "gdaemon serve: warning: could not raise the fd soft limit: {error}"
        ),
    }
    let diagnostics = crate::startup::diagnostics::StartupDiagnostics::default();
    let native = if bootstrap.mode == RunMode::Node {
        None
    } else {
        let machine_id = gobby_core::machine::read_machine_id_from_home(home);
        let task_tools = task_tools::Selection::new(native_tools, machine_id.as_deref())?;
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let secret = URL_SAFE_NO_PAD.encode(secret);
        // One pool serves key resolution, the lease, the hub node routes and the families.
        let pool = bootstrap
            .database_url
            .as_deref()
            .map(|url| diagnostics.build_serve_pool(url).map(Arc::new))
            .transpose()?;
        let resolver = pool
            .clone()
            .map(|pool| Arc::new(PostgresKeyResolver::new(pool)) as Arc<dyn KeyResolver>);
        let auth = Arc::new(AuthState::new(secret.clone(), resolver, path.clone())?);
        let ports = backend_ports(bootstrap.daemon_port, bootstrap.websocket_port)?;
        let terminals = terminal_route_latch(&bootstrap.front_door.routes)?;
        Some((secret, auth, ports, pool, terminals, machine_id, task_tools))
    };
    let tls = tls::load(&bootstrap.front_door.tls, &bootstrap.bind_host)?;
    if let Some(loaded) = &tls {
        for name in &loaded.missing_sans {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: front_door.tls.sans entry {name} is missing from the existing certificate; \
                 remove both certificate files and restart to regenerate (nodes must log in again)"
            );
        }
        crate::logging::raw_stderr(&format!("front door certificate {}", loaded.fingerprint));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the tokio runtime")?;
    let mut stop_control = None;
    let result = runtime.block_on(async {
        let Some((secret, auth, (backend_http, _), pool, terminals, machine_id, task_tools)) =
            native
        else {
            let Some((node, claim)) =
                crate::state::NodeServices::prepare_claimed(&bootstrap, &path, home, adopted)?
            else {
                return Ok(ServeExit::Exit);
            };
            // A node has no configuration epoch and no backend worker: compiled defaults,
            // and gdaemon rotates its own files.
            crate::logging::activate(crate::logging::LogSettings::for_home(home), None)?;
            #[cfg(unix)]
            let terminal_host = match gobby_core::machine::read_machine_id_from_home(home) {
                Ok(machine_id) => {
                    use crate::nodes::agents::host::{NodeEpochAuthority, node_host_options};
                    let host = gobby_terminals::host::HostSupervisor::new(
                        node_host_options(home, machine_id),
                        Arc::new(NodeEpochAuthority { agents: node.agents.clone() }),
                    );
                    if let Err(error) = host.start().await {
                        tracing::warn!(
                            target: TARGET,
                            "gdaemon node terminal host unavailable (supervisor will retry): {error}"
                        );
                    }
                    Some(host)
                }
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        "gdaemon node terminal host identity unavailable: {error}"
                    );
                    None
                }
            };
            crate::nodes::hooks::drain::boot_release(&node.hook_ledger).await?;
            crate::nodes::agents::workspace::retry_removals(&node.agents).await?;
            let mut heartbeat = crate::heartbeat::HeartbeatHost::new();
            crate::nodes::hooks::drain::register_jobs(&mut heartbeat, node.clone())?;
            crate::nodes::agents::reports::register_jobs(&mut heartbeat, node.clone())?;
            let (host, tls_mode) = (&bootstrap.bind_host, bootstrap.front_door.tls.mode);
            let http = bind_listeners(host, bootstrap.daemon_port, tls_mode).await?;
            let ws = bind_listeners(host, bootstrap.websocket_port, tls_mode).await?;
            let doors = http
                .into_iter()
                .map(|listener| (listener, FrontDoor::node(node.clone(), false)))
                .chain(
                    ws.into_iter()
                        .map(|listener| (listener, FrontDoor::node(node.clone(), true))),
                )
                .collect();
            let channel = tokio::spawn(crate::nodes::channel::run_client(
                node.clone(),
                crate::nodes::channel::ChannelTiming::default(),
            ));
            let reporter = tokio::spawn(crate::nodes::agents::reports::report_loop(node.clone()));
            #[cfg(unix)]
            let exit_watch = {
                let agents = node.agents.clone();
                tokio::spawn(async move {
                    crate::nodes::agents::launch::watch_exits(&agents).await
                })
            };
            let result = serve_doors(
                doors,
                tls.map(|loaded| loaded.config),
                heartbeat,
                shutdown_signal(RunnerMode::Python),
            )
            .await;
            channel.abort();
            let _ = channel.await;
            reporter.abort();
            let _ = reporter.await;
            #[cfg(unix)]
            {
                exit_watch.abort();
                let _ = exit_watch.await;
            }
            // Stop supervision only; live terminal processes survive a daemon restart.
            #[cfg(unix)]
            drop(terminal_host);
            drop(claim);
            return result.map(|()| ServeExit::Exit);
        };
        let native_external_mcp = runner == RunnerMode::Rust
            && mount == GatewayMount::Native
            && (NATIVE_EXTERNAL_MCP || matches!(&fixture, Some(ServeFixture::NativeExternalMcp { .. })));
        let Some((state, mut supervisor)) = crate::state::RuntimeState::prepare_claimed(
            &bootstrap,
            home,
            &secret,
            pool.clone(),
            runner,
            native_external_mcp,
            adopted,
        )?
        else {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: runtime singleton claim unavailable \
                 (another owner or live service reservation): {}",
                home.join("gobby.pid").display()
            );
            return Ok(ServeExit::Exit);
        };
        let (writer, admission) = crate::state::worker_admission(form, runner).unzip();
        let recovery = (runner == RunnerMode::Rust)
            .then(|| (RecoveryRegistry::default(), RecoveryProgress::new()));
        let pool = pool.context("backend requires database_url")?;
        let database_url = bootstrap
            .database_url
            .clone()
            .context("backend requires database_url")?;
        let broker = crate::websocket::broker::BroadcastBroker::default();
        #[cfg(unix)]
        let broker = match machine_id.as_ref().ok().and_then(|id| id.parse().ok()) {
            Some(machine) => broker.with_pane_refs(crate::workspace_effects::pane_refs::start(
                Arc::clone(&pool),
                home.to_owned(),
                machine,
            )),
            None => broker,
        };
        let hub = PgHubStep {
            connector: Arc::new(
                PgHubConnector::new(database_url).with_startup_diagnostics(diagnostics.clone()),
            ),
            home: home.to_owned(),
            bootstrap_path: path.clone(),
            runtime_role: PgHubStep::RUNTIME_ROLE,
        };
        let secrets = SecretStore::new(Arc::clone(&pool), home.to_owned());
        let reader = StoredConfigReader::new(Arc::clone(&pool), secrets)
            .with_startup_diagnostics(diagnostics.clone());
        let probes = probes(Arc::clone(&pool));
        let native_routes = if bootstrap.mode == RunMode::Hub {
            NativeRoutes::Hub(Arc::new(crate::nodes::HubNodes {
                db: Arc::clone(&pool),
                registry: Default::default(),
                timing: Default::default(),
            }))
        } else {
            NativeRoutes::Standalone(Some(Arc::clone(&pool)))
        };
        let mut extensions = InternalCaller::extensions(
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
            Arc::clone(&auth),
            form,
        );
        if let Some(admission) = &admission {
            extensions.insert(admission.clone());
        }
        extensions.insert(crate::periodic::owners::PeriodicHealth::default());
        extensions.insert(gobby_sessions::activity_pulse::ActivityPulse::default());
        if let NativeRoutes::Hub(nodes) = &native_routes {
            extensions.insert_shared(Arc::clone(nodes));
        }
        extensions.insert(Arc::new(crate::agent_effects::AgentEffects::new(
            home.to_owned(),
            match &native_routes {
                NativeRoutes::Hub(nodes) => Some(Arc::clone(nodes)),
                _ => None,
            },
            Arc::clone(&pool),
        )) as Arc<dyn gobby_agents::effects::MachineEffects>);
        extensions.insert(ActiveCredentials::new(Arc::clone(&pool), home));
        extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
        #[cfg(unix)]
        crate::agent_spawn::production::Binding::install(&mut extensions, &path);
        crate::agent_spawn_http::install(&mut extensions);
        #[cfg(unix)]
        let composer_release = if terminals.mode() == gobby_terminals::family::SupervisorMode::Owner {
            let gate = crate::terminal_tools::target_gate::NativeTargetGate::new(
                Arc::clone(&pool),
                Arc::clone(&state.terminal_route),
            );
            gate.set_home(home.to_owned());
            let release = gate.release_port();
            extensions.insert_shared(gate);
            extensions.insert(crate::wake_host::NativeComposerLedger::default());
            extensions.insert(crate::front_door::health::GtermHealthPort::default());
            Some(release)
        } else {
            (form == StartForm::Worker && runner == RunnerMode::Rust).then(|| {
                crate::front_door::sessions::composer_worker(supervisor.worker_ops(), Arc::clone(&pool))
            })
        };
        #[cfg(not(unix))]
        let composer_release = None;
        if let Some(port) = composer_release.clone() {
            extensions.insert(port);
        }
        extensions.insert(mcp::registry_hook::TemplatesHome(home.to_owned()));
        let workflow_reload = machine_id.as_ref().ok().and_then(|id| id.parse().ok()).map(|id| {
            native_reload::WorkflowReload::new(Arc::clone(&pool), home.to_owned(), id)
        });
        if let Some(reload) = &workflow_reload {
            extensions.insert(reload.clone());
        }
        extensions.insert(gobby_terminals::ws::TerminalHandle::default());
        extensions.insert_shared(Arc::clone(&state.terminal_route));
        // The hook door's composer owners read the mode this start admitted.
        extensions.insert(terminals.clone());
        super::bm25_startup::install(&mut extensions, &bootstrap);
        extensions.insert(broker.clone());
        extensions.insert(native_reload::pipeline_definitions(
            Arc::clone(&pool),
            broker.clone(),
        ));
        crate::workspace_effects::composition::WorkspaceRoutes::default().install_reads(
            &mut extensions,
            Arc::clone(&pool),
            home,
            supervisor.worker_ops(),
            broker.clone(),
        );
        // One selection decides the Memory routes, its tools and its recovery.
        let bind_memory = selected_backend(&gobby_memory::MEMORY, &bootstrap.front_door.routes)
            == RouteBackend::Native;
        #[cfg(all(unix, feature = "memory-recovery-fixture"))]
        let bind_memory = bind_memory && !matches!(fixture, Some(ServeFixture::MemoryRecords));
        if bind_memory {
            let memory = Box::leak(Box::new(gobby_memory::MemoryFamily::serve_records(true)));
            extensions.insert(mcp::registry_hook::ServeMemory(memory));
        }
        let target = SocketAddr::from(([127, 0, 0, 1], backend_http));
        let policy_http = InternalCaller::for_backend(target, Arc::clone(&auth), form);
        let policy_worker = || WorkerHandle::new(supervisor.exchange_watch())
            .with_policy_http(policy_http.clone());
        let policy = hook_door::gateway(
            &bootstrap.front_door.routes,
            mcp::serve_policy(policy_worker()),
            &mut extensions,
        );
        let worker_ops = supervisor.worker_ops();
        // Before the registry, whose management tools take the gateway's backend as they are built.
        if native_external_mcp {
            let policy = policy.as_ref().context("native external MCP requires a gateway policy")?;
            let config = match &fixture {
                Some(ServeFixture::NativeExternalMcp { config, .. }) => config.clone(),
                _ => crate::mcp_client::PoolConfig::default(),
            };
            extensions.insert(
                mcp::external::ExternalBackend::new(Arc::clone(&pool), home, config, Arc::clone(policy))
                    .with_worker_inventory(worker_ops.clone()),
            );
        }
        extensions.insert(worker_ops.clone());
        let publisher: Arc<dyn gobby_core::family::FramePublisher> =
            Arc::new(BroadcastBrokerPublisher::new(broker.clone()));
        // Before the landing tools, which refresh the index through the same trigger.
        super::code_index_edit::install_for_native(
            &mut extensions,
            bootstrap.mode,
            crate::front_door::registry::FAMILIES,
            &bootstrap.front_door.routes,
        );
        let (task_writes, close_and_landing) = task_tools.fragments(
            &pool,
            &bootstrap.front_door.routes,
            &mut extensions,
            &publisher,
            &worker_ops,
        )?;
        use mcp::registry_hook::pipeline_executions::{NativeKeys, StartupDefinitions};
        if bootstrap.front_door.routes.get(crate::pipeline_host::recovery::FAMILY)
            == Some(&RouteBackend::Native)
        {
            extensions.insert(StartupDefinitions::load(&pool).await?);
        }
        if activation_plan(&[&gobby_cron::family::CRON], &bootstrap.front_door.routes)
            .iter()
            .any(|entry| entry.backend == RouteBackend::Native)
        {
            extensions.insert(CronTools);
        }
        extensions.insert(gobby_sessions::transcript_service::TranscriptHost::new(
            Arc::clone(&pool),
            home.to_owned(),
        ));
        let mut deps = mcp::registry_hook::ServeDeps {
            pool: Arc::clone(&pool),
            services: &mut extensions,
            composer_release,
            #[cfg(unix)]
            worker_ops,
        };
        let registry = mcp::registry_hook::registry_with_broker(
            &mut deps,
            broker.clone(),
            task_writes,
            close_and_landing,
        )?;
        let reader = reader
            .with_native_gateway(
                extensions.get::<crate::front_door::hook_runtime::gateway_slot::GatewaySlot>(),
            )
            .with_queue_capacity(supervisor.queue_capacity());
        let mut selected = with_memory_tools(native_tools, bind_memory);
        if let Some(keys) = extensions.get::<NativeKeys>() {
            selected.extend(keys.0.iter().cloned());
        }
        selected.extend(
            registry
                .tools(CronTools::SERVER)
                .map(|tool| ToolKey::new(CronTools::SERVER, tool.name())),
        );
        let table = backend_table(&registry, &selected, policy)?;
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
        )
        .with_machine(machine_id.as_deref().ok().map(str::to_owned))
        .with_leases(mcp::runtime::shared_hub_leases(Arc::clone(&pool)))
        .with_post_dispatch(Arc::new(
            mcp::completion::Completion::new(policy_worker(), Arc::clone(&pool)).with_native_after(
                extensions.get::<crate::front_door::hook_runtime::gateway_slot::GatewaySlot>(),
            ),
        ))
        .with_proxy(mcp::serve_proxy(
            policy_worker(),
            mcp::serve_compat_client(target, Arc::clone(&auth), form),
        ));
        let tools = mcp::runtime::attach_external(tools, &mut extensions);
        extensions.insert(tools);
        // The native communications owner must publish its status listener before this point.
        let status_listener = extensions
            .get::<gobby_sessions::mutate::StatusSink>()
            .map(|sink| Arc::clone(&*sink));
        extensions.insert(crate::front_door::sessions::with_status_listener(
            crate::front_door::sessions::status_worker(supervisor.exchange_watch()),
            status_listener,
        ));
        if let Some(machine) = machine_id.as_ref().ok().and_then(|id| id.parse().ok()) {
            extensions.insert(crate::front_door::sessions::read_services(
                &pool,
                machine,
                Arc::new(gobby_chat::resume_read::ChatResumeReader::new(None)),
            ));
        }
        extensions.insert(McpBindHost(bootstrap.bind_host.clone(), mount));
        extensions.insert(gobby_core::bootstrap::DaemonPort(bootstrap.daemon_port));
        extensions.insert(mcp::StatusPorts {
            http: bootstrap.daemon_port,
            websocket: bootstrap.websocket_port,
        });
        extensions.insert(diagnostics.clone());
        extensions.insert(crate::native_pools::ActiveLeasePool::default());
        extensions.insert(crate::cron_runtime::operator_service(path.clone()));
        let cron_owner = Arc::new(std::sync::OnceLock::new());
        if let Some((registry, progress)) = &recovery {
            extensions.insert(registry.clone());
            extensions.insert(progress.clone());
            crate::checkout_recovery::install(&mut extensions, registry)
                .map_err(|refused| anyhow::anyhow!("worktree delete recovery: {refused:?}"))?;
        }
        let delivery = recovery.as_ref().filter(|_| writer.is_some()).map(|(_, progress)| {
            extensions.insert(RecoveryDriver::cron_manual_service(Arc::clone(&cron_owner)));
            let url = bootstrap.database_url.as_deref();
            let ports = crate::completion_delivery::hub_ports(&pool, home, url);
            let (ops, progress) = (supervisor.worker_ops(), progress.clone());
            crate::completion_delivery::serve_completion(&mut extensions, ops, ports, progress)
        });
        // The admin lifecycle claim is live only when the families see Rust mode here.
        extensions.insert(runner);
        let bin =
            gobby_core::installed_set::native_bin_dir().unwrap_or_else(|| home.join("bin"));
        let (wired, ports) = admin_ports::wire(
            supervisor,
            form,
            runner,
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
            admin_ports::Dirs { home, bin },
            &pool,
        );
        supervisor = wired;
        let leg_free_ws = matches!(
            &fixture,
            Some(ServeFixture::NativeExternalMcp { leg_free_ws: true, .. })
        );
        let template_fixture = match fixture {
            #[cfg(unix)]
            Some(ServeFixture::PublishTemplates(template_fixture)) => Some(template_fixture),
            _ => None,
        };
        let native_templates = NATIVE_BUNDLED_CONTENT || template_fixture.is_some();
        let fixture_imported = template_fixture.as_ref().and_then(|fixture| fixture.imported);
        let landed_import = if runner == RunnerMode::Rust
            && (NATIVE_LANDED_IMPORT || fixture_imported.is_some())
        {
            anyhow::ensure!(
                native_templates,
                "Native landed startup import requires native bundled publication"
            );
            Some(workflow_reload.context("Native landed startup import requires a machine ID")?)
        } else {
            None
        };
        if runner == RunnerMode::Rust && native_templates {
            match form {
                StartForm::Worker => {
                    supervisor = supervisor
                        .with_native_templates(native_templates::worker_template_publisher(&pool));
                    if let Some(importer) = landed_import {
                        supervisor = supervisor.with_native_landed_import(
                            native_templates::worker_landed_importer(importer),
                        );
                    }
                }
                StartForm::NoWorker => {
                    extensions.insert(native_templates::no_worker_template_publisher(
                        &pool,
                        home,
                        template_fixture.map(|fixture| fixture.published),
                        landed_import,
                        fixture_imported,
                    ));
                }
            }
        }
        if let Some(ports) = ports {
            extensions.insert(ports);
        }
        // The hub answers node admission for the Projects family, which reads the authority
        // when it starts and the hub's machine from the home. Without a readable hub machine id
        // the family refuses a node's question as admission unavailable.
        if let Err(error) = &machine_id {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: node admission is unavailable: {error}"
            );
        }
        // One value decides class B for the node admission authority and every listener's front
        // door, so the two cannot name different owners.
        let browser_testing =
            browser_testing_for(form, Arc::new(HubAgentAuthority::new(Arc::clone(&pool))));
        crate::nodes::admission_api::install(
            &mut extensions,
            crate::nodes::admission_api::HubNodeAdmission::new(
                auth.key_resolver(),
                Arc::clone(&pool),
                browser_testing.clone(),
            ),
        );
        // The explicit Tasks family uses the notifier for assignment-producing claims.
        crate::agent_tools::install_assignment_notifier(
            &mut extensions,
            &pool,
            machine_id.as_deref().ok(),
            #[cfg(unix)]
            supervisor.worker_ops(),
        );
        let epoch_source = ai::install_for_routes(
            &mut extensions,
            &pool,
            home,
            machine_id.as_deref().ok(),
            &bootstrap.front_door.routes,
        )?;
        extensions.insert(Arc::clone(&epoch_source));
        if form == StartForm::NoWorker {
            extensions.insert(crate::active_config::Workerless::new(Arc::clone(&epoch_source)));
        }
        if let Some(backend) = extensions.get::<mcp::external::ExternalBackend>()
            && let Some(model) = extensions.get::<gobby_ai::llm::TextGenerationService>()
        {
            backend.bind_description_model(model);
        }
        let families = ai::bind_routes(
            &mut extensions,
            &pool,
            home,
            machine_id.as_deref().ok(),
            &bootstrap,
            mount,
        )?;
        #[cfg(all(unix, feature = "memory-recovery-fixture"))]
        let families = if matches!(fixture, Some(ServeFixture::MemoryRecords)) {
            let mut families = families.to_vec();
            let memory = families
                .iter_mut()
                .find(|family| family.name() == "memory")
                .context("memory fixture requires a memory family slot")?;
            *memory = Box::leak(Box::new(gobby_memory::MemoryFamily::record_fixture()));
            Box::leak(families.into_boxed_slice())
        } else {
            families
        };
        #[cfg(unix)]
        if writer.is_some() {
            use gobby_codeindex::jobs::nightly::production::{HANDLER, NightlyCron, Summary};
            use gobby_cron::executor::ActionResult;
            use gobby_cron::model::RunStatus;
            use gobby_cron::scheduler::RunOutcome;

            if let (Some(database_url), Ok(machine)) = (&bootstrap.database_url, &machine_id) {
                let nightly = Arc::new(NightlyCron::new(
                    Arc::clone(&pool),
                    home.to_owned(),
                    database_url.clone(),
                    machine.clone(),
                ));
                let mut handlers = crate::cron_runtime::NativeCronHandlers::default();
                handlers.register(HANDLER, move |claim, _, stop| {
                    let nightly = Arc::clone(&nightly);
                    async move {
                        let (status, output) = match nightly.run(&claim.run.id, stop).await {
                            Ok(Summary::Completed(output)) => (RunStatus::Completed, output),
                            Ok(Summary::Skipped(output)) => (RunStatus::Skipped, output.to_owned()),
                            Err(error) => return RunOutcome::Failed(error),
                        };
                        RunOutcome::Action(ActionResult {
                            status,
                            output: Some(output),
                            error: None,
                        })
                    }
                })?;
                // Native cron uses this binding only when Memory HTTP is also native.
                if let Some(memory) = extensions.get::<mcp::registry_hook::ServeMemory>()
                    && memory.0.serves_native_http()
                {
                    crate::cron_runtime::memory_dream::register(&mut handlers, memory.0)?;
                }
                extensions.insert(handlers);
            }
            let activation = crate::front_door::registry::activation_plan(
                families,
                &bootstrap.front_door.routes,
            );
            crate::cron_runtime::install_output_files(&mut extensions, home, &activation);
        }
        super::speech::install_for_native(
            &mut extensions,
            families,
            &bootstrap.front_door.routes,
            home,
        )?;
        let outcome = crate::startup::sequence::before_bind(
            form,
            BeforeBind {
                hub: &hub,
                config: &reader,
                probes: &probes,
                content: &NativeContentSteps(Vec::new()),
                prepare: crate::family_start::PrepareInputs {
                    serve_pool: Some(Arc::clone(&pool)),
                    home: home.to_owned(),
                    routes: bootstrap.front_door.routes.clone(),
                    publisher,
                    backend: Some(state.backend.clone()),
                    lease: state.lease_state.clone(),
                    epoch_source: Arc::clone(&epoch_source),
                    cpu_count: std::thread::available_parallelism()
                        .map_or(1, |count| u32::try_from(count.get()).unwrap_or(u32::MAX)),
                    families: families.to_vec(),
                    extensions,
                    startup: None,
                },
                progress: crate::startup::progress::shared(),
                bootstrap_path: path.clone(),
            },
        )
        .await?;
        // A decided refusal is published before any listener serves.
        let started = publish_start_outcome(&supervisor, outcome);
        // An admitted start freezes the native recovery registrations; a refused one runs none.
        let recovery = match (recovery, &started) {
            (Some((registry, progress)), Ok(_)) => Some((registry.freeze(), progress)),
            _ => None,
        };
        let (applier, mut first_read) = match &started {
            Ok(started) => {
                broker.configure_queue(&started.ctx.subscribe_config().borrow());
                let routed = RoutedActivation {
                    settings: crate::logging::LogSettings::for_home(home),
                    backend_command: routed_backend_command(form, home)?,
                    start_warnings: started.start_warnings.clone(),
                    diagnostics,
                    config: started.ctx.subscribe_config(),
                };
                routed.start(started.config_read).await?
            }
            Err(_) => (None, None),
        };
        let compare_log = Arc::new(CompareLog::open(home).with_context(|| {
            format!(
                "cannot open the front-door compare log under {}",
                home.display()
            )
        })?);
        let mut listeners = bind(
            &bootstrap.bind_host,
            bootstrap.daemon_port,
            bootstrap.front_door.tls.mode,
            backend_http,
            false,
        )
        .await?;
        let worker_address = if native_external_mcp {
            super::doors::native_external_worker_addr(
                listeners.iter().filter_map(|door| door.listener.local_addr().ok()),
            )
        } else {
            None
        };
        supervisor.set_native_external_mcp_address(worker_address);
        listeners.extend(
            bind(
                &bootstrap.bind_host,
                bootstrap.websocket_port,
                bootstrap.front_door.tls.mode,
                backend_http,
                true,
            )
            .await?,
        );
        // A whole start's restart horizon is the instant the listeners that live hooks reach
        // were bound.
        let recovery = recovery.map(|(native, progress)| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            (
                native,
                progress,
                i64::try_from(now.as_millis()).unwrap_or(i64::MAX),
            )
        });
        // The configuration poller runs once the doors are bound.
        let poller = started.as_ref().ok().map(|started| {
            crate::family_start::spawn_config_poller(
                epoch_source,
                started.ctx.config_publisher(),
                CONFIG_POLL,
                first_read.take(),
            )
        });
        let native_ws = NativeWs::new(
            broker,
            secret.clone(),
            (form == StartForm::Worker).then(|| state.write_token.clone()),
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
        )
        .with_admission(admission.clone());
        let native_ws = match started.as_ref() {
            Ok(started) if leg_free_ws && mcp::runtime::external_owner(&started.ctx) => {
                native_ws.with_leg_free(crate::websocket::transport::Settings::from_epoch(
                    &started.ctx.config_epoch(),
                )?)
            }
            _ => native_ws,
        };
        let retire = tokio::spawn({
            let native_ws = native_ws.clone();
            let backend = state.backend.clone();
            async move { native_ws.retire_on_backend_change(backend).await }
        });
        let hook_door = started.as_ref().ok().and_then(|started| hook_door::bind(&started.ctx));
        if let Ok(started) = started.as_ref() {
            if let Some(backend) = started.ctx.extension::<mcp::external::ExternalBackend>() {
                backend.bind_config(started.ctx.subscribe_config());
            }
            #[cfg(all(unix, feature = "memory-recovery-fixture"))]
            if let Some(ServeFixture::ObserveMemoryContext(observe)) = fixture {
                observe(started.ctx.clone());
            }
            supervisor = supervisor.with_native_families(&started.ctx, &started.activation);
            #[cfg(unix)]
            if writer.is_some() {
                crate::cron_runtime::check_output_schema(&started.ctx, &started.activation).await;
            }
            #[cfg(all(unix, feature = "memory-recovery-fixture"))]
            let fixture_owners = matches!(fixture, Some(ServeFixture::MemoryRecords))
                .then(memory_recovery_fixture_owners);
            #[cfg(not(all(unix, feature = "memory-recovery-fixture")))]
            let fixture_owners: Option<Vec<crate::lifecycle::ownership::OwnerRow>> = None;
            supervisor = if let Some(rows) = fixture_owners.as_deref() {
                supervisor.with_owner_table(rows, &started.activation, &started.ctx)?
            } else {
                supervisor.with_worker_owners(&started.ctx, &started.activation)?
            };
            #[cfg(unix)]
            if writer.is_some() {
                supervisor = crate::cron_runtime::bind_production(
                    supervisor,
                    &started.ctx,
                    &started.activation,
                    machine_id.as_deref().ok(),
                    state.lease_state.clone(),
                );
            }
            if let Some(consumer) = started.ctx.extension::<ServingConsumer>() {
                let daemon_id = machine_id
                    .as_deref()
                    .ok()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok());
                if let Some(daemon_id) = daemon_id {
                    supervisor = supervisor.with_embedding_serving(
                        ServingRegistration::new(Arc::clone(&pool), consumer, daemon_id)
                            .with_memory_refill(started.ctx.clone()),
                    );
                } else {
                    tracing::warn!(target: TARGET, "embedding serving requires a UUID machine ID");
                }
            }
        }
        if let (Some((native, progress, start_horizon_ms)), Ok(started)) =
            (recovery, started.as_ref())
        {
            let driver = RecoveryDriver::new(
                RECOVERY_ORDER,
                native,
                started.activation.clone(),
                started.ctx.clone(),
                progress,
                bootstrap.mode,
                start_horizon_ms,
            );
            let driver = Arc::new(match writer {
                Some(writer) => driver.with_admission(writer),
                None => driver,
            });
            let _ = cron_owner.set(Arc::downgrade(&driver));
            supervisor = supervisor.with_recovery(driver);
        }
        #[cfg(unix)]
        if form == StartForm::Worker
            && runner == RunnerMode::Rust
            && crate::front_door::routes::terminal_host_route(&bootstrap.front_door.routes)
                == gobby_core::bootstrap::RouteBackend::Proxy
            && let Ok(started) = &started
            && started.activation.iter().any(|entry| {
                entry.backend == gobby_core::bootstrap::RouteBackend::Native
                    && entry.family.name() == gobby_terminals::FAMILY_NAME
            })
            && let Some(handle) = started.ctx.extension::<gobby_terminals::ws::TerminalHandle>()
        {
            supervisor = supervisor.with_terminal_focus(handle);
        }
        let speech = started
            .as_ref()
            .ok()
            .and_then(|started| super::speech::SpeechTask::start(&started.ctx));
        stop_control = (runner == RunnerMode::Rust).then(|| supervisor.stop_control());
        let owner = Owner {
            state,
            supervisor: match form {
                StartForm::Worker => supervisor,
                StartForm::NoWorker => supervisor.without_child(),
            },
            bootstrap: bootstrap.clone(),
            terminals,
            home: home.to_owned(),
            started,
            delivery,
        };
        let doors = Doors {
            listeners,
            routes: &bootstrap.front_door.routes,
            tls: tls.map(|loaded| loaded.config),
            auth,
            shared: ListenerShared {
                admission,
                native: native_routes,
                compare_log: Some(compare_log),
                families,
                native_ws: Some(native_ws),
                start_form: Some(form),
                agent_authority: Some(Arc::new(HubAgentAuthority::new(Arc::clone(&pool)))),
                session_cookies: Some(Arc::new(SessionCookieVerifier::new(pool))),
                credential_home: Some(Arc::from(home)),
                browser_testing,
                ..ListenerShared::default()
            },
        };
        // The applier before the poller: a gate still waiting must not see the poller's signal
        // dropped.
        let tasks = [Some(retire), applier, poller];
        let signal = signal_stop(shutdown_signal(runner), stop_control.clone());
        let served = async {
            let tasks = tasks.into_iter().flatten().collect();
            let signalled = serve_owned(owner, doors, tasks, signal).await;
            if let Some(speech) = speech {
                speech.stop().await;
            }
            hook_door::shutdown(hook_door).await;
            let signalled = signalled?;
            Ok(ServeExit::of(stop_control.as_ref(), signalled))
        };
        ending::by_teardown(stop_control.as_ref(), served).await
    });
    ending::end_runtime(runtime, stop_control.as_ref());
    ending::log_end(&result, stop_control.as_ref());
    entry::exit_on_readiness_failure(&result);
    result
}
