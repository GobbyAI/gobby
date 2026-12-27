//! Managed replays through the shutdown admission barrier.

use std::{path::Path, sync::atomic::AtomicBool};

use anyhow::Result;
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::hook_ledger::Ledger;
use gobby_core::route_family::RouteFamily;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::{Door, Replay, ReplayOutcome};
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};

use super::super::sweep::AllowEnd;
use super::*;
use crate as daemon;
use crate::front_door::FrontDoorState;
use crate::front_door::hook_execution::RulePass;
use crate::front_door::hook_runtime::policy::UnboundActivation;
use crate::lifecycle::stop::budget::TEARDOWN;
use stop_runtime::{StopRuntime, fence_open};

#[path = "../../../../../../../../tests/hook_execution/lanes/session_end/stop_runtime.rs"]
mod stop_runtime;

const WAITS: Duration = Duration::from_millis(300);

struct Service {
    activated: Notify,
    stopping: Notify,
    proceed: Notify,
    pauses: bool,
    at_stop: AtomicBool,
}

impl RouteFamily<FrontDoorState> for Service {
    fn name(&self) -> &'static str {
        "stop-join-fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn activate<'a>(
        &'a self,
        _activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        self.activated.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async move {
            self.at_stop.store(true, Ordering::SeqCst);
            self.stopping.notify_one();
            if self.pauses {
                self.proceed.notified().await;
            }
            Ok(())
        })
    }
}

struct Daemon {
    runtime: StopRuntime,
    service: &'static Service,
    lifetime: Arc<Lifetime>,
    rules: Arc<AtomicUsize>,
    shutdown: watch::Sender<bool>,
}

impl Daemon {
    async fn start(fixture: &Fixture, hold: Option<Hold>, pauses: bool) -> Result<Self> {
        let service = Box::leak(Box::new(Service {
            pauses,
            activated: Notify::new(),
            stopping: Notify::new(),
            proceed: Notify::new(),
            at_stop: AtomicBool::new(false),
        }));
        let (runtime, _, shutdown) = StopRuntime::start(
            &fixture.database_url,
            HUB,
            &fixture.pool,
            service,
            &service.activated,
            None,
        )
        .await?;
        let mut handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        handles.stop = runtime.control.clone();
        #[cfg(unix)]
        let worker = ReplayWorker::install(&mut handles)?;
        let progress = Arc::new(StartupProgress::new());
        progress.mark_recovery_ready();
        let mut extensions = terminal_proof_extensions(Presence::Absent, progress);
        let rules = Arc::new(AtomicUsize::new(0));
        extensions.insert(RulePass {
            driver: Arc::new(AllowEnd(Some(Arc::clone(&rules)))),
            tools: handles.tools.clone(),
            activation: Arc::new(UnboundActivation),
        });
        let lifetime = Lifetime::over_extensions(fixture, hold, handles, None, extensions)?;
        #[cfg(unix)]
        let lifetime = Lifetime {
            replay_worker: Some(worker),
            ..lifetime
        };
        Ok(Self {
            runtime,
            service,
            lifetime: Arc::new(lifetime),
            rules,
            shutdown,
        })
    }
}

struct Queued {
    ledger: Ledger,
    ingress: Door,
    envelope: Value,
}

impl Queued {
    async fn new(fixture: &Fixture) -> Result<Arc<Self>> {
        let queued = seed_end_with_claim(fixture).await?;
        fixture.seed_steps().await?;
        fixture
            .sql(&format!(
                "UPDATE agent_step_instances SET current_step = 'work', snapshot_json =
                     '{{\"variables\": {{}}, \"steps\": [{{\"name\": \"work\"}}]}}'
                     WHERE session_id = '{SESSION}';
                 INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
                 VALUES (gen_random_uuid(), '{PROJECT}', '{HUB}', 'fixture-worktree', '{SESSION}');
                 INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
                 VALUES ('{TASK}', now() + interval '1 hour', 'fixture-holder', '{RUN}', 'spawn')"
            ))
            .await?;
        Ok(Arc::new(Self {
            ledger: Ledger::new(inbox(fixture)),
            ingress: Door::default(),
            envelope: seed_replay_context(fixture, &queued).await?,
        }))
    }

