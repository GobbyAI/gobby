use std::future::{Ready, ready};
use std::path::PathBuf;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::{domain_error::DomainError, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::processor::{
    LiveLedger, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal,
};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

use super::*;
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey};
use crate::lifecycle::services::LifespanEntry;
use crate::logging::classify::{Surface, surface_for_target};

mod codex_sweep;

const MACHINE: Uuid = Uuid::from_u128(10);
const OTHER_MACHINE: Uuid = Uuid::from_u128(11);
const PROJECT: Uuid = Uuid::from_u128(12);
const HOST_EPOCH: &str = "liveness-test-host";
const TERMINAL_PROBE: TerminalProbe<'static> = TerminalProbe::Available {
    host_epoch: Some(HOST_EPOCH),
};

#[derive(Default)]
struct Summaries(Mutex<Vec<Uuid>>);

struct TranscriptHost {
    root: PathBuf,
    session: Uuid,
    transcript: PathBuf,
}

impl ProcessorHost for TranscriptHost {
    fn ledger(&self) -> Option<LiveLedger<'_>> {
        None
    }
    fn wall_clock(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn reads_quota(&self, _: &str, _: &QuotaSignal) -> bool {
        false
    }
    fn turn_generation(&self, _: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
    fn observe_quota<'a>(
        &'a self,
        _: &'a str,
        _: String,
        _: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }
    fn local_machine(&self) -> Uuid {
        MACHINE
    }
    fn transcript_roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
        Box::pin(async move {
            Ok((id == self.session).then(|| ProcessorSession {
                machine_id: MACHINE,
                source: "codex".into(),
                transcript_path: Some(self.transcript.clone()),
            }))
        })
    }
    fn observe(&self, _: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }
    fn now(&self) -> Duration {
        Duration::ZERO
    }
    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}

impl SummaryScheduler for Summaries {
    fn schedule(&self, target: CompactionTarget) -> Result<(), HandlerError> {
        self.0.lock().unwrap().push(target.id);
        Ok(())
    }
}

struct Fixture {
    monitor: Monitor,
    effects: Arc<Mutex<Vec<StatusEffects>>>,
    summaries: Arc<Summaries>,
    database_url: String,
}

impl Fixture {
    async fn admin(&self, sql: &'static str) -> Result<()> {
        let url = self.database_url.clone();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)?.batch_execute(sql)?;
            Ok(())
        })
        .await?
    }

    async fn session(
        &self,
        id: Uuid,
        machine: Uuid,
        status: &str,
        context: Value,
    ) -> Result<Candidate> {
        let row = self
            .monitor
            .pool
            .get()
            .await?
            .query_one(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   status, session_type, terminal_context)
             VALUES ($1, $2, $3, 'codex', $4, $5, $6, 'terminal', $7)
             RETURNING updated_at",
                &[
                    &id,
                    &id.to_string(),
                    &machine,
                    &PROJECT,
                    &(id.as_u128() as i32),
                    &status,
                    &context,
                ],
            )
            .await?;
        Ok(Candidate {
            id,
            machine_id: machine,
            status: status.to_string(),
            updated_at: row.try_get(0)?,
            terminal_context: context.as_object().unwrap().clone(),
        })
    }

    async fn terminal(&self, id: Uuid, session: Uuid, state: &str, ownership: &str) -> Result<()> {
        self.monitor
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, session_id, locator, locator_key, host_epoch)
             VALUES ($1, 'native', $2, $3, $4, $5, $6, $7,
                     '{\"host_terminal_id\":\"fixture\"}', $4, $8)",
                &[
                    &id,
                    &ownership,
                    &state,
                    &id.to_string(),
                    &MACHINE,
                    &PROJECT,
                    &session,
                    &HOST_EPOCH,
                ],
            )
            .await?;
        Ok(())
    }

    async fn status(&self, id: Uuid) -> Result<String> {
        Ok(self
            .monitor
            .pool
            .get()
            .await?
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])
            .await?
            .try_get(0)?)
    }
}

