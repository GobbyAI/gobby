//! RED 5139 item 1: the daemon's unhealthy-sweep ports over rows on the isolated test hub.
//! The dead-terminal rows carry 23401's parity rows: Python's four guards with `died`
//! otherwise, the text of a turn that ended without completing, the turns a node's run
//! attests, the unsettled extra pass, and a failed completion that fails no pass. The
//! completion is a fake that records the ids it was given, which must be the run row's own
//! (sec-23402-5140-item3-c, C2). No row reaches a gterm host or a real process.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use gobby_agents::capture::Held;
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunStatus;
use gobby_agents::termination::{EndedRunOutcome, RunAttempt};
use gobby_agents::unhealthy::{DeadTerminal, UnhealthyPorts};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::group::System;
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

use super::{DaemonUnhealthyPorts, DeadRunCompletion};
use crate::hook_session_end::RowEndedRun;
use crate::run_terminal::{GtermRunHost, RunTerminals};

const USER: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000001);
const HUB: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000002);
const NODE: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000003);
const PROJECT: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000004);
const PARENT: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000005);
const CHILD: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000006);
const RUN: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000007);
const OTHER_RUN: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000008);
const TERMINAL: Uuid = Uuid::from_u128(0x51390000_0000_4000_8000_000000000009);

/// A synthetic provider that ends turns through Stop and has no SessionEnd hook.
const EXITS: &str = "fixture-exits-without-session-end";
/// A synthetic provider with a SessionEnd hook.
const ENDS: &str = "fixture-ends-with-session-end";

const DIED: &str = "terminal session died unexpectedly";
const UNSETTLED: &str =
    "agent exited after its last turn completed, but its completion did not settle";

fn exits_without_session_end(source: &str) -> bool {
    source == EXITS
}

fn no_fingerprint(_pid: u32) -> Option<u64> {
    None
}

struct Hub {
    database: RunDatabase,
    _home: tempfile::TempDir,
    pool: Arc<Pool>,
    home: std::path::PathBuf,
}

/// A running run of this hub on the provider [`EXITS`], started five minutes ago, whose child
/// session is bound to it and whose last turn completed at generation 3.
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
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-unhealthy-ports-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'unhealthy-ports@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{HUB}', 'unhealthy-hub', '{USER}'),
                 ('{NODE}', 'unhealthy-node', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'unhealthy-ports');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 session_type, status)
             VALUES
                 ('{PARENT}', 'unhealthy-parent', '{HUB}', 'claude', '{PROJECT}', 1,
                  'terminal', 'active'),
                 ('{CHILD}', 'unhealthy-child', '{HUB}', 'claude', '{PROJECT}', 2,
                  'terminal', 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, started_at)
             VALUES ('{RUN}', '{HUB}', '{PARENT}', '{CHILD}', '{EXITS}', 'fixture', 'running',
                 now() - interval '5 minutes');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';"
        ))
        .await?;
    let home = tempfile::tempdir()?;
    let hub = Hub {
        home: home.path().to_path_buf(),
        _home: home,
        database,
        pool,
    };
    lifecycle(
        &hub,
        json!({"generation": 3, "turn_state": "terminal",
        "disposition": "completed"}),
    )
    .await?;
    Ok(hub)
}

/// Stores the child's turn lifecycle, replacing any stored before.
async fn lifecycle(hub: &Hub, turn_lifecycle: serde_json::Value) -> Result<()> {
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
             VALUES ('session:' || $1::text, $1::text, 'fixture', $2)
             ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload",
            &[
                &CHILD.to_string(),
                &json!({"turn_lifecycle": turn_lifecycle}),
            ],
        )
        .await?;
    Ok(())
}

/// Runs a case's statements as the run database's owner. A pool connection takes the daemon's
/// runtime role, which owns no table, so a case's DDL would be refused there.
async fn sql(hub: &Hub, statements: &str) -> Result<()> {
    let (url, statements) = (hub.database.url().to_owned(), statements.to_owned());
    tokio::task::spawn_blocking(move || {
        Ok(connect_readwrite_without_grant(&url)?.batch_execute(&statements)?)
    })
    .await?
}

/// What the completion fake was asked to complete. The scope is kept as its machine and
/// project ids.
type Completed = (RowEndedRun, (Uuid, Uuid), u32);

/// Records each completion and answers it, or fails it when `fails`.
#[derive(Default)]
struct Completion {
    fails: bool,
    seen: Mutex<Vec<Completed>>,
}