    async fn replay(&self, lifetime: &Lifetime) -> ReplayOutcome {
        let replay = Replay {
            ledger: &self.ledger,
            envelope_id: ENVELOPE,
            envelope: &self.envelope,
            hub: uuid(HUB),
            session: Some(uuid(SESSION)),
            timeout: Duration::from_secs(5),
        };
        let replay = self.ingress.replay(replay, |delivery| {
            let door = Arc::clone(&lifetime.door);
            Box::pin(async move { door.replay(delivery).await })
        });
        #[cfg(unix)]
        let replay = lifetime.answer_spawn_checks(replay);
        replay.await
    }
}

/// Seed the ordinary terminal metadata that preparation would backfill before the end lane.
async fn seed_replay_context(fixture: &Fixture, queued: &Path) -> Result<Value> {
    let envelope: Value = serde_json::from_slice(&std::fs::read(queued)?)?;
    let input = &envelope["input_data"];
    let mut context = input["terminal_context"].clone();
    context["cwd"] = input["cwd"].clone();
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&uuid(SESSION), &context],
        )
        .await?;
    Ok(envelope)
}

type Settled = (String, bool, i64, i64);

fn whole() -> Settled {
    ("expired".to_owned(), true, 0, 0)
}

async fn settled(pool: &Pool) -> Result<Settled> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT s.status, r.completed_at IS NOT NULL,
                    (SELECT count(*) FROM worktrees WHERE agent_session_id = s.id),
                    (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = r.id)
             FROM sessions s, agent_runs r WHERE s.id = $1 AND r.id = $2",
            &[&uuid(SESSION), &uuid(RUN)],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
}

async fn rows(pool: &Pool) -> Result<Vec<String>> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(s)::text, to_jsonb(r)::text, to_jsonb(t)::text, to_jsonb(i)::text,
                    to_jsonb(a)::text, to_jsonb(w)::text, to_jsonb(m)::text
             FROM sessions s, agent_runs r, terminals t, agent_step_instances i, tasks a,
                  worktrees w, task_dispatch_mutex m
             WHERE s.id = $1 AND r.id = $2 AND t.id = $3
               AND i.session_id = s.id AND a.id = $4 AND w.agent_session_id = s.id
               AND m.run_id = r.id",
            &[&uuid(SESSION), &uuid(RUN), &uuid(PANE), &uuid(TASK)],
        )
        .await?;
    Ok((0..7).map(|index| row.get(index)).collect())
}