fn with_fixture(test: impl AsyncFnOnce(Fixture) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('00000000-0000-0000-0000-000000000001', 'liveness@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
         ('{MACHINE}', 'local', '00000000-0000-0000-0000-000000000001'),
         ('{OTHER_MACHINE}', 'remote', '00000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'liveness-fixture');"
    ))?;
    drop(admin);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-session-liveness-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let effects = Arc::new(Mutex::new(Vec::new()));
            let recorded = effects.clone();
            let summaries = Arc::new(Summaries::default());
            test(Fixture {
                monitor: Monitor {
                    pool: Arc::new(pool),
                    machine_id: MACHINE,
                    status_sink: Arc::new(move |effect| recorded.lock().unwrap().push(effect)),
                    summaries: summaries.clone(),
                    processor: None,
                },
                effects,
                summaries,
                database_url: database.url().to_owned(),
            })
            .await
        });
    database.teardown()?;
    result
}

#[test]
fn liveness_expires_lost_processes_once_and_cleans_their_own_rows() -> Result<()> {
    with_fixture(async |mut fixture| {
        let reusable = Uuid::from_u128(20);
        let managed = Uuid::from_u128(21);
        let reusable_terminal = Uuid::from_u128(22);
        let managed_terminal = Uuid::from_u128(23);
        let finished_run = Uuid::from_u128(24);
        let unrelated = Uuid::from_u128(25);
        let root = tempfile::tempdir()?;
        let transcript = root.path().join("session.jsonl");
        let processor = Arc::new(Processor::new(
            Arc::new(TranscriptHost {
                root: root.path().into(),
                session: reusable,
                transcript: transcript.clone(),
            }),
            root.path().join("cache"),
        ));
        processor.register(reusable, &transcript, "codex").await?;
        assert!(processor.state(reusable).is_some());
        fixture.monitor.processor = Some(processor.clone());
        for id in [reusable, managed] {
            fixture
                .session(id, MACHINE, "active", json!({"parent_pid": 321}))
                .await?;
        }
        fixture
            .session(unrelated, MACHINE, "active", json!({}))
            .await?;
        fixture
            .terminal(reusable_terminal, reusable, "live", "gobby")
            .await?;
        fixture
            .terminal(managed_terminal, managed, "live", "gobby")
            .await?;
        let db = fixture.monitor.pool.get().await?;
        db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt, status)
             VALUES ($1, $2, $3, 'codex', 'fixture', 'success')",
            &[&finished_run, &managed, &MACHINE],
        )
        .await?;
        db.execute(
            "UPDATE terminals SET agent_run_id = $1 WHERE id = $2",
            &[&finished_run, &managed_terminal],
        )
        .await?;
        db.execute(
            "INSERT INTO hook_force_continue_budgets (session_id, execution_num, count)
             VALUES ($1, 1, 1), ($2, 1, 1), ($3, 1, 1)",
            &[&reusable, &managed, &unrelated],
        )
        .await?;
        drop(db);

        for _ in 0..2 {
            fixture
                .monitor
                .poll(TERMINAL_PROBE, |_| ready(Foreground::Ownerless))
                .await?;
        }
        assert_eq!(fixture.status(reusable).await?, "expired");
        assert_eq!(fixture.status(managed).await?, "expired");
        assert_eq!(fixture.status(unrelated).await?, "active");
        assert!(processor.state(reusable).is_none());
        assert_eq!(fixture.effects.lock().unwrap().len(), 2);
        let mut summarized = fixture.summaries.0.lock().unwrap().clone();
        summarized.sort_unstable();
        assert_eq!(summarized, [reusable, managed]);
        let db = fixture.monitor.pool.get().await?;
        let remaining: Uuid = db
            .query_one("SELECT session_id FROM hook_force_continue_budgets", &[])
            .await?
            .try_get(0)?;
        assert_eq!(remaining, unrelated);
        let reusable = db
            .query_one(
                "SELECT state, session_id FROM terminals WHERE id = $1",
                &[&reusable_terminal],
            )
            .await?;
        assert_eq!(reusable.try_get::<_, String>(0)?, "live");
        assert_eq!(reusable.try_get::<_, Option<Uuid>>(1)?, None);
        let managed = db
            .query_one(
                "SELECT state FROM terminals WHERE id = $1",
                &[&managed_terminal],
            )
            .await?;
        assert_eq!(managed.try_get::<_, String>(0)?, "exited");
        Ok(())
    })
}

