//! The facts of a blocked run's ending and what follows it, over rows on the isolated test hub.
//! No row reaches a gterm host, a sandbox or a real process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::blocked_run::{BlockedRunFacts, BlockedRunHost};
use gobby_agents::effects::EffectFailure;
use gobby_agents::release::SandboxRetention;
use gobby_agents::termination::SandboxViolations;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::group::System;
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_terminals::{SpawnOwners, Uncertain};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

use super::DaemonBlockedRuns;
use crate::hook_session_end::{
    ReapedSessionEndSandbox, SessionEndSandboxReaping, SessionEndSandboxRequest,
};
use crate::run_terminal::{GtermRunHost, RunTerminals};

const USER: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000001);
const HUB: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000002);
const NODE: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000003);
const PROJECT: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000004);
const PARENT: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000005);
const CHILD: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000006);
const RUN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000007);
const MISSING_RUN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000008);
const TERMINAL: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_000000000009);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000a);
const OWN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000b);
const FIRST: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000c);
const LATER: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000d);
const OTHER_RUN: Uuid = Uuid::from_u128(0x27238000_0000_4000_8000_00000000000e);
const DEPLOYMENT: &str = "0123456789abcdef";

fn no_fingerprint(_pid: u32) -> Option<u64> {
    None
}

/// Answers every in-doubt question the same way, and records the terminals asked about.
struct Spawns {
    answer: Option<Vec<Uuid>>,
    asked: Arc<Mutex<Vec<Uuid>>>,
}

impl SpawnOwners for Spawns {
    async fn workspace_spawns_in_flight(&self, _: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        panic!("an ending asks about no workspace");
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        self.asked.lock().expect("asked").extend(ids);
        self.answer.clone().ok_or(Uncertain)
    }
}

struct Hub {
    database: RunDatabase,
    home: tempfile::TempDir,
    pool: Arc<Pool>,
}

/// A running run of this machine with stored counters 3 and 4, and no terminal.
async fn hub() -> Result<Hub> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-blocked-run-host-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let pool = Arc::new(pool.with_fence(WriteFence::new(DEPLOYMENT, 1)));
    let hub = Hub {
        database,
        home: tempfile::tempdir()?,
        pool,
    };
    sql(
        &hub,
        &format!(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'blocked-run-host@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{HUB}', 'blocked-hub', '{USER}'),
                 ('{NODE}', 'blocked-node', '{USER}');
             INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{DEPLOYMENT}', 1, 'synthetic');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'blocked-run-host');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 session_type, status)
             VALUES
                 ('{PARENT}', 'blocked-parent', '{HUB}', 'claude', '{PROJECT}', 1,
                  'terminal', 'active'),
                 ('{CHILD}', 'blocked-child', '{HUB}', 'claude', '{PROJECT}', 2,
                  'terminal', 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, started_at, tool_calls_count, turns_used)
             VALUES ('{RUN}', '{HUB}', '{PARENT}', '{CHILD}', 'claude', 'fixture', 'running',
                 now(), 3, 4);
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';"
        ),
    )
    .await?;
    Ok(hub)
}

/// Runs statements as the run database's owner.
async fn sql(hub: &Hub, statements: &str) -> Result<()> {
    let (url, statements) = (hub.database.url().to_owned(), statements.to_owned());
    tokio::task::spawn_blocking(move || {
        Ok(connect_readwrite_without_grant(&url)?.batch_execute(&statements)?)
    })
    .await?
}

/// Gives the run a native terminal.
async fn with_terminal(hub: &Hub) -> Result<()> {
    sql(
        hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'exited', 'spawn-{TERMINAL}', '{HUB}',
                 '{PROJECT}', '{CHILD}', '{RUN}', '{{\"host_terminal_id\": \"ht-27238\"}}'::jsonb,
                 'native:epoch-27238:ht-27238', 'epoch-27238');
             UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUN}'"
        ),
    )
    .await
}

