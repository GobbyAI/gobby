//! What the daemon releases after the unhealthy-run sweep ended a run (#27538). The rows run
//! the periodic step itself, so they also prove that the step reaches the cleanup.

use std::process::{Child, Command, Stdio};
use std::time::SystemTime;

use chrono::{TimeDelta, Utc};
use gobby_agents::attention::{AttentionStore, AttentionTransition};
use gobby_agents::runs::completion::{CompletionHandoff, CompletionRefusal};
use gobby_agents::runs::restart::park_run_in;
use gobby_agents::unhealthy::SweepPass;
use gobby_core::deployment::terminal_fence_key;
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::periodic::NativeStop;
use gobby_core::process_identity::table;
use gobby_tasks::write::dispatch_mutex::{DispatchLease, acquire_dispatch_lease_in};
use tokio::sync::watch;

use super::*;
use crate::periodic::NativeStep;
use crate::periodic::natives::NativeContext;
use crate::periodic::unhealthy_agents::step;
use crate::run_cleanup::{self, RunCleanup};

mod parked;
mod startup;

pub(super) const OTHER_RUN: &str = "5e5d0000-0000-4000-8000-0000000000b1";
const OTHER_TASK: &str = "5e5d0000-0000-4000-8000-0000000000b2";

/// A delivery that is closed, as while the daemon stops.
struct Closed;

impl CompletionDelivery for Closed {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async { Err(CompletionRefusal::AdmissionClosed) })
    }
}

/// The daemon's own extensions for the sweep, over `delivery`. Its boot lies ahead, so the
/// runners a row starts count as an earlier daemon's.
pub(super) fn installed(handles: LaneHandles, delivery: Arc<dyn CompletionDelivery>) -> Extensions {
    installed_since(
        handles,
        delivery,
        SystemTime::now() + Duration::from_secs(60),
    )
}

/// [`installed`] for a daemon that started at `boot`.
fn installed_since(
    handles: LaneHandles,
    delivery: Arc<dyn CompletionDelivery>,
    boot: SystemTime,
) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(handles);
    extensions.insert::<Arc<dyn CompletionDelivery>>(delivery);
    unhealthy_ports::install(&mut extensions);
    run_cleanup::install_since(&mut extensions, boot);
    extensions
}