#[test]
fn liveness_native_turn_ended_rows_use_only_the_bound_terminal() -> Result<()> {
    with_fixture(async |fixture| {
        let exited = Uuid::from_u128(24);
        let live = Uuid::from_u128(25);
        let exited_terminal = Uuid::from_u128(26);
        let live_terminal = Uuid::from_u128(27);
        for (id, terminal) in [(exited, exited_terminal), (live, live_terminal)] {
            fixture
                .session(
                    id,
                    MACHINE,
                    "paused",
                    json!({"gobby_terminal_id": terminal}),
                )
                .await?;
        }
        fixture
            .terminal(exited_terminal, exited, "exited", "gobby")
            .await?;
        fixture
            .terminal(live_terminal, live, "live", "gobby")
            .await?;

        let foreground = |_: &Map<String, Value>| -> Ready<Foreground> {
            panic!("turn-ended native rows must use the terminal only")
        };
        fixture
            .monitor
            .poll(TerminalProbe::Unavailable, foreground)
            .await?;
        assert_eq!(fixture.status(exited).await?, "paused");
        fixture
            .admin("ALTER TABLE terminals RENAME TO hidden_terminals")
            .await?;
        let result = fixture.monitor.poll(TERMINAL_PROBE, foreground).await;
        fixture
            .admin("ALTER TABLE hidden_terminals RENAME TO terminals")
            .await?;
        result?;
        assert_eq!(fixture.status(exited).await?, "paused");
        fixture.monitor.poll(TERMINAL_PROBE, foreground).await?;
        assert_eq!(fixture.status(exited).await?, "expired");
        assert_eq!(fixture.status(live).await?, "paused");
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [exited]);

        let raced = Uuid::from_u128(28);
        let terminal = Uuid::from_u128(29);
        let run = Uuid::from_u128(30);
        let observed = fixture
            .session(
                raced,
                MACHINE,
                "paused",
                json!({"gobby_terminal_id": terminal}),
            )
            .await?;
        fixture.terminal(terminal, raced, "exited", "gobby").await?;
        let db = fixture.monitor.pool.get().await?;
        db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt, status)
             VALUES ($1, $2, $3, 'codex', 'fixture', 'success')",
            &[&run, &raced, &MACHINE],
        )
        .await?;
        db.execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&run, &raced],
        )
        .await?;
        db.execute(
            "UPDATE agent_runs SET status = 'pending' WHERE id = $1",
            &[&run],
        )
        .await?;
        drop(db);
        assert!(
            !fixture
                .monitor
                .check(&observed, TERMINAL_PROBE, &foreground)
                .await?
        );
        assert_eq!(fixture.status(raced).await?, "paused");
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [exited]);
        Ok(())
    })
}