/// The run's facts with `answer` as the spawn owners' answer, and the terminals they were
/// asked about.
async fn read(
    hub: &Hub,
    run_id: Uuid,
    answer: Option<Vec<Uuid>>,
) -> (Result<BlockedRunFacts, EffectFailure>, Vec<Uuid>) {
    let asked = Arc::<Mutex<Vec<Uuid>>>::default();
    let spawns = Spawns {
        answer,
        asked: Arc::clone(&asked),
    };
    let facts = host(hub, spawns, Arc::default()).facts(run_id).await;
    let asked = asked.lock().expect("asked").clone();
    (facts, asked)
}

/// Records the runs whose sandbox it was asked to reap, and retains nothing.
#[derive(Default)]
struct Reaps(Mutex<Vec<Uuid>>);

impl SessionEndSandboxReaping for Reaps {
    fn reap(
        &self,
        request: SessionEndSandboxRequest,
    ) -> BoxFut<'_, Result<ReapedSessionEndSandbox>> {
        Box::pin(async move {
            self.0.lock().expect("reaps").push(request.run_id);
            Ok(ReapedSessionEndSandbox {
                retained: SandboxRetention::default(),
                violations: None,
            })
        })
    }
}

fn host(hub: &Hub, spawns: Spawns, sandbox: Arc<Reaps>) -> DaemonBlockedRuns<Spawns> {
    let terminals = GtermRunHost::with_fingerprint(
        Arc::clone(&hub.pool),
        hub.home.path().to_path_buf(),
        HUB,
        no_fingerprint,
    );
    DaemonBlockedRuns::new(
        Arc::clone(&hub.pool),
        HUB,
        hub.home.path().to_path_buf(),
        RunTerminals::new(Arc::clone(&hub.pool), Arc::new(terminals), Arc::new(System)),
        spawns,
        Arc::new(|_| {}),
        sandbox,
    )
}

/// A host whose spawn owners know nothing.
fn idle_host(hub: &Hub, sandbox: Arc<Reaps>) -> DaemonBlockedRuns<Spawns> {
    let spawns = Spawns {
        answer: None,
        asked: Arc::default(),
    };
    host(hub, spawns, sandbox)
}

/// What the child still holds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    /// The tasks the child claims, oldest first.
    claims: Vec<Uuid>,
    /// The tasks its claim variables name, oldest first.
    claimed_tasks: Vec<Uuid>,
    leases: i64,
    other_runs_leases: i64,
    lease_marker: bool,
    steps: i64,
    session: String,
    contested: bool,
}

/// The run failed. Its child claims three tasks, the run's own being the youngest, and holds the
/// run's lease with its marker, a step instance and a contested-expiry marker.
async fn seed_failed_run(hub: &Hub) -> Result<()> {
    let variables = json!({
        "claimed_tasks": {FIRST.to_string(): "#1", LATER.to_string(): "#2", OWN.to_string(): "#3"},
        "task_claimed": true,
        "contested_terminal_expiry": {"fixture": true},
        "kept": "yes",
    });
    sql(
        hub,
        &format!(
            "DELETE FROM task_dispatch_mutex;
             DELETE FROM agent_step_instances;
             DELETE FROM session_variables;
             UPDATE sessions SET agent_run_id = NULL, status = 'active';
             DELETE FROM agent_runs;
             DELETE FROM tasks;
             INSERT INTO tasks (id, project_id, title, validation_criteria, seq_num,
                 claimed_by_session_id, created_at)
             VALUES
                 ('{FIRST}', '{PROJECT}', 'First', 'fixture', 1, '{CHILD}',
                  now() - interval '3 hours'),
                 ('{LATER}', '{PROJECT}', 'Later', 'fixture', 2, '{CHILD}',
                  now() - interval '2 hours'),
                 ('{OWN}', '{PROJECT}', 'Own', 'fixture', 3, '{CHILD}',
                  now() - interval '1 hour');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 claimed_session_id, task_id, provider, prompt, status, started_at,
                 resume_metadata_json)
             VALUES
                 ('{RUN}', '{HUB}', '{PARENT}', '{CHILD}', '{CHILD}', '{OWN}', 'claude',
                  'fixture', 'error', now(), '{{\"spawn_lease_run_id\": \"{RUN}\"}}'::jsonb),
                 ('{OTHER_RUN}', '{HUB}', '{PARENT}', NULL, NULL, NULL, 'claude', 'fixture',
                  'running', now(), NULL);
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';
             INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id,
                 action_kind)
             VALUES ('{OWN}', now() + interval '1 hour', 'fixture', '{RUN}', 'fixture');
             INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{CHILD}', 'fixture', '{{}}'::jsonb);
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{CHILD}', '{variables}'::jsonb);"
        ),
    )
    .await
}