/// Builds one of the daemon's periodic steps over `extensions`, as its slot does.
pub(super) fn build(
    fixture: &Fixture,
    extensions: Extensions,
    construct: impl Fn(&NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>>,
) -> anyhow::Result<Arc<dyn NativeStep>> {
    build_with(fixture, extensions, ConfigEpoch::unpublished(), construct)
}

/// `build` under the settings of `config`.
pub(super) fn build_with(
    fixture: &Fixture,
    extensions: Extensions,
    config: ConfigEpoch,
    construct: impl Fn(&NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>>,
) -> anyhow::Result<Arc<dyn NativeStep>> {
    let home = &fixture.homes.home;
    std::fs::write(home.join("machine_id"), HUB)?;
    let (config_publisher, config) = config_channel(config);
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home: home.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let fence = WriteFence::new(FENCE, 1);
    Ok(construct(&NativeContext {
        database_url: "postgresql://unused",
        home,
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    })?)
}

/// Runs the daemon's periodic step once and answers how many runs it ended.
async fn run_step(
    fixture: &Fixture,
    delivery: Arc<dyn CompletionDelivery>,
) -> anyhow::Result<Option<u64>> {
    let extensions = installed(handles(Arc::clone(&fixture.pool), &fixture.homes), delivery);
    let step = build(fixture, extensions, step)?;
    let (_stop, stopped) = watch::channel(false);
    let outcome = step.run(NativeStop(stopped)).await;
    anyhow::ensure!(outcome.ok, "the step failed: {:?}", outcome.error);
    Ok(outcome.count)
}

/// A run whose timeout has passed, and another run that is still within its own. Neither has a
/// terminal, so the sweep needs no host. Each holds its dispatch lease, its spawn lease, a step
/// instance and an attention entry.
pub(super) async fn seed_runs(fixture: &Fixture) -> anyhow::Result<()> {
    fixture.seed_run().await?;
    fixture.seed_steps().await?;
    fixture.seed_task(json!([])).await?;
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET started_at = now() - interval '5 minutes',
                 timeout_seconds = 60
             WHERE id = '{RUN}';
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, started_at, timeout_seconds)
             VALUES ('{OTHER_RUN}', '{HUB}', '{SESSION}', '{OTHER}', 'fixture', '', 'running',
                 now(), 3600);
             UPDATE sessions SET agent_run_id = '{OTHER_RUN}', agent_depth = 1
             WHERE id = '{OTHER}';
             UPDATE agent_runs SET resume_metadata_json =
                 jsonb_build_object('spawn_lease_run_id', id::text)
             WHERE id IN ('{RUN}', '{OTHER_RUN}');
             INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
             VALUES ('{OTHER_TASK}', '{PROJECT}', 'Other fixture', 8, '[]', 'fixture')"
        ))
        .await?;
    let attention = handles(Arc::clone(&fixture.pool), &fixture.homes).attention;
    for (run, session, task) in [(RUN, SESSION, TASK), (OTHER_RUN, OTHER, OTHER_TASK)] {
        fixture
            .pool
            .fenced_transaction(None, async |tx| {
                let lease = DispatchLease {
                    task_id: uuid(task),
                    holder: run,
                    action_kind: "spawn",
                    run_id: uuid(run),
                    now: Utc::now(),
                    ttl: TimeDelta::hours(1),
                };
                let taken = acquire_dispatch_lease_in(tx, &lease).await?;
                anyhow::ensure!(taken.is_ok(), "the dispatch lease is free");
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        block(&attention, run, session).await?;
    }
    anyhow::ensure!(held(fixture, RUN).await? == everything("running", RUN));
    anyhow::ensure!(held(fixture, OTHER_RUN).await? == everything("running", OTHER_RUN));
    Ok(())
}

/// Raises the attention entry of `run`, as a pending prompt does.
async fn block(attention: &AttentionStore, run: &str, session: &str) -> anyhow::Result<()> {
    let blocked = attention
        .transition(AttentionTransition {
            entry_id: &format!("run:{run}"),
            run_id: Some(run),
            session_id: Some(session),
            state: Some("blocked"),
            reason: Some("prompt"),
            kind: Some("actionable"),
            fingerprint: Some("fixture-prompt"),
            ..AttentionTransition::default()
        })
        .await
        .map_err(|error| anyhow::anyhow!("attention fixture: {error:?}"))?;
    anyhow::ensure!(blocked.applied, "the attention entry is blocked");
    Ok(())
}

/// What `run` still holds.
pub(super) async fn held(fixture: &Fixture, run: &str) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_build_object(
                 'status', r.status,
                 'dispatch_leases',
                     (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = r.id),
                 'steps', (SELECT count(*) FROM agent_step_instances
                           WHERE session_id = r.child_session_id),
                 'spawn_lease', r.resume_metadata_json -> 'spawn_lease_run_id',
                 'attention', (SELECT state FROM attention_states
                               WHERE entry_id = 'run:' || r.id::text))
             FROM agent_runs r WHERE r.id = $1",
            run,
        )
        .await
}

pub(super) fn everything(status: &str, run: &str) -> Value {
    json!({"status": status, "dispatch_leases": 1, "steps": 1, "spawn_lease": run,
           "attention": "blocked"})
}

pub(super) fn nothing(status: &str) -> Value {
    json!({"status": status, "dispatch_leases": 0, "steps": 0, "spawn_lease": null,
           "attention": null})
}

/// The hand-off is what tells the waiters and what retires the run's credentials
/// (`completion_delivery.rs`).
#[test]
fn a_timed_out_run_is_handed_off_once_and_releases_what_it_held() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let deliveries = Arc::new(Deliveries::default());

        assert_eq!(run_step(&fixture, deliveries.clone()).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, nothing("timeout"));
        assert_eq!(deliveries.runs(), [uuid(RUN)]);
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN),
            "another run keeps everything"
        );

        assert_eq!(run_step(&fixture, deliveries.clone()).await?, Some(0));
        assert_eq!(
            deliveries.runs(),
            [uuid(RUN)],
            "a later pass repeats nothing"
        );
        Ok(())
    })
}

#[test]
fn a_refused_hand_off_does_not_keep_the_releases_back() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;

        assert_eq!(run_step(&fixture, Arc::new(Closed)).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, nothing("timeout"));
        Ok(())
    })
}