#[test]
fn one_tui_exit_settles_only_its_session_once() -> Result<()> {
    use gobby_ingress::sessions::seat_search::Seat;
    use gobby_terminals::native_seat::ProbeError;

    use super::codex_shared::{
        CodexConnectionGeneration, CodexThreadSeatSnapshot, CodexThreadState, CodexWorkerEvidence,
        settle_lost_tui,
    };

    with_fixture(async |fixture| {
        let lost_id = Uuid::from_u128(45);
        let live_id = Uuid::from_u128(46);
        let lost_terminal = Uuid::from_u128(47);
        let live_terminal = Uuid::from_u128(48);
        let lost_tui = Seat {
            pid: 202,
            create_time: 1_800_000_001.0,
        };
        for (session, terminal, pid) in [
            (lost_id, lost_terminal, lost_tui.pid),
            (live_id, live_terminal, 203),
        ] {
            fixture
                .session(
                    session,
                    MACHINE,
                    "paused",
                    json!({
                        "gobby_terminal_id":terminal,
                        "gobby_host_epoch":HOST_EPOCH,
                        "parent_pid":pid,
                        "parent_create_time":lost_tui.create_time,
                    }),
                )
                .await?;
            fixture.terminal(terminal, session, "live", "gobby").await?;
        }
        let db = fixture.monitor.pool.get().await?;
        let row = db
            .query_one(
                "SELECT s.updated_at, t.updated_at FROM sessions s
                 JOIN terminals t ON t.session_id = s.id WHERE s.id = $1 AND t.id = $2",
                &[&lost_id, &lost_terminal],
            )
            .await?;
        drop(db);
        let capture = CodexThreadSeatSnapshot {
            machine_id: MACHINE,
            session_id: lost_id,
            terminal_id: lost_terminal,
            terminal_epoch: HOST_EPOCH.into(),
            row_updated_at: row.try_get(0)?,
            terminal_updated_at: row.try_get(1)?,
            tui: lost_tui,
            thread_id: lost_id.to_string(),
            worker: CodexWorkerEvidence::Live {
                process: Seat {
                    pid: 201,
                    create_time: 1_800_000_000.0,
                },
                generation: CodexConnectionGeneration(Uuid::from_u128(49)),
            },
            state: CodexThreadState::Idle,
        };
        assert!(
            !settle_lost_tui(&fixture.monitor, &capture, Err(ProbeError::Unreadable)).await?,
            "an unreadable TUI birth cannot settle the session"
        );
        for birth in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                !settle_lost_tui(&fixture.monitor, &capture, Ok(birth)).await?,
                "an invalid TUI birth cannot settle the session"
            );
        }
        let (first, second) = tokio::join!(
            settle_lost_tui(&fixture.monitor, &capture, Err(ProbeError::Gone)),
            settle_lost_tui(&fixture.monitor, &capture, Err(ProbeError::Gone)),
        );
        assert_eq!(
            usize::from(first?) + usize::from(second?),
            1,
            "only one loss settlement wins"
        );
        assert_eq!(fixture.status(lost_id).await?, "expired");
        assert_eq!(fixture.status(live_id).await?, "paused");
        let db = fixture.monitor.pool.get().await?;
        let panes = db
            .query_one(
                "SELECT lost.state, live.state FROM terminals lost CROSS JOIN terminals live
                 WHERE lost.id = $1 AND live.id = $2",
                &[&lost_terminal, &live_terminal],
            )
            .await?;
        assert_eq!(panes.try_get::<_, String>(0)?, "exited");
        assert_eq!(panes.try_get::<_, String>(1)?, "live");
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [lost_id]);
        Ok(())
    })
}