async fn held(hub: &Hub) -> Result<Held> {
    let client = hub.pool.get().await?;
    let claims = client
        .query(
            "SELECT id FROM tasks WHERE claimed_by_session_id = $1 ORDER BY created_at",
            &[&CHILD],
        )
        .await?;
    let claimed_tasks = client
        .query(
            "SELECT t.id FROM tasks t JOIN session_variables v ON v.session_id = $1
             WHERE jsonb_exists(v.variables -> 'claimed_tasks', t.id::text)
             ORDER BY t.created_at",
            &[&CHILD],
        )
        .await?;
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = $2),
                    COALESCE((SELECT resume_metadata_json ->> 'spawn_lease_run_id' = id::text
                              FROM agent_runs WHERE id = $2), FALSE),
                    (SELECT count(*) FROM agent_step_instances WHERE session_id = $1),
                    s.status,
                    jsonb_exists(v.variables, 'contested_terminal_expiry'),
                    v.variables ->> 'kept',
                    (SELECT count(*) FROM task_dispatch_mutex WHERE run_id <> $2)
             FROM sessions s JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1",
            &[&CHILD, &RUN],
        )
        .await?;
    assert_eq!(
        row.try_get::<_, Option<String>>(5)?.as_deref(),
        Some("yes"),
        "the session's other variables stay"
    );
    Ok(Held {
        claims: claims.iter().map(|row| row.get(0)).collect(),
        claimed_tasks: claimed_tasks.iter().map(|row| row.get(0)).collect(),
        leases: row.try_get(0)?,
        other_runs_leases: row.try_get(6)?,
        lease_marker: row.try_get(1)?,
        steps: row.try_get(2)?,
        session: row.try_get(3)?,
        contested: row.try_get(4)?,
    })
}

fn set_run(change: &str) -> String {
    format!("UPDATE agent_runs SET {change} WHERE id = '{RUN}'")
}