#[test]
fn an_ended_runs_sandbox_is_reaped_and_its_retained_log_recorded() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let roots = fixture.homes.home.join("run/sandbox");
        let (ended, other) = (roots.join(RUN), roots.join(OTHER_RUN));
        for root in [&ended, &other] {
            std::fs::create_dir_all(root.join("logs"))?;
            std::fs::write(root.join("logs/violations.jsonl"), "{\"fixture\":1}\n")?;
        }

        assert_eq!(
            run_step(&fixture, Arc::new(Deliveries::default())).await?,
            Some(1)
        );

        assert!(!ended.exists(), "the ended run's root is gone");
        assert!(other.exists(), "a running run's root stays");
        let record = fixture
            .json(
                "SELECT jsonb_path_query_first(to_jsonb(r), '$.**.retained_violation_path')
                 FROM agent_runs r WHERE id = $1",
                RUN,
            )
            .await?;
        let kept = record.as_str().context("the retained log's path")?;
        assert_eq!(std::fs::read_to_string(kept)?, "{\"fixture\":1}\n");
        Ok(())
    })
}

/// A run parked for a daemon stop resumes later, so only its attention entry goes. Parking
/// itself already gave up both leases.
#[test]
fn a_run_parked_for_a_daemon_stop_keeps_what_it_resumes_with() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        fixture.seed_pane().await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET terminal_id = '{PANE}' WHERE id = '{RUN}'"
            ))
            .await?;
        let sink: StatusSink = Arc::new(|_| {});
        let parked = fixture
            .pool
            .fenced_transaction(None, async |tx| {
                park_run_in(tx, uuid(HUB), uuid(RUN), uuid(PANE), &sink).await
            })
            .await
            .map_err(|error| anyhow::anyhow!("park fixture: {error:?}"))?;
        anyhow::ensure!(parked, "the run is parked");
        let mut expected = held(&fixture, RUN).await?;
        anyhow::ensure!(expected["steps"] == 1 && expected["attention"] == "blocked");
        expected["attention"] = Value::Null;
        let deliveries = Arc::new(Deliveries::default());
        let extensions = installed(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            deliveries.clone(),
        );
        let cleanup = extensions.get::<RunCleanup>().context("the cleanup")?;

        cleanup
            .clean(&SweepPass {
                ended: vec![uuid(RUN)],
                ..SweepPass::default()
            })
            .await;

        assert_eq!(held(&fixture, RUN).await?, expected);
        assert!(deliveries.runs().is_empty());
        Ok(())
    })
}

/// The session-end completion hands off and releases the run it settles, so the cleanup adds
/// only what that path leaves: the attention entry.
#[cfg(unix)]
#[test]
fn a_run_its_session_end_completed_is_not_handed_off_again() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_end_with_claim(&fixture).await?;
        // AGY has Stop without SessionEnd, so its completed turn makes the sweep complete it.
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET provider = 'agy' WHERE id = '{RUN}';
                 INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                 VALUES ('session:{SESSION}', '{SESSION}', 'session:{SESSION}',
                     '{{\"turn_lifecycle\":{{\"generation\":1,\"turn_state\":\"closed\",
                         \"disposition\":\"completed\"}}}}'::jsonb)"
            ))
            .await?;
        // The completion's decision asks the worker which terminal spawns are in doubt.
        with_spawn_worker(&fixture, async |handles| {
            block(&handles.attention, RUN, SESSION).await?;
            let deliveries = Arc::new(Deliveries::default());
            let extensions = installed(handles, deliveries.clone());
            let host = extensions.get::<SweepHost>().context("the sweep's host")?;
            let cleanup = extensions.get::<RunCleanup>().context("the cleanup")?;
            let sessions = host.sessions.clone();
            let panes = SweepPanes {
                host: Some(host),
                presence: Presence::Absent,
                probes: AtomicUsize::new(0),
            };
            let pass = UnhealthySweep::default()
                .pass(&Sweep {
                    pool: &fixture.pool,
                    sessions,
                    machine_id: uuid(HUB),
                    ports: &panes,
                    processes: &SystemProcesses,
                    held_terminals: &[],
                    checked_terminals: &[uuid(PANE)],
                })
                .await
                .map_err(|error| anyhow::anyhow!("the sweep: {error:?}"))?;
            assert_eq!(pass.ended, [uuid(RUN)]);
            assert_eq!(
                deliveries.runs(),
                [uuid(RUN)],
                "the session end hands it off"
            );

            cleanup.clean(&pass).await;

            assert_eq!(deliveries.runs(), [uuid(RUN)]);
            assert_eq!(held(&fixture, RUN).await?["attention"], Value::Null);
            Ok(())
        })
        .await?;
        Ok(())
    })
}

