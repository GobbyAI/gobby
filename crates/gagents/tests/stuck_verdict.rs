//! The stuck verdict over a session's stored state, and the durable waits that quiet it.
//!
//! Python: `StuckDetector.is_stuck` (`src/gobby/autonomous/stuck_detector.py:398-431`) and
//! `LifecycleMonitor._parked_on_completion` (`src/gobby/agents/lifecycle_monitor.py:705-721`).

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use gobby_agents::parked::awaits_completion;
use gobby_agents::stuck::{Stuck, TaskLoop, find_stuck, is_quiet};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const SESSION: Uuid = Uuid::from_u128(301);
const OTHER_SESSION: Uuid = Uuid::from_u128(302);
const TASK: Uuid = Uuid::from_u128(501);
const COMPLETION: Uuid = Uuid::from_u128(701);

fn fixture(test: impl AsyncFnOnce(&Pool)) {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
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
    )
    .expect("migrated stuck-verdict fixture database");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-stuck-verdict-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("stuck-verdict fixture pool");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("stuck-verdict fixture runtime")
        .block_on(async {
            write(
                &pool,
                &format!(
                    "INSERT INTO users (id, email, name, password_hash) VALUES
                       ('50000000-0000-0000-0000-000000000001', 'stuck@example.test', 'Synthetic', 'synthetic');
                     INSERT INTO machines (id, hostname, owner_user_id) VALUES
                       ('{MACHINE}', 'fixture-stuck', '50000000-0000-0000-0000-000000000001');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-stuck');
                     INSERT INTO sessions
                       (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                       ('{SESSION}', 'stuck-session', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active'),
                       ('{OTHER_SESSION}', 'stuck-other', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active');
                     INSERT INTO tasks (id, project_id, title, seq_num) VALUES
                       ('{TASK}', '{PROJECT}', 'Synthetic', 1);"
                ),
            )
            .await;
            test(&pool).await;
        });
    drop(pool);
    database
        .teardown()
        .expect("drop stuck-verdict fixture database");
}

async fn write(pool: &Pool, statements: &str) {
    pool.get()
        .await
        .expect("seed connection")
        .batch_execute(statements)
        .await
        .expect("seed statements");
}

/// The instant every case reads at.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 14, 9, 0, 0).unwrap()
}

fn ago(seconds: i64) -> DateTime<Utc> {
    now() - TimeDelta::seconds(seconds)
}

/// A host that never slept.
fn awake(since: DateTime<Utc>) -> f64 {
    (now() - since).num_seconds() as f64
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    AgentRun,
    Pipeline,
    Expansion,
}

const KINDS: [Kind; 3] = [Kind::AgentRun, Kind::Pipeline, Kind::Expansion];

/// Replaces the stored completion with one of `kind` in `status`, ended at `ended`.
async fn store_completion(pool: &Pool, kind: Kind, status: &str, ended: Option<DateTime<Utc>>) {
    let ended = ended.map_or("NULL".to_owned(), |at| format!("'{}'", at.to_rfc3339()));
    let insert = match kind {
        Kind::AgentRun => format!(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, completed_at)
             VALUES ('{COMPLETION}', '{MACHINE}', '{OTHER_SESSION}', 'fixture', '', '{status}', {ended});"
        ),
        Kind::Pipeline => format!(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, completed_at)
             VALUES ('{COMPLETION}', 'synthetic', '{PROJECT}', '{status}', {ended});"
        ),
        Kind::Expansion => format!(
            "INSERT INTO expansion_runs
               (id, parent_task_id, project_id, status, input_source, completed_at)
             VALUES ('{COMPLETION}', '{TASK}', '{PROJECT}', '{status}', 'task', {ended});"
        ),
    };
    write(
        pool,
        &format!(
            "DELETE FROM agent_runs WHERE id = '{COMPLETION}';
             DELETE FROM pipeline_executions WHERE id = '{COMPLETION}';
             DELETE FROM expansion_runs WHERE id = '{COMPLETION}';
             {insert}"
        ),
    )
    .await;
}

async fn subscribe(pool: &Pool, session: Uuid) {
    write(
        pool,
        &format!(
            "INSERT INTO completion_subscribers (completion_id, session_id)
             VALUES ('{COMPLETION}', '{session}');"
        ),
    )
    .await;
}

async fn waits(pool: &Pool) -> bool {
    awaits_completion(pool, SESSION, now())
        .await
        .expect("durable wait read")
}