fn bind_child(run: &str) -> String {
    format!("UPDATE sessions SET agent_run_id = {run} WHERE id = '{CHILD}'")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_a_terminal_answers_pythons_zero_counters_and_asks_no_owner() -> Result<()> {
    let hub = hub().await?;

    let (facts, asked) = read(&hub, RUN, None).await;

    let facts = facts.expect("the run's facts");
    assert_eq!(facts.machine_id, HUB);
    assert!(facts.terminal.is_none());
    assert_eq!(
        facts.counters,
        [0, 0],
        "Python fails the run without counts"
    );
    assert_eq!(facts.sandbox_violations, None);
    assert_eq!(facts.held_terminals, Vec::<Uuid>::new());
    assert_eq!(asked, Vec::<Uuid>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_terminal_is_held_only_while_its_spawn_is_in_doubt() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;

    for held in [Vec::new(), vec![TERMINAL]] {
        let (facts, asked) = read(&hub, RUN, Some(held.clone())).await;

        let facts = facts.expect("the run's facts");
        assert!(
            facts
                .terminal
                .is_some_and(|(terminal, _)| terminal == TERMINAL),
            "the run's terminal can be stopped"
        );
        assert_eq!(facts.held_terminals, held);
        assert_eq!(
            asked,
            [TERMINAL],
            "only the run's own terminal is asked about"
        );
    }
    Ok(())
}

/// An owner that cannot answer, or answers about a terminal nobody asked for, gives no facts,
/// so the ending does not start and the refusal stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unproven_spawn_answer_gives_no_facts() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;

    for answer in [None, Some(vec![OTHER_TERMINAL])] {
        let (facts, asked) = read(&hub, RUN, answer).await;
        assert!(facts.is_err());
        assert_eq!(asked, [TERMINAL]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_violation_log_is_counted() -> Result<()> {
    let hub = hub().await?;
    let logs = hub.home.path().join("logs/sandbox-violations");
    std::fs::create_dir_all(&logs)?;
    let log = logs.join("fixture.log");
    std::fs::write(&log, "first\n\nsecond\n")?;
    let metadata = json!({"sandbox": {"retained_violation_path": log}});
    sql(
        &hub,
        &format!(
            "UPDATE agent_runs SET resume_metadata_json = '{metadata}'::jsonb WHERE id = '{RUN}'"
        ),
    )
    .await?;

    let (facts, _) = read(&hub, RUN, Some(Vec::new())).await;

    assert_eq!(
        facts.expect("the run's facts").sandbox_violations,
        Some(SandboxViolations {
            count: 2,
            truncated: false,
        })
    );
    Ok(())
}

/// A run that does not exist and a run of another machine give no facts, and no owner is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_foreign_run_gives_no_facts() -> Result<()> {
    let hub = hub().await?;
    with_terminal(&hub).await?;
    let (missing, asked) = read(&hub, MISSING_RUN, Some(Vec::new())).await;
    assert!(missing.is_err());
    assert_eq!(asked, Vec::<Uuid>::new());

    sql(
        &hub,
        &format!("UPDATE agent_runs SET machine_id = '{NODE}' WHERE id = '{RUN}'"),
    )
    .await?;
    let (foreign, asked) = read(&hub, RUN, Some(Vec::new())).await;
    assert!(foreign.is_err());
    assert_eq!(asked, Vec::<Uuid>::new());
    Ok(())
}

/// The run's own task goes first, then the child's oldest open claim. A run that did not fail, or
/// whose session belongs to another run, releases nothing
/// (`src/gobby/agents/task_recovery.py:109-268`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_runs_claim_is_released_only_while_its_session_is_its_own() -> Result<()> {
    let hub = hub().await?;
    let own = |change: &str| format!("UPDATE tasks SET {change} WHERE id = '{OWN}'");
    let cases = [
        ("own task", String::new(), Some(OWN)),
        ("no own task", set_run("task_id = NULL"), Some(FIRST)),
        (
            "own task closed",
            own("closed_at = now(), closed_reason = 'done'"),
            Some(FIRST),
        ),
        (
            "own task claimed by another session",
            own(&format!("claimed_by_session_id = '{PARENT}'")),
            Some(FIRST),
        ),
        (
            "oldest claim escalated",
            format!(
                "{}; UPDATE tasks SET escalated_at = now() WHERE id = '{FIRST}'",
                set_run("task_id = NULL")
            ),
            None,
        ),
        ("child bound to no run", bind_child("NULL"), Some(OWN)),
        (
            "child bound to another run",
            bind_child(&format!("'{OTHER_RUN}'")),
            None,
        ),
        (
            "already resumed",
            set_run(&format!(
                "resume_metadata_json = resume_metadata_json ||
                     '{{\"daemon_stop_resume_consumed_by_run_id\": \"{OTHER_RUN}\"}}'::jsonb"
            )),
            None,
        ),
        ("still running", set_run("status = 'running'"), None),
        ("queued again", set_run("status = 'queued'"), None),
        (
            "run of another machine",
            set_run(&format!("machine_id = '{NODE}'")),
            None,
        ),
        (
            "run row missing",
            format!("DELETE FROM agent_runs WHERE id = '{RUN}'"),
            None,
        ),
    ];
    for (case, change, released) in cases {
        seed_failed_run(&hub).await?;
        sql(&hub, &change).await?;
        let mut expected = held(&hub).await?;
        assert!(expected.leases == 1, "{case}: the fixture's lease");
        if let Some(task) = released {
            expected.claims.retain(|claim| *claim != task);
            expected.claimed_tasks.retain(|claim| *claim != task);
            expected.leases = 0;
        }

        idle_host(&hub, Arc::default()).recover_claim(RUN).await;

        assert_eq!(held(&hub).await?, expected, "{case}");
    }
    Ok(())
}

/// What a cleanup takes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Taken {
    All,
    /// What the run itself holds, and nothing of the session.
    RunsOwn,
    Nothing,
}

/// Python's cleanup after an ending leaves the claims and takes the rest, also from a run another
/// writer parked. The sandbox goes only when asked
/// (`src/gobby/mcp_proxy/tools/agents_termination.py:24-81`). A session relaunched for a new run
/// keeps its steps and status, which Python takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_ended_run_loses_what_its_session_holds() -> Result<()> {
    let hub = hub().await?;
    let cases = [
        ("failed, with its sandbox", String::new(), true, Taken::All),
        ("failed", String::new(), false, Taken::All),
        (
            "succeeded, session expired before",
            format!(
                "{}; UPDATE sessions SET status = 'expired' WHERE id = '{CHILD}'",
                set_run("status = 'success'")
            ),
            false,
            Taken::All,
        ),
        (
            "parked by another writer",
            set_run("status = 'cancelled', terminal_reason = 'daemon_stop'"),
            false,
            Taken::All,
        ),
        (
            "still running",
            set_run("status = 'running'"),
            true,
            Taken::Nothing,
        ),
        (
            "queued again",
            set_run("status = 'queued'"),
            true,
            Taken::Nothing,
        ),
        (
            "run of another machine",
            set_run(&format!("machine_id = '{NODE}'")),
            true,
            Taken::Nothing,
        ),
        (
            "session relaunched for a new run",
            format!(
                "{}; INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id,
                     action_kind)
                 VALUES ('{FIRST}', now() + interval '1 hour', 'fixture', '{OTHER_RUN}',
                         'fixture')",
                bind_child(&format!("'{OTHER_RUN}'"))
            ),
            true,
            Taken::RunsOwn,
        ),
        (
            "run row missing",
            format!("DELETE FROM agent_runs WHERE id = '{RUN}'"),
            true,
            Taken::Nothing,
        ),
    ];
    for (case, change, reap_sandbox, taken) in cases {
        seed_failed_run(&hub).await?;
        sql(&hub, &change).await?;
        let mut expected = held(&hub).await?;
        assert!(
            expected.leases == 1 && expected.steps == 1 && expected.contested,
            "{case}: the fixture"
        );
        if taken != Taken::Nothing {
            expected.leases = 0;
            expected.lease_marker = false;
        }
        if taken == Taken::All {
            expected.steps = 0;
            expected.session = "expired".to_owned();
            expected.contested = false;
        }
        let reaps = Arc::<Reaps>::default();

        idle_host(&hub, Arc::clone(&reaps))
            .clean_up(RUN, reap_sandbox)
            .await;

        assert_eq!(held(&hub).await?, expected, "{case}");
        let reaped = reaps.0.lock().expect("reaps").clone();
        let expected = if taken != Taken::Nothing && reap_sandbox {
            vec![RUN]
        } else {
            Vec::new()
        };
        assert_eq!(reaped, expected, "{case}: the sandbox");
    }
    Ok(())
}