#[test]
fn thread_release_allows_new_proof_without_clearing_new_holder() -> Result<()> {
    use gobby_ingress::sessions::seat_search::Seat;

    use super::codex_shared::{
        CodexConnectionGeneration, CodexThreadSeatSnapshot, CodexThreadState, CodexWorkerEvidence,
        release_not_loaded,
    };
    use crate::codex_thread_hosts::{ThreadHost, ThreadHosts};

    with_fixture(async |fixture| {
        let old = Uuid::from_u128(52);
        let replacement = Uuid::from_u128(53);
        let pane = Uuid::from_u128(54);
        let tui = Seat {
            pid: 202,
            create_time: 1_800_000_001.0,
        };
        let worker = Seat {
            pid: 201,
            create_time: 1_800_000_000.0,
        };
        let old_row = fixture
            .session(
                old,
                MACHINE,
                "paused",
                json!({
                    "gobby_terminal_id":pane,
                    "gobby_host_epoch":HOST_EPOCH,
                    "parent_pid":tui.pid,
                    "parent_create_time":tui.create_time,
                    "log_file":"fixture-transcript",
                }),
            )
            .await?;
        fixture
            .session(replacement, MACHINE, "paused", json!({}))
            .await?;
        fixture.terminal(pane, old, "live", "gobby").await?;
        let pane_row = fixture
            .monitor
            .pool
            .get()
            .await?
            .query_one("SELECT updated_at FROM terminals WHERE id = $1", &[&pane])
            .await?;
        let captured = CodexThreadSeatSnapshot {
            machine_id: MACHINE,
            session_id: old,
            terminal_id: pane,
            terminal_epoch: HOST_EPOCH.into(),
            row_updated_at: old_row.updated_at,
            terminal_updated_at: pane_row.try_get(0)?,
            tui,
            thread_id: old.to_string(),
            worker: CodexWorkerEvidence::Live {
                process: worker,
                generation: CodexConnectionGeneration(Uuid::from_u128(55)),
            },
            state: CodexThreadState::NotLoaded,
        };
        let machine = MACHINE.to_string();
        let hosts = ThreadHosts::new(&fixture.monitor.pool, &machine);
        let replacement_worker = ThreadHost {
            pid: i32::try_from(worker.pid)?,
            create_time: worker.create_time + 2.0,
        };
        assert!(
            hosts
                .register(&captured.thread_id, replacement_worker, None)
                .await?
        );
        assert!(
            !release_not_loaded(&fixture.monitor, &captured, Ok(tui.create_time)).await?,
            "a current pane and session cannot be released using a replaced worker's evidence"
        );
        fixture
            .monitor
            .pool
            .get()
            .await?
            .execute(
                "UPDATE codex_thread_hosts SET host_create_time = $3
                 WHERE machine_id = $1 AND external_id = $2",
                &[&machine, &captured.thread_id, &worker.create_time],
            )
            .await?;
        let stale_pane = CodexThreadSeatSnapshot {
            terminal_updated_at: captured.terminal_updated_at - chrono::TimeDelta::seconds(1),
            ..captured.clone()
        };
        assert!(
            !release_not_loaded(&fixture.monitor, &stale_pane, Ok(tui.create_time)).await?,
            "a stale pane version cannot release its current holder"
        );
        assert!(
            release_not_loaded(&fixture.monitor, &captured, Ok(tui.create_time)).await?,
            "exact unloaded thread releases its owned pane"
        );
        let db = fixture.monitor.pool.get().await?;
        let row = db
            .query_one(
                "SELECT session_id,state FROM terminals WHERE id=$1",
                &[&pane],
            )
            .await?;
        assert_eq!(row.try_get::<_, Option<Uuid>>(0)?, None);
        assert_eq!(row.try_get::<_, String>(1)?, "live");
        let row = db
            .query_one(
                "SELECT terminal_context FROM sessions WHERE id = $1",
                &[&old],
            )
            .await?;
        assert_eq!(
            row.try_get::<_, Value>(0)?,
            json!({"log_file":"fixture-transcript"})
        );
        db.execute(
            "UPDATE terminals SET session_id=$1 WHERE id=$2",
            &[&replacement, &pane],
        )
        .await?;
        drop(db);

        assert!(
            !release_not_loaded(&fixture.monitor, &captured, Ok(tui.create_time)).await?,
            "stale observations cannot clear a new binding"
        );
        let row = fixture
            .monitor
            .pool
            .get()
            .await?
            .query_one("SELECT session_id FROM terminals WHERE id=$1", &[&pane])
            .await?;
        assert_eq!(row.try_get::<_, Option<Uuid>>(0)?, Some(replacement));
        assert_eq!(fixture.status(old).await?, "paused");
        assert_eq!(fixture.status(replacement).await?, "paused");
        Ok(())
    })
}

#[test]
fn liveness_cleanup_error_keeps_expiry_and_remaining_cleanup() -> Result<()> {
    with_fixture(async |fixture| {
        let id = Uuid::from_u128(28);
        let terminal = Uuid::from_u128(29);
        fixture
            .session(id, MACHINE, "active", json!({"parent_pid": 321}))
            .await?;
        fixture.terminal(terminal, id, "live", "gobby").await?;
        fixture
            .admin("ALTER TABLE hook_receipt_effects RENAME TO hidden_effects")
            .await?;
        let result = fixture
            .monitor
            .poll(TERMINAL_PROBE, |_| ready(Foreground::Ownerless))
            .await;
        fixture
            .admin("ALTER TABLE hidden_effects RENAME TO hook_receipt_effects")
            .await?;
        result?;

        assert_eq!(fixture.status(id).await?, "expired");
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [id]);
        let row = fixture
            .monitor
            .pool
            .get()
            .await?
            .query_one(
                "SELECT state, session_id FROM terminals WHERE id = $1",
                &[&terminal],
            )
            .await?;
        assert_eq!(row.try_get::<_, String>(0)?, "live");
        assert_eq!(row.try_get::<_, Option<Uuid>>(1)?, None);
        Ok(())
    })
}

