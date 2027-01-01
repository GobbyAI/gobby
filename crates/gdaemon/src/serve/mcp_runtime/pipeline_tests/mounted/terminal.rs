use std::io;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_agents::runs::store::active_children;
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::group::{GroupSystem, Signal};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::ExecutionStore;
use gobby_pipelines::executor::{PipelineSessions, RegisterSession};
use gobby_sessions::hook_rows::{HookRegistration, HookRows, RegistrationParent};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use gobby_terminals::repository::{self, Backend, Ownership, State, Terminal};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DEPLOYMENT, Fixture, PipelineRuntime, with_hook_database_on_prepared};
use crate::pipeline_host::NativePipelineSessions;
use crate::run_terminal::{RunHost, RunHostControl, RunTerminals};

const HOST_EPOCH: &str = "pipeline-terminal-fixture";
const BIRTH: f64 = 1_700_000_000.0;

#[derive(Default)]
struct HostState {
    live: Vec<Value>,
    stops: Vec<String>,
}

#[derive(Clone, Default)]
struct Host(Arc<Mutex<HostState>>);

impl RunHost for Host {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        let control: Box<dyn RunHostControl> = Box::new(self.clone());
        Box::pin(async move { Ok(control) })
    }

    fn pid(&self) -> Option<u32> {
        Some(50_001)
    }
}

impl RunHostControl for Host {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        let state = self.0.lock().unwrap();
        let inventory = Inventory {
            epoch: HOST_EPOCH.into(),
            seq: u64::try_from(state.stops.len()).unwrap(),
            terminals: state.live.clone(),
        };
        Box::pin(async move { Ok(inventory) })
    }

    fn snapshot<'a>(
        &'a mut self,
        _: &'a str,
        mode: &'a str,
        _: usize,
        _: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            Ok(Snapshot {
                mode: mode.into(),
                ..Snapshot::default()
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        slot: &'a str,
        _: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        let mut state = self.0.lock().unwrap();
        state.stops.push(slot.to_owned());
        state.live.retain(|entry| entry["host_terminal_id"] != slot);
        Box::pin(async { Ok(true) })
    }
}

struct Groups;

impl GroupSystem for Groups {
    fn start_time(&self, _: u32) -> Option<f64> {
        None
    }

    fn killpg(&self, _: u32, signal: Signal) -> io::Result<()> {
        assert!(
            matches!(signal, Signal::Probe),
            "only probe the synthetic group"
        );
        Err(io::Error::from_raw_os_error(libc::ESRCH))
    }

    fn own_lineage(&self) -> Vec<u32> {
        Vec::new()
    }
}

async fn create_agent(
    fixture: &Fixture,
    pool: &Arc<Pool>,
    execution: Uuid,
    slot: &str,
    pgid: i64,
) -> Result<Terminal> {
    let status: StatusSink = Arc::new(|_| {});
    let parent = NativePipelineSessions::new(Arc::clone(pool), status.clone(), fixture.machine)
        .register(RegisterSession {
            external_id: format!("pipeline-{execution}"),
            source: "pipeline".into(),
            project_id: fixture.project,
            parent_session_id: system_session_id(fixture.machine),
            agent_depth: 0,
        })
        .await
        .map_err(anyhow::Error::msg)?;
    let child = HookRows::new(pool, &status, None, fixture.machine)
        .register_session(HookRegistration {
            external_id: slot,
            source: "codex",
            project_id: Some(fixture.project),
            machine_id: Some(fixture.machine),
            parent: RegistrationParent::Explicit(Some(parent.id)),
            transcript_path: None,
            git_branch: None,
            project_path: None,
            terminal_context: None,
            workflow_name: None,
            agent_depth: 1,
            sandbox_enabled: None,
        })
        .await?
        .context("register the fixture child session")?;
    let run = Uuid::new_v4();
    let terminal_id = Uuid::new_v4();
    let now = Utc::now();
    let terminal = Terminal {
        id: terminal_id,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: Some(format!("spawn-{terminal_id}")),
        machine_id: fixture.machine,
        project_id: fixture.project,
        session_id: Some(child),
        agent_run_id: Some(run),
        locator: Some(json!({"host_terminal_id": slot})),
        locator_key: Some(format!("native:{HOST_EPOCH}:{slot}")),
        title: None,
        host_epoch: Some(HOST_EPOCH.into()),
        rows: None,
        cols: None,
        attempt_generation: 0,
        attempt_started_at: now,
        process: Some(json!({"pgid": pgid, "start_time": BIRTH})),
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    };
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO agent_runs
                (id, parent_session_id, child_session_id, machine_id, provider, prompt, status)
             VALUES ($1, $2, $3, $4, 'codex', 'terminal fixture', 'running')",
            &[&run, &parent.id, &child, &fixture.machine],
        )
        .await?;
        repository::insert(tx, &terminal).await?;
        tx.execute(
            "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
            &[&terminal_id, &run],
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    })
    .await?;
    let children = pool
        .read_snapshot(async |tx| active_children(tx, parent.id).await)
        .await?;
    assert_eq!(children, vec![(run, fixture.machine)]);
    let saved = pool
        .transaction(None, async |tx| repository::get(tx, terminal_id).await)
        .await?
        .context("read the fixture terminal through the repository")?;
    assert_eq!(saved.agent_run_id, Some(run));
    assert_eq!(saved.session_id, Some(child));
    assert_eq!(saved.state, State::Live);
    Ok(saved)
}