#[test]
fn an_end_after_the_close_writes_nothing_and_replays_whole_in_the_next_lifetime() -> Result<()> {
    run(async |fixture| {
        let queued = Queued::new(&fixture).await?;
        let before = rows(&fixture.pool).await?;
        // The service's stop is held, so the fence stays open and only the close can refuse.
        let mut daemon = Daemon::start(&fixture, None, true).await?;
        daemon.runtime.stop(Instant::now())?;
        timeout(PROMPT, daemon.service.stopping.notified()).await?;
        assert!(fence_open(&fixture.pool).await?);

        let (_, delivery) = hook_delivery(
            &fixture,
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            None,
            &daemon.lifetime.deliveries,
        )?;
        let late = daemon.lifetime.door.execute(delivery).await;
        assert!(
            matches!(
                late,
                Err(AdapterExecutionError::Unavailable { .. }
                    | AdapterExecutionError::DaemonNotReady { .. })
            ),
            "a late end gets the retry answer"
        );
        assert_eq!(
            daemon.rules.load(Ordering::Relaxed),
            0,
            "a late end runs no rule"
        );
        assert_eq!(
            queued.replay(&daemon.lifetime).await,
            ReplayOutcome::Failed,
            "a late replay stays queued"
        );
        assert_eq!(
            daemon.rules.load(Ordering::Relaxed),
            0,
            "a late replay runs no rule"
        );
        assert!(fence_open(&fixture.pool).await?);
        assert_eq!(
            *daemon.lifetime.end.steps.lock().unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(rows(&fixture.pool).await?, before);
        assert_eq!(daemon.lifetime.end.count("DispatchSummary"), 0);
        assert_eq!(daemon.lifetime.deliveries.runs().len(), 0);
        daemon.service.proceed.notify_one();
        daemon.runtime.ended(PROMPT).await?;

        let next = Daemon::start(&fixture, None, false).await?;
        assert_eq!(queued.replay(&next.lifetime).await, ReplayOutcome::Settled);
        assert!(
            next.rules.load(Ordering::Relaxed) > 0,
            "the next lifetime runs its rules"
        );
        assert_eq!(settled(&fixture.pool).await?, whole());
        assert_eq!(next.lifetime.deliveries.runs().len(), 1);
        Ok(())
    })
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The shutdown flag cuts the held end at its bound. The next lifetime's door accepts the
/// same delivery twice to prove it settles the open session whole, once.
#[test]
fn an_end_cut_without_a_committed_stop_writes_nothing_more_and_the_door_runs_it_once() -> Result<()>
{
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    run(async |fixture| {
        let queued = Queued::new(&fixture).await?;
        let mut daemon = Daemon::start(&fixture, Some(Hold::Decision), false).await?;
        let before = rows(&fixture.pool).await?;
        let (replayed, lifetime) = (Arc::clone(&queued), Arc::clone(&daemon.lifetime));
        let ending = tokio::spawn(async move { replayed.replay(&lifetime).await });
        timeout(PROMPT, daemon.lifetime.end.reached.notified())
            .await
            .context("the end never reached its run's completion")?;
        assert_eq!(rows(&fixture.pool).await?, before);
        assert_eq!(daemon.lifetime.end.count("DispatchSummary"), 0);
        assert_eq!(daemon.lifetime.deliveries.runs().len(), 0);

        let ending_at = Instant::now();
        daemon.shutdown.send_replace(true);
        daemon
            .runtime
            .assert_waits(&daemon.service.stopping, WAITS)
            .await;
        daemon.runtime.ended(PROMPT).await?;
        let took = ending_at.elapsed();
        assert!(took < TEARDOWN, "the process took {took:?} to end");
        assert!(
            daemon.service.at_stop.load(Ordering::SeqCst),
            "the services still stopped"
        );
        let warned = String::from_utf8_lossy(&logs.0.lock().unwrap())
            .lines()
            .filter(|line| {
                line.contains("session ends outlasted the stop") && line.contains("held=1")
            })
            .count();
        assert_eq!(warned, 1, "one count is logged when the bound runs out");

        daemon.lifetime.end.proceed.notify_one();
        assert_eq!(
            timeout(PROMPT, ending).await??,
            ReplayOutcome::Failed,
            "a cut end stays queued"
        );
        assert_eq!(
            rows(&fixture.pool).await?,
            before,
            "a cut end commits nothing"
        );
        assert_eq!(daemon.lifetime.end.count("DispatchSummary"), 0);
        assert_eq!(daemon.lifetime.deliveries.runs().len(), 0);

        let next = Daemon::start(&fixture, None, false).await?;
        for replay in ["first", "second"] {
            assert_eq!(
                queued.replay(&next.lifetime).await,
                ReplayOutcome::Settled,
                "the {replay} replay"
            );
            assert_eq!(settled(&fixture.pool).await?, whole());
            assert_eq!(next.lifetime.deliveries.runs().len(), 1);
        }
        Ok(())
    })
}

#[test]
fn a_managed_end_without_terminal_recovery_proof_stays_queued() -> Result<()> {
    run(async |fixture| {
        let queued = seed_end_with_claim(&fixture).await?;
        seed_replay_context(&fixture, &queued).await?;
        let before = super::rows(&fixture).await?;
        let lifetime = Lifetime::new(&fixture, None)?;
        assert_eq!(lifetime.pass().await?, (0, 1));
        assert!(queued.exists());
        assert_eq!(super::rows(&fixture).await?, before);
        assert!(lifetime.deliveries.runs().is_empty());
        Ok(())
    })
}