#[test]
fn liveness_stale_expiry_cleanup_preserves_revived_session_resources() -> Result<()> {
    with_fixture(async |fixture| {
        let id = Uuid::from_u128(38);
        let terminal = Uuid::from_u128(39);
        let candidate = fixture
            .session(id, MACHINE, "active", json!({"parent_pid": 321}))
            .await?;
        let expired = expire_if_active(
            &fixture.monitor.pool,
            id,
            MACHINE,
            candidate.updated_at,
            &fixture.monitor.status_sink,
        )
        .await?
        .expect("the observed session expires before the revival");
        assert_eq!(fixture.status(id).await?, "expired");

        let db = fixture.monitor.pool.get().await?;
        db.execute(
            "UPDATE sessions SET status = 'active', updated_at = updated_at + interval '1 second'
             WHERE id = $1",
            &[&id],
        )
        .await?;
        db.execute(
            "INSERT INTO hook_force_continue_budgets (session_id, execution_num, count)
             VALUES ($1, 1, 1)",
            &[&id],
        )
        .await?;
        drop(db);
        fixture.terminal(terminal, id, "live", "gobby").await?;

        fixture
            .monitor
            .clean_up(&expired, TERMINAL_PROBE, None)
            .await;
        // Terminal settlement can also race with revival after hook retirement succeeds.
        assert!(!fixture.monitor.settle_terminal(&expired).await?);

        assert_eq!(fixture.status(id).await?, "active");
        assert!(fixture.summaries.0.lock().unwrap().is_empty());
        let db = fixture.monitor.pool.get().await?;
        let resources = db
            .query_one(
                "SELECT state, session_id,
                        EXISTS (SELECT 1 FROM hook_force_continue_budgets WHERE session_id = $2)
                 FROM terminals WHERE id = $1",
                &[&terminal, &id],
            )
            .await?;
        assert_eq!(
            (
                resources.try_get::<_, String>(0)?.as_str(),
                resources.try_get::<_, Option<Uuid>>(1)?,
                resources.try_get::<_, bool>(2)?,
            ),
            ("live", Some(id), true),
            "cleanup for the earlier expiry must preserve the revived terminal binding and hook budget",
        );
        Ok(())
    })
}