impl DeadRunCompletion for Completion {
    fn complete(
        &self,
        run: RowEndedRun,
        scope: HookMutationScope,
        attested_turns: u32,
    ) -> BoxFut<'_, anyhow::Result<EndedRunOutcome>> {
        self.seen.lock().expect("seen").push((
            run,
            (scope.machine_id, scope.project_id),
            attested_turns,
        ));
        let fails = self.fails;
        Box::pin(async move {
            anyhow::ensure!(!fails, "the completion failed");
            Ok(EndedRunOutcome::Terminated {
                status: RunStatus::Success,
            })
        })
    }
}

impl Completion {
    fn seen(&self) -> Vec<Completed> {
        self.seen.lock().expect("seen").clone()
    }
}

fn ports(hub: &Hub, completion: &Arc<Completion>) -> DaemonUnhealthyPorts {
    let host = GtermRunHost::with_fingerprint(
        Arc::clone(&hub.pool),
        hub.home.clone(),
        HUB,
        no_fingerprint,
    );
    let terminals = RunTerminals::new(Arc::clone(&hub.pool), Arc::new(host), Arc::new(System));
    DaemonUnhealthyPorts::new(
        Arc::clone(&hub.pool),
        HUB,
        terminals,
        Arc::clone(completion) as Arc<dyn DeadRunCompletion>,
        exits_without_session_end,
        None,
    )
}

async fn dead(hub: &Hub, completion: &Arc<Completion>, unsettled: bool) -> Result<DeadTerminal> {
    Ok(ports(hub, completion).dead_terminal(RUN, unsettled).await?)
}

async fn started_at(hub: &Hub) -> Result<Option<SystemTime>> {
    let row = hub
        .pool
        .get()
        .await?
        .query_one("SELECT started_at FROM agent_runs WHERE id = $1", &[&RUN])
        .await?;
    Ok(row.try_get(0)?)
}

/// The scope a completion is asked under, as its machine and project ids.
fn scope(machine_id: Uuid) -> (Uuid, Uuid) {
    (machine_id, PROJECT)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_last_turn_completes_with_the_run_rows_own_ids() -> Result<()> {
    let hub = hub().await?;
    sql(
        &hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'exited', 'spawn-{TERMINAL}', '{HUB}',
                 '{PROJECT}', '{CHILD}', '{RUN}', '{{\"host_terminal_id\": \"ht-5139\"}}'::jsonb,
                 'native:epoch-5139:ht-5139', 'epoch-5139');
             UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUN}'"
        ),
    )
    .await?;
    let completion = Arc::new(Completion::default());

    assert_eq!(
        dead(&hub, &completion, false).await?,
        DeadTerminal::Completing
    );

    let attempt = RunAttempt {
        terminal_id: Some(TERMINAL),
        started_at: started_at(&hub).await?,
    };
    assert!(attempt.started_at.is_some(), "the fixture run has a start");
    assert_eq!(
        completion.seen(),
        [(
            RowEndedRun {
                run_id: RUN,
                session_id: CHILD,
                attempt,
            },
            scope(HUB),
            0
        )],
        "the ids, attempt and scope of the run's own row; a local run attests no turns"
    );
    Ok(())
}

/// A node's run attests the turns its child began: its lifecycle's generation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_run_attests_its_childs_turn_generation() -> Result<()> {
    let hub = hub().await?;
    sql(
        &hub,
        &format!(
            "UPDATE agent_runs SET machine_id = '{NODE}' WHERE id = '{RUN}';
             UPDATE sessions SET machine_id = '{NODE}' WHERE id = '{CHILD}'"
        ),
    )
    .await?;
    let completion = Arc::new(Completion::default());

    assert_eq!(
        dead(&hub, &completion, false).await?,
        DeadTerminal::Completing
    );

    let seen = completion.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!((seen[0].1, seen[0].2), (scope(NODE), 3));
    Ok(())
}