/// A process whose arguments name `run` as an SRT runner does. It waits on its open stdin.
struct Runner(Child);

impl Runner {
    fn spawn(home: &Path, run: &str) -> anyhow::Result<Self> {
        let settings = home
            .join("run/sandbox")
            .join(run)
            .join("assets/settings.json");
        // On macOS `/bin/sh` starts another shell in its place, and its arguments cannot be
        // read during that exec.
        Ok(Self(
            Command::new("/bin/bash")
                .args(["-c", "read _; exit 0", "runner.mjs"])
                .arg(settings)
                .stdin(Stdio::piped())
                .spawn()?,
        ))
    }

    /// A runner that only SIGKILL ends. It creates `terminated` when it is sent SIGTERM, and
    /// is returned once it would do so.
    async fn ignoring_terminate(home: &Path, run: &str, terminated: &Path) -> anyhow::Result<Self> {
        let settings = home
            .join("run/sandbox")
            .join(run)
            .join("assets/settings.json");
        let ready = home.join("ready");
        let script = "trap ': > \"$2\"' TERM; : > \"$3\"; while :; do sleep 1 & wait; done";
        let runner = Self(
            Command::new("/bin/sh")
                .args(["-c", script, "runner.mjs"])
                .args([settings.as_path(), terminated, ready.as_path()])
                .spawn()?,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        Ok(runner)
    }

    /// What the reap itself waits on. The runner stays unreaped until `drop`, so its pid is
    /// still its own; `try_wait` can lag behind the end the reap already saw.
    fn running(&self) -> bool {
        table::is_alive(self.0.id())
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runners a daemon crash left behind belong to no active run. The step reaps them on its
/// first pass and keeps the runners of runs that are still active.
#[test]
fn the_first_pass_reaps_runners_without_an_active_run() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let home = &fixture.homes.home;
        let orphan = Runner::spawn(home, ORIGINAL_RUN)?;
        let active = Runner::spawn(home, OTHER_RUN)?;

        run_step(&fixture, Arc::new(Deliveries::default())).await?;

        assert!(!orphan.running(), "the orphan is gone");
        assert!(active.running(), "an active run's runner stays");
        Ok(())
    })
}

/// Whether a successor's gate would get the deployment fence now.
async fn successor_admitted(fixture: &Fixture) -> anyhow::Result<bool> {
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT pg_try_advisory_xact_lock($1)",
            &[&terminal_fence_key(FENCE)],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// A deployment that was replaced signals no runner. The refused attempt is not counted as
/// the one reap, so the next one still reaps.
#[test]
fn a_replaced_deployment_reaps_no_runner() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let orphan = Runner::spawn(&fixture.homes.home, ORIGINAL_RUN)?;
        let extensions = installed(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            Arc::new(Deliveries::default()),
        );
        let cleanup = extensions.get::<RunCleanup>().context("the cleanup")?;
        let machine_id = HUB.parse()?;

        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await?;
        cleanup.reap_orphans(machine_id).await;
        assert!(orphan.running(), "a replaced deployment signals nothing");

        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 1")
            .await?;
        cleanup.reap_orphans(machine_id).await;
        assert!(!orphan.running(), "the attempt was repeated");
        Ok(())
    })
}

/// The reap holds the deployment fence from its read of the active runs until the last
/// signal, so a successor waits for it. That holds when the step that began it is cancelled.
#[test]
fn a_successor_waits_until_the_reap_has_ended() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let home = &fixture.homes.home;
        let terminated = home.join("terminated");
        let orphan = Runner::ignoring_terminate(home, ORIGINAL_RUN, &terminated).await?;
        assert!(successor_admitted(&fixture).await?, "nothing holds it yet");

        {
            let mut step = Box::pin(run_step(&fixture, Arc::new(Deliveries::default())));
            while !terminated.exists() {
                tokio::select! {
                    outcome = &mut step => {
                        anyhow::bail!("the step ended before the reap: {outcome:?}")
                    }
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
            assert!(!successor_admitted(&fixture).await?, "the reap holds it");
        }
        assert!(
            !successor_admitted(&fixture).await?,
            "a cancelled step leaves the reap its fence"
        );
        assert!(orphan.running(), "the reap was still waiting");

        tokio::time::timeout(Duration::from_secs(10), async {
            while !successor_admitted(&fixture).await? {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        assert!(!orphan.running(), "the fence outlived the last signal");
        Ok(())
    })
}