#[test]
fn liveness_terminal_settlement_locks_run_owned_terminal_before_session() -> Result<()> {
    with_fixture(async |fixture| {
        let id = Uuid::from_u128(40);
        let terminal = Uuid::from_u128(41);
        let run = Uuid::from_u128(42);
        let parent = Uuid::from_u128(43);
        fixture
            .session(parent, MACHINE, "active", json!({}))
            .await?;
        fixture
            .session(id, MACHINE, "active", json!({"parent_pid": 321}))
            .await?;
        fixture.terminal(terminal, id, "live", "gobby").await?;
        let pool = &fixture.monitor.pool;
        let db = pool.get().await?;
        db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, child_session_id, terminal_id,
                                     machine_id, provider, prompt, status)
             VALUES ($1, $2, $3, $4, $5, 'codex', 'fixture', 'success')",
            &[&run, &parent, &id, &terminal, &MACHINE],
        )
        .await?;
        db.execute(
            "UPDATE terminals SET agent_run_id = $1 WHERE id = $2",
            &[&run, &terminal],
        )
        .await?;
        let updated_at: DateTime<Utc> = db
            .query_one(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2 RETURNING updated_at",
                &[&run, &id],
            )
            .await?
            .try_get(0)?;
        drop(db);
        let expired = expire_if_active(pool, id, MACHINE, updated_at, &fixture.monitor.status_sink)
            .await?
            .expect("the observed session expires before terminal settlement");

        let (locked, ready) = tokio::sync::oneshot::channel();
        let witness = pool.transaction(None, async |tx| -> Result<bool> {
            tx.query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&id])
                .await?;
            locked
                .send(())
                .map_err(|()| anyhow::anyhow!("terminal settlement stopped before the lock"))?;
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut poll = tokio::time::interval(Duration::from_millis(10));
                loop {
                    poll.tick().await;
                    let waiting: bool = tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await?
                        .try_get(0)?;
                    if waiting {
                        return Ok::<_, TransactionError>(());
                    }
                }
            })
            .await??;
            // The observer never waits on the terminal, so it cannot form a lock cycle.
            match pool
                .get()
                .await?
                .query_one(
                    "SELECT id FROM terminals WHERE id = $1 FOR UPDATE NOWAIT",
                    &[&terminal],
                )
                .await
            {
                Ok(_) => Ok(false),
                Err(error) if error.code().is_some_and(|code| code.code() == "55P03") => Ok(true),
                Err(error) => Err(error.into()),
            }
        });
        let settle = async {
            ready.await?;
            fixture.monitor.settle_terminal(&expired).await
        };
        let (terminal_was_locked, settled) = tokio::join!(witness, settle);
        assert!(settled?);
        assert!(
            terminal_was_locked?,
            "settlement must hold the run-owned terminal lock while waiting for the session row",
        );
        Ok(())
    })
}

#[test]
fn liveness_spares_live_unknown_remote_managed_and_changed_sessions() -> Result<()> {
    with_fixture(async |fixture| {
        let owned = Uuid::from_u128(31);
        let unknown = Uuid::from_u128(32);
        let remote = Uuid::from_u128(33);
        let managed = Uuid::from_u128(34);
        let changed = Uuid::from_u128(35);
        let eligible = Uuid::from_u128(36);
        let run = Uuid::from_u128(37);
        for (id, machine, pid) in [
            (owned, MACHINE, 301),
            (unknown, MACHINE, 302),
            (remote, OTHER_MACHINE, 303),
            (eligible, MACHINE, 306),
        ] {
            fixture
                .session(id, machine, "active", json!({"parent_pid": pid}))
                .await?;
        }
        let stale = fixture
            .session(changed, MACHINE, "active", json!({"parent_pid": 305}))
            .await?;
        let managed_observation = fixture
            .session(managed, MACHINE, "active", json!({"parent_pid": 304}))
            .await?;
        let db = fixture.monitor.pool.get().await?;
        db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt, status)
                    VALUES ($1, $2, $3, 'codex', 'fixture', 'pending')",
            &[&run, &managed, &MACHINE],
        )
        .await?;
        db.execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&run, &managed],
        )
        .await?;
        db.execute(
            "UPDATE sessions SET updated_at = updated_at + interval '1 second' WHERE id = $1",
            &[&changed],
        )
        .await?;
        drop(db);

        assert!(
            !fixture
                .monitor
                .check(&stale, TERMINAL_PROBE, &|_| ready(Foreground::Ownerless))
                .await?
        );
        fixture
            .monitor
            .poll(TERMINAL_PROBE, |context| {
                ready(match context["parent_pid"].as_u64() {
                    Some(301 | 305) => Foreground::Owned {
                        pid: 301,
                        created_at: 1.0,
                    },
                    Some(302) => Foreground::Indeterminate,
                    Some(306) => Foreground::Ownerless,
                    pid => panic!("unexpected process probe {pid:?}"),
                })
            })
            .await?;
        assert_eq!(fixture.status(eligible).await?, "expired");
        for id in [owned, unknown, remote, managed, changed] {
            assert_eq!(fixture.status(id).await?, "active", "session {id}");
        }
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [eligible]);

        let db = fixture.monitor.pool.get().await?;
        db.execute(
            "UPDATE agent_runs SET status = 'success' WHERE id = $1",
            &[&run],
        )
        .await?;
        let expired = fixture
            .monitor
            .check(&managed_observation, TERMINAL_PROBE, &|_| async {
                db.execute(
                    "UPDATE agent_runs SET status = 'running' WHERE id = $1",
                    &[&run],
                )
                .await
                .expect("the agent run starts during the probe");
                Foreground::Ownerless
            })
            .await?;
        assert!(!expired);
        assert_eq!(fixture.status(managed).await?, "active");
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [eligible]);
        Ok(())
    })
}