fn entry(terminal: &Terminal, slot: &str) -> Value {
    let process = terminal.process.as_ref().unwrap();
    json!({
        "host_terminal_id": slot,
        "terminal_id": terminal.id,
        "spawn_key": terminal.spawn_key,
        "pgid": process["pgid"],
        "start_time": process["start_time"],
        "commit_state": "committed",
    })
}

#[test]
fn mounted_pipeline_stops_each_run_at_its_own_terminal() -> Result<()> {
    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let executions = ExecutionStore::new(Arc::clone(&pool), Some(fixture.project));
            let first = fixture.create_running(&executions).await?;
            let second = fixture.create_running(&executions).await?;
            let one = create_agent(&fixture, &pool, first, "first-slot", 50_002).await?;
            let two = create_agent(&fixture, &pool, second, "second-slot", 50_003).await?;
            let host = Host::default();
            host.0.lock().unwrap().live =
                vec![entry(&one, "first-slot"), entry(&two, "second-slot")];
            let terminals =
                RunTerminals::new(Arc::clone(&pool), Arc::new(host.clone()), Arc::new(Groups));
            let (context, stop) = fixture
                .start_with(&pool, |extensions| extensions.insert_shared(terminals))
                .await?;
            let result = async {
                let runtime = context
                    .extension::<PipelineRuntime>()
                    .context("serve startup must publish the native pipeline runtime")?;
                let reply = runtime.control.cancel(first, None).await?;
                assert_eq!(reply["success"], true);
                assert!(reply.get("agents_not_killed").is_none());
                assert_eq!(host.0.lock().unwrap().stops, ["first-slot"]);
                let second_terminal = pool
                    .transaction(None, async |tx| repository::get(tx, two.id).await)
                    .await?
                    .context("second terminal after cancelling the first execution")?;
                assert_eq!(second_terminal.state, State::Live);
                let reply = runtime.control.cancel(second, None).await?;
                assert_eq!(reply["success"], true);
                assert!(reply.get("agents_not_killed").is_none());
                assert_eq!(host.0.lock().unwrap().stops, ["first-slot", "second-slot"]);
                Ok(())
            }
            .await;
            stop.stop().await;
            result
        },
    )
}

#[test]
fn mounted_pipeline_retries_unfinished_cancellation_cleanup() -> Result<()> {
    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let executions = ExecutionStore::new(Arc::clone(&pool), Some(fixture.project));
            let execution = fixture.create_running(&executions).await?;
            let terminal = create_agent(&fixture, &pool, execution, "retry-slot", 50_002).await?;
            let run = terminal.agent_run_id.context("fixture child run")?;
            let host = Host::default();
            host.0.lock().unwrap().live = vec![entry(&terminal, "retry-slot")];
            let terminals =
                RunTerminals::new(Arc::clone(&pool), Arc::new(host.clone()), Arc::new(Groups));
            let (context, stop) = fixture
                .start_with(&pool, |extensions| extensions.insert_shared(terminals))
                .await?;
            let result = async {
                let runtime = context
                    .extension::<PipelineRuntime>()
                    .context("serve startup must publish the native pipeline runtime")?;
                pool.transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE agent_runs SET terminal_id = NULL WHERE id = $1",
                        &[&run],
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await?;
                let first = runtime.control.cancel(execution, None).await?;
                assert_eq!(first["status"], "cancelled", "{first}");
                assert_eq!(first["agents_not_killed"], json!([run.to_string()]));
                assert!(host.0.lock().unwrap().stops.is_empty());

                pool.transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
                        &[&terminal.id, &run],
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await?;
                let retry = runtime.control.cancel(execution, None).await?;
                assert_eq!(retry["success"], true, "{retry}");
                assert!(retry.get("agents_not_killed").is_none(), "{retry}");
                assert_eq!(host.0.lock().unwrap().stops, ["retry-slot"]);
                Ok(())
            }
            .await;
            stop.stop().await;
            result
        },
    )
}