async fn select_task(pool: &Pool, times: u32) {
    for minutes in 1..=times {
        let at = ago(i64::from(minutes) * 60).to_rfc3339();
        write(
            pool,
            &format!(
                "INSERT INTO task_selection_history (session_id, task_id, selected_at)
                 VALUES ('{SESSION}', '{TASK}', '{at}');"
            ),
        )
        .await;
    }
}

/// Stores `times` equal finished calls, the newest one `newest` seconds before `now`.
async fn call_tool(pool: &Pool, times: i64, newest: i64, passive: bool) {
    for step in 0..times {
        let at = ago(newest + step).to_rfc3339();
        write(
            pool,
            &format!(
                "INSERT INTO loop_progress (session_id, progress_type, tool_name, details, recorded_at)
                 VALUES ('{SESSION}', 'tool_call', 'Synthetic',
                         '{{\"tool_args_keys\": [], \"tool_args_fingerprint\": \"same\",
                            \"is_passive_wait\": {passive}}}', '{at}');"
            ),
        )
        .await;
    }
}

async fn clear_progress(pool: &Pool) {
    write(
        pool,
        "DELETE FROM loop_progress; DELETE FROM task_selection_history;",
    )
    .await;
}

async fn verdict(pool: &Pool, run_since: DateTime<Utc>) -> Option<Stuck> {
    find_stuck(pool, SESSION, run_since, now(), awake)
        .await
        .expect("stuck verdict")
}

/// The finding's layer, as Python names it.
fn layer(stuck: Option<&Stuck>) -> &'static str {
    match stuck {
        None => "none",
        Some(Stuck::TaskLoop(_)) => "task_loop",
        Some(Stuck::Stagnation { .. }) => "progress_stagnation",
        Some(Stuck::ToolLoop(_)) => "tool_loop",
    }
}

/// Row 1. Each kind of completion holds its subscriber in every state from which it can end.
#[test]
fn a_subscriber_waits_while_its_completion_can_still_end() {
    fixture(async |pool| {
        subscribe(pool, SESSION).await;
        for (kind, statuses) in [
            (Kind::AgentRun, &["queued", "pending", "running"][..]),
            (
                Kind::Pipeline,
                &["pending", "running", "waiting_approval"][..],
            ),
            (
                Kind::Expansion,
                &["pending", "running", "compiled", "applying"][..],
            ),
        ] {
            for status in statuses {
                store_completion(pool, kind, status, None).await;
                assert!(waits(pool).await, "{kind:?} {status}");
            }
        }
    });
}

/// Row 2. An ended completion holds its subscriber for the stagnation threshold, because its
/// notice may not have arrived. A missing one and another session's subscription do not hold it.
#[test]
fn an_ended_completion_holds_its_subscriber_for_the_stagnation_threshold() {
    fixture(async |pool| {
        subscribe(pool, SESSION).await;
        for kind in KINDS {
            let ended = match kind {
                Kind::AgentRun => "success",
                Kind::Pipeline | Kind::Expansion => "completed",
            };
            store_completion(pool, kind, ended, Some(ago(599))).await;
            assert!(waits(pool).await, "{kind:?} ended 599 seconds ago");
            store_completion(pool, kind, ended, Some(ago(601))).await;
            assert!(!waits(pool).await, "{kind:?} ended 601 seconds ago");
        }
        write(
            pool,
            &format!("DELETE FROM expansion_runs WHERE id = '{COMPLETION}';"),
        )
        .await;
        assert!(!waits(pool).await, "the completion's row is gone");

        store_completion(pool, Kind::Pipeline, "running", None).await;
        write(pool, "DELETE FROM completion_subscribers;").await;
        subscribe(pool, OTHER_SESSION).await;
        assert!(!waits(pool).await, "only another session subscribed");
    });
}

/// Row 4. The layers answer in Python's order.
#[test]
fn a_task_loop_wins_over_stagnation_and_stagnation_over_a_tool_loop() {
    fixture(async |pool| {
        let run_since = ago(3600);
        select_task(pool, 3).await;
        call_tool(pool, 5, 700, false).await;
        assert_eq!(
            verdict(pool, run_since).await,
            Some(Stuck::TaskLoop(TaskLoop {
                task_id: TASK,
                selection_count: 3,
                threshold: 3,
            }))
        );

        write(pool, "DELETE FROM task_selection_history;").await;
        assert_eq!(
            verdict(pool, run_since).await,
            Some(Stuck::Stagnation { seconds: 700.0 })
        );

        clear_progress(pool).await;
        call_tool(pool, 5, 10, false).await;
        assert_eq!(layer(verdict(pool, run_since).await.as_ref()), "tool_loop");

        clear_progress(pool).await;
        call_tool(pool, 4, 10, false).await;
        assert_eq!(verdict(pool, run_since).await, None);
    });
}