/// Python's four guards: an interactive run, a provider with SessionEnd, no child bound to
/// the run, and a lifecycle that is not a terminal turn with a disposition at a generation
/// past 0. Each dies, with no completion. A child id whose session row is gone (N1) is no
/// bound child either; the fixture's own database drops the key that forbids it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_outside_pythons_four_guards_died() -> Result<()> {
    let cases: [(&str, String, Option<serde_json::Value>); 8] = [
        (
            "interactive",
            format!(
                "UPDATE agent_runs SET resume_metadata_json =
                     '{{\"execution_mode\": \"interactive\"}}'::jsonb WHERE id = '{RUN}'"
            ),
            None,
        ),
        (
            "has SessionEnd",
            format!("UPDATE agent_runs SET provider = '{ENDS}' WHERE id = '{RUN}'"),
            None,
        ),
        (
            "no child",
            format!("UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}'"),
            None,
        ),
        (
            "child session row gone",
            format!(
                "ALTER TABLE agent_runs DROP CONSTRAINT agent_runs_child_session_id_fkey;
                 UPDATE agent_runs SET child_session_id = '51400000-0000-4000-8000-0000000000ee'
                 WHERE id = '{RUN}'"
            ),
            None,
        ),
        (
            "child bound elsewhere",
            format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                     status)
                 VALUES ('{OTHER_RUN}', '{HUB}', '{PARENT}', '{EXITS}', 'fixture', 'running');
                 UPDATE sessions SET agent_run_id = '{OTHER_RUN}' WHERE id = '{CHILD}'"
            ),
            None,
        ),
        (
            "generation 0",
            String::new(),
            Some(json!({"generation": 0, "turn_state": "terminal", "disposition": "completed"})),
        ),
        (
            "open turn",
            String::new(),
            Some(json!({"generation": 3, "turn_state": "open", "disposition": "completed"})),
        ),
        (
            "no disposition",
            String::new(),
            Some(json!({"generation": 3, "turn_state": "terminal"})),
        ),
    ];
    for (case, statements, turn) in cases {
        let hub = hub().await?;
        if !statements.is_empty() {
            sql(&hub, &statements).await?;
        }
        if let Some(turn) = turn {
            lifecycle(&hub, turn).await?;
        }
        let completion = Arc::new(Completion::default());

        assert_eq!(
            dead(&hub, &completion, false).await?,
            DeadTerminal::Ended(DIED.to_owned()),
            "{case}"
        );
        assert_eq!(completion.seen(), Vec::<Completed>::new(), "{case}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_last_turn_that_ended_without_completing_names_its_disposition() -> Result<()> {
    let hub = hub().await?;
    lifecycle(
        &hub,
        json!({"generation": 3, "turn_state": "terminal", "disposition": "ended_non_user"}),
    )
    .await?;
    let completion = Arc::new(Completion::default());

    assert_eq!(
        dead(&hub, &completion, false).await?,
        DeadTerminal::Ended(
            "agent exited after its last turn ended without completing (ended_non_user)".to_owned()
        )
    );
    assert_eq!(completion.seen(), Vec::<Completed>::new());
    Ok(())
}

/// The unsettled extra pass: a completion that left the run active fails it with Python's
/// text, unless a termination owner has recorded its action, which then owns the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsettled_completion_fails_unless_a_termination_owner_holds_the_run() -> Result<()> {
    let hub = hub().await?;
    let completion = Arc::new(Completion::default());
    assert_eq!(
        dead(&hub, &completion, true).await?,
        DeadTerminal::Ended(UNSETTLED.to_owned())
    );
    assert_eq!(completion.seen(), Vec::<Completed>::new());

    sql(
        &hub,
        &format!("UPDATE agent_runs SET pending_terminal_action = 'fail' WHERE id = '{RUN}'"),
    )
    .await?;
    assert_eq!(
        dead(&hub, &completion, true).await?,
        DeadTerminal::Completing
    );
    assert_eq!(
        completion.seen(),
        Vec::<Completed>::new(),
        "the owner completes it, not this pass"
    );
    Ok(())
}

/// A completion that fails fails no pass: the run, still active, has one more pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_completion_answers_completing() -> Result<()> {
    let hub = hub().await?;
    let completion = Arc::new(Completion {
        fails: true,
        ..Completion::default()
    });

    assert_eq!(
        dead(&hub, &completion, false).await?,
        DeadTerminal::Completing
    );
    assert_eq!(completion.seen().len(), 1);
    Ok(())
}

/// The run's terminal goes through the shared run terminals: with no terminal row nothing is
/// proven, and no host or group is reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_terminal_with_no_row_proves_nothing() -> Result<()> {
    let hub = hub().await?;
    let completion = Arc::new(Completion::default());
    let ports = ports(&hub, &completion);
    let terminal = ports.terminal(RUN, TERMINAL);

    let present: Result<Held<bool>, EffectFailure> = terminal.present(None).await;
    assert_eq!(
        present,
        Err(EffectFailure {
            code: "presence_unproven".to_owned(),
            stage: None,
        })
    );
    Ok(())
}