#[derive(Default)]
struct PausedOwner {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl gobby_pipelines::runs::MachineOwner for PausedOwner {
    fn require_owned(&self, _: Uuid) -> BoxFut<'_, Result<(), &'static str>> {
        Box::pin(async {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        })
    }
}

#[test]
fn mounted_pipeline_stop_quiesces_then_drains_under_the_lease() -> Result<()> {
    use std::cell::Cell;
    use std::time::Duration;

    use gobby_pipelines::executions::ExecutionStatus;
    use tokio::sync::{oneshot, watch};

    use crate::lease::{ActiveDaemonLease, LeaseMode, LeaseState, NamedLock};
    use crate::lifecycle::backend::{BackendConfig, BackendSupervisor, SupervisorExit};
    use crate::lifecycle::pid_file::{Role, claim_pid_file};
    use crate::lifecycle::worker_handshake::RunnerMode;

    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            let home = fixture.home.path();
            let pid = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?
                .context("fixture PID claim")?;
            let lease = ActiveDaemonLease::new(
                Arc::clone(&pool),
                &fixture.machine.to_string(),
                DEPLOYMENT,
                LeaseMode::Standalone,
            )?;
            let mut lease_state = lease.subscribe();
            let lease = Arc::new(NamedLock::new(lease));
            let mut supervisor = BackendSupervisor::with_runner(
                Some(Arc::clone(&lease)),
                pid,
                BackendConfig::from_command_json(home, None)?,
                RunnerMode::Rust,
            )
            .without_child();
            let (lifetime, fence) = {
                let mut guard = lease.lock_as("pipeline stop fixture acquire").await;
                supervisor.configure_epoch_retirement(&mut guard);
                let lifetime = guard
                    .begin_lifetime(None)
                    .await?
                    .context("fixture lease acquisition")?;
                let fence = guard.write_fence().context("fixture writer fence")?;
                (lifetime, fence)
            };
            pool.rebind_fence(fence);
            let executions = ExecutionStore::new(Arc::clone(&pool), Some(fixture.project));
            let execution = fixture.create_running(&executions).await?;
            let (context, delivery) = fixture.start(&pool).await?;
            let result = async {
                let runtime = context
                    .extension::<PipelineRuntime>()
                    .context("mounted pipeline runtime")?;
                let control = &runtime.control;
                supervisor.bind_pipeline(Arc::clone(control));
                let (shut, shutdown) = watch::channel(false);
                let (ready, started) = oneshot::channel();
                let owner = PausedOwner::default();
                let cancelled = Cell::new(false);
                let serving = async {
                    let exit = supervisor
                        .run_admitting(shutdown, async |fence| {
                            anyhow::ensure!(fence.is_some(), "owner has its lease fence");
                            ready.send(()).expect("fixture waits for admission");
                            Ok(())
                        })
                        .await?;
                    anyhow::ensure!(
                        cancelled.get(),
                        "the supervisor released before the pending mutation"
                    );
                    assert_eq!(exit, SupervisorExit::Stopped);
                    Ok::<_, anyhow::Error>(())
                };
                let cancel = async {
                    started.await?;
                    let reply = control.cancel(execution, Some(&owner)).await?;
                    assert_eq!(reply["status"], "cancelled", "{reply}");
                    cancelled.set(true);
                    Ok::<_, anyhow::Error>(())
                };
                let operator = async {
                    owner.entered.notified().await;
                    shut.send_replace(true);
                    let refused = loop {
                        let reply = control.cancel(Uuid::nil(), None).await?;
                        if reply["error"] == "Pipeline runtime is shutting down" {
                            break reply;
                        }
                        tokio::task::yield_now().await;
                    };
                    assert_eq!(refused["success"], false);
                    assert_eq!(*lease_state.borrow_and_update(), LeaseState::Active);
                    owner.release.notify_one();
                    Ok::<_, anyhow::Error>(())
                };
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::try_join!(serving, cancel, operator)
                })
                .await??;
                assert_eq!(*lease_state.borrow(), LeaseState::Standby);
                lifetime.lose();
                assert_eq!(
                    executions
                        .get_execution(execution)
                        .await?
                        .context("cancelled execution")?
                        .status,
                    ExecutionStatus::Cancelled
                );
                Ok(())
            }
            .await;
            delivery.stop().await;
            result
        },
    )
}