/// Row 5. The later of the last event and the run's start is the baseline.
#[test]
fn stagnation_counts_from_the_later_of_the_last_event_and_the_run_start() {
    fixture(async |pool| {
        assert_eq!(
            verdict(pool, ago(601)).await,
            Some(Stuck::Stagnation { seconds: 601.0 }),
            "a run without events"
        );
        assert_eq!(verdict(pool, ago(600)).await, None, "at the threshold");

        call_tool(pool, 1, 5000, false).await;
        assert_eq!(
            verdict(pool, ago(300)).await,
            None,
            "a young run with old events"
        );
        assert_eq!(
            verdict(pool, ago(900)).await,
            Some(Stuck::Stagnation { seconds: 900.0 }),
            "an old run with older events"
        );

        call_tool(pool, 1, 650, false).await;
        assert_eq!(
            verdict(pool, ago(900)).await,
            Some(Stuck::Stagnation { seconds: 650.0 }),
            "an event after the start"
        );
    });
}

/// Row 6. Stagnation is quiet for every kind of completion, a passive tool loop only for an
/// agent run, and any other finding never.
#[test]
fn a_wait_quiets_stagnation_and_only_an_agent_wait_quiets_a_passive_tool_loop() {
    fixture(async |pool| {
        let run_since = ago(3600);
        let stagnation = verdict(pool, run_since).await;
        call_tool(pool, 5, 10, true).await;
        let passive_loop = verdict(pool, run_since).await;
        clear_progress(pool).await;
        call_tool(pool, 5, 10, false).await;
        let tool_loop = verdict(pool, run_since).await;
        select_task(pool, 3).await;
        let task_loop = verdict(pool, run_since).await;
        let findings = [&stagnation, &passive_loop, &tool_loop, &task_loop];
        assert_eq!(
            findings.map(|finding| layer(finding.as_ref())),
            ["progress_stagnation", "tool_loop", "tool_loop", "task_loop"]
        );

        subscribe(pool, SESSION).await;
        for (kind, expected) in [
            (Kind::AgentRun, [true, true, false, false]),
            (Kind::Pipeline, [true, false, false, false]),
            (Kind::Expansion, [true, false, false, false]),
        ] {
            store_completion(pool, kind, "running", None).await;
            let mut quiet = [false; 4];
            for (answer, finding) in quiet.iter_mut().zip(findings) {
                let finding = finding.as_ref().expect("a finding of each layer");
                *answer = is_quiet(pool, SESSION, finding, now()).await;
            }
            assert_eq!(quiet, expected, "{kind:?}");
        }
    });
}

/// Every event's fields as text.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<String>>);

struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target().starts_with("gobby") {
            let mut text = self.0.lock().expect("captured log");
            event.record(&mut Fields(&mut text));
            text.push('\n');
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Row 7. A failed read of the waits quiets nothing, and its log names only the error class.
#[test]
fn a_failed_wait_read_counts_as_not_waiting() {
    fixture(async |pool| {
        let finding = Stuck::Stagnation { seconds: 700.0 };
        subscribe(pool, SESSION).await;
        store_completion(pool, Kind::AgentRun, "running", None).await;
        assert!(
            is_quiet(pool, SESSION, &finding, now()).await,
            "the read works before the fault"
        );

        write(
            pool,
            "RESET ROLE;
             ALTER TABLE completion_subscribers RENAME TO moved_subscribers;
             SET ROLE gobby_daemon_runtime;",
        )
        .await;
        let lines = Lines::default();
        let capture = tracing::subscriber::set_default(lines.clone());
        let quiet = is_quiet(pool, SESSION, &finding, now()).await;
        drop(capture);

        assert!(!quiet);
        let text = lines.0.lock().expect("captured log").clone();
        assert!(text.contains("error_class="), "{text}");
        assert!(!text.contains("completion_subscribers"), "{text}");
    });
}