#[tokio::test(start_paused = true)]
async fn liveness_loop_waits_for_startup_and_stops_with_the_lease() {
    let ready = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let interval = Duration::from_secs(30);
    let (stop, stopping) = watch::channel(false);
    let task = {
        let ready = ready.clone();
        let calls = calls.clone();
        tokio::spawn(async move {
            poll_loop(
                interval,
                || ready.load(Ordering::Relaxed),
                stopping,
                || async {
                    calls.fetch_add(1, Ordering::Relaxed);
                },
            )
            .await;
        })
    };
    tokio::task::yield_now().await;
    assert!(
        !task.is_finished(),
        "the dormant start must keep the loop waiting"
    );
    tokio::time::advance(interval).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    ready.store(true, Ordering::Relaxed);
    tokio::time::advance(interval).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    stop.send(true).unwrap();
    task.await.unwrap();
    tokio::time::advance(interval).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

/// One recorded event: its level, its target and its message.
type LogLine = (tracing::Level, String, String);

/// Records every event of the current thread.
#[derive(Clone, Default)]
struct LogLines(Arc<Mutex<Vec<LogLine>>>);

struct Message<'a>(&'a mut String);

impl tracing::field::Visit for Message<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            *self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogLines {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut message = String::new();
        event.record(&mut Message(&mut message));
        let metadata = event.metadata();
        self.0
            .lock()
            .unwrap()
            .push((*metadata.level(), metadata.target().to_owned(), message));
    }
}

/// The contract recorder dates the first poll from this line in `daemon.log`, so it has to be
/// written before the first wait starts, to a target that the file records at INFO.
#[tokio::test(start_paused = true)]
async fn liveness_loop_logs_its_start_once_before_the_first_wait() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let lines = LogLines::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::Registry::default().with(lines.clone()),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let interval = Duration::from_secs(30);
    let (stop, stopping) = watch::channel(false);
    let task = {
        let calls = calls.clone();
        tokio::spawn(async move {
            poll_loop(
                interval,
                || true,
                stopping,
                || async {
                    calls.fetch_add(1, Ordering::Relaxed);
                },
            )
            .await;
        })
    };
    tokio::task::yield_now().await;
    let started = lines.0.lock().unwrap().clone();
    assert_eq!(calls.load(Ordering::Relaxed), 0, "no poll has run yet");
    let [(level, target, message)] = started.as_slice() else {
        panic!("the loop must log exactly one start line before its first wait: {started:?}");
    };
    assert_eq!(*level, tracing::Level::INFO);
    assert_eq!(message, "session liveness monitor started");
    assert_eq!(
        surface_for_target(target),
        Some(Surface::Daemon),
        "an INFO line reaches daemon.log only through a routed target, not {target}"
    );

    for polls in 1..=2 {
        tokio::time::advance(interval).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::Relaxed), polls);
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(
        *lines.0.lock().unwrap(),
        started,
        "later polls and the stop must not log another start"
    );
}

#[test]
fn liveness_replacement_claims_only_the_existing_worker_monitor() {
    let key = OwnerKey::Lifespan(LifespanEntry::SessionLivenessMonitor);
    let owners: Vec<_> = OWNER_TABLE
        .iter()
        .filter(|row| row.keys.contains(&key))
        .collect();
    assert_eq!(
        owners.len(),
        1,
        "exactly one native owner row must cover the monitor"
    );
    assert_eq!(owners[0].keys, [key]);
    assert!(!(owners[0].cut)(
        &gobby_core::family::FamilyContext::unconfigured()
    ));
}
