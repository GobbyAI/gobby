//! The parked checks and the stored run outcome; the durable reads against the schema.

use std::cell::Cell;
use std::time::Duration;

use gobby_agents::completion_wait::DurableCompletion;
use gobby_agents::parked::{has_active_agent_wait, parked_on_completion};
use gobby_agents::run_outcome::get_run_outcome;
use gobby_agents::runs::RunReadError;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{HubGuard, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

const PARENT: Uuid = Uuid::from_u128(301);

struct Fixture {
    database: RunDatabase,
    _guard: HubGuard,
}

impl Fixture {
    fn new() -> Self {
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
        .expect("isolated migrated fixture");
        let fixture = Self {
            database,
            _guard: guard,
        };
        fixture.write(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'parked@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('60000000-0000-0000-0000-000000000001', 'parked',
                '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES
               ('10000000-0000-0000-0000-000000000001', 'parked');",
        );
        fixture.seed_session(PARENT);
        fixture
    }

    fn write(&self, statements: &str) {
        connect_readwrite_without_grant(self.database.url())
            .expect("fixture connection")
            .batch_execute(statements)
            .expect("fixture statements");
    }

    fn seed_session(&self, id: Uuid) {
        self.write(&format!(
            "INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{id}', 'parked-{id}', '60000000-0000-0000-0000-000000000001', 'codex',
                '10000000-0000-0000-0000-000000000001', {}, 'active');",
            id.as_u128()
        ));
    }

    /// Subscribes a new session to a run that the parent started.
    fn seed_wait(&self, session: Uuid, status: &str, reason: &str, metadata: &str) {
        let run = Uuid::from_u128(session.as_u128() + 1000);
        self.seed_session(session);
        self.write(&format!(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, terminal_reason,
                resume_metadata_json) VALUES
               ('{run}', '60000000-0000-0000-0000-000000000001', '{PARENT}', 'fixture', '',
                '{status}', NULLIF('{reason}', ''), NULLIF('{metadata}', '')::jsonb);
             INSERT INTO completion_subscribers (completion_id, session_id) VALUES
               ('{run}', '{session}');"
        ));
    }

    fn parked(&self, sessions: &[Uuid]) -> Vec<Result<bool, TransactionError>> {
        let pool = Pool::build(
            self.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-parked-check".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime")
            .block_on(async {
                let mut answers = Vec::new();
                for session in sessions {
                    answers.push(has_active_agent_wait(&pool, *session).await);
                }
                answers
            })
    }

    /// A run the parent started. An empty reason or metadata is stored as NULL.
    fn seed_run(&self, run: Uuid, status: &str, reason: &str, metadata: &str) {
        self.write(&format!(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, terminal_reason,
                resume_metadata_json) VALUES
               ('{run}', '60000000-0000-0000-0000-000000000001', '{PARENT}', 'fixture', '',
                '{status}', NULLIF('{reason}', ''), NULLIF('{metadata}', '')::jsonb);"
        ));
    }

    fn outcomes(&self, runs: &[Uuid]) -> Vec<Result<DurableCompletion, RunReadError>> {
        let pool = Pool::build(
            self.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-run-outcome".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime")
            .block_on(async {
                let mut answers = Vec::new();
                for run in runs {
                    answers.push(get_run_outcome(&pool, *run).await);
                }
                answers
            })
    }

    fn teardown(self) {
        self.database.teardown().expect("remove isolated fixture");
    }
}

/// The metadata of a daemon-stop original that a successor consumed.
fn consumed_by(successor: &str) -> String {
    format!(
        r#"{{"daemon_stop_resume_consumed_at": "2026-01-01T00:00:00Z",
            "daemon_stop_resume_consumed_by_run_id": "{successor}"}}"#
    )
}

/// A wait on a consumed daemon-stop original follows the successor chain and settles on the run
/// at its end, named in the result. A successor that cannot be found keeps the wait pending, and
/// a cycle is a read error (`_follow_daemon_resume_chain`,
/// `src/gobby/mcp_proxy/tools/agents_query_tools.py:117-135`).
#[test]
fn a_wait_follows_the_daemon_resume_chain() {
    let fixture = Fixture::new();
    let run = |id: u128| Uuid::from_u128(id);
    // One hop to a successful successor.
    fixture.seed_run(
        run(401),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(402).to_string()),
    );
    fixture.seed_run(run(402), "success", "", "");
    // Two hops to a successor that exited early.
    fixture.seed_run(
        run(411),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(412).to_string()),
    );
    fixture.seed_run(
        run(412),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(413).to_string()),
    );
    fixture.seed_run(run(413), "success", "early_exit", "");
    // A successor still running.
    fixture.seed_run(
        run(421),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(422).to_string()),
    );
    fixture.seed_run(run(422), "running", "", "");
    // A successor with no row, and a pointer that names no run id.
    fixture.seed_run(
        run(431),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(439).to_string()),
    );
    fixture.seed_run(
        run(441),
        "cancelled",
        "daemon_stop",
        &consumed_by("not-a-run"),
    );
    // A two-run cycle and a run naming itself.
    fixture.seed_run(
        run(451),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(452).to_string()),
    );
    fixture.seed_run(
        run(452),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(451).to_string()),
    );
    fixture.seed_run(
        run(461),
        "cancelled",
        "daemon_stop",
        &consumed_by(&run(461).to_string()),
    );
    let starts = [401, 411, 421, 431, 441, 451, 461].map(run);
    let answers = fixture.outcomes(&starts);
    fixture.teardown();
    let settled = |id: u128, status: &str| {
        Some(DurableCompletion::Settled(
            json!({"run_id": run(id).to_string(), "status": status}),
        ))
    };
    let expected = [
        settled(402, "success"),
        settled(413, "incomplete"),
        Some(DurableCompletion::Pending),
        Some(DurableCompletion::Pending),
        Some(DurableCompletion::Pending),
        None,
        None,
    ];
    for ((start, answer), expected) in starts.iter().zip(&answers).zip(expected) {
        match expected {
            Some(outcome) => assert_eq!(answer.as_ref().ok(), Some(&outcome), "{start}"),
            None => assert!(
                matches!(answer, Err(RunReadError::ResumeChain)),
                "{start}: {answer:?}"
            ),
        }
    }
}

/// Python: `src/gobby/storage/pipeline_subscribers.py:90-128` and
/// `src/gobby/storage/daemon_resume_keys.py:36-54`. An empty reason or metadata is stored as NULL.
#[test]
fn a_session_is_parked_while_its_subscribed_run_can_still_end() {
    const KEYS: [&str; 4] = [
        "daemon_stop_resume_consumed_at",
        "daemon_stop_orphan_reap_requested_at",
        "daemon_stop_orphan_reap_started_at",
        "daemon_stop_orphan_reaped_at",
    ];
    let mut cases: Vec<(&str, &str, String, bool)> = [
        ("queued", "", "", true),
        ("pending", "", "", true),
        ("running", "", "", true),
        ("success", "", "", false),
        ("error", "", "", false),
        ("timeout", "", "", false),
        ("cancelled", "", "", false),
        ("cancelled", "user_cancelled", "", false),
        ("error", "daemon_stop", "", false),
        ("cancelled", "daemon_stop", "", true),
        ("cancelled", "daemon_stop", "{}", true),
    ]
    .into_iter()
    .map(|(status, reason, metadata, parked)| (status, reason, metadata.to_owned(), parked))
    .collect();
    for key in KEYS {
        for (value, parked) in [("null", true), (r#""""#, true), (r#""2026-01-01""#, false)] {
            let metadata = format!(r#"{{"{key}": {value}}}"#);
            cases.push(("cancelled", "daemon_stop", metadata, parked));
        }
    }
    let fixture = Fixture::new();
    let mut sessions = Vec::new();
    for (id, (status, reason, metadata, _)) in (1000..).zip(&cases) {
        let session = Uuid::from_u128(id);
        fixture.seed_wait(session, status, reason, metadata);
        sessions.push(session);
    }
    // The parent started every run and subscribed to none.
    sessions.push(PARENT);
    let mut answers = fixture.parked(&sessions);
    fixture.teardown();
    let parent = answers.pop().expect("the parent's answer");
    for (answer, (status, reason, metadata, parked)) in answers.into_iter().zip(&cases) {
        let answer = answer.expect("parked check");
        assert_eq!(answer, *parked, "{status} {reason} {metadata}");
    }
    assert!(!parent.expect("parked check"));
}

#[test]
fn a_parked_check_that_cannot_read_is_an_error() {
    let fixture = Fixture::new();
    fixture.write("DROP TABLE completion_subscribers;");
    let answers = fixture.parked(&[PARENT]);
    fixture.teardown();
    assert!(matches!(answers[..], [Err(_)]), "{answers:?}");
}

/// A stagnation finding reads the in-memory waits, a tool loop finding marked as a passive wait
/// reads the durable subscriptions (a failed read is not parked), and no other finding is parked
/// or reads either source (`src/gobby/agents/lifecycle_monitor.py:705-721`).
#[tokio::test]
async fn parked_checks_durable_and_memory_sources() {
    let passive = json!({"passive_wait": true});
    let cases = [
        (
            "progress_stagnation",
            json!({}),
            true,
            Ok(false),
            (true, true, false),
        ),
        (
            "progress_stagnation",
            passive.clone(),
            false,
            Ok(true),
            (false, true, false),
        ),
        (
            "tool_loop",
            passive.clone(),
            false,
            Ok(true),
            (true, false, true),
        ),
        (
            "tool_loop",
            passive.clone(),
            true,
            Ok(false),
            (false, false, true),
        ),
        (
            "tool_loop",
            passive.clone(),
            true,
            Err(()),
            (false, false, true),
        ),
        (
            "tool_loop",
            json!({"passive_wait": "true"}),
            true,
            Ok(true),
            (false, false, false),
        ),
        (
            "tool_loop",
            json!({"passive_wait": false}),
            true,
            Ok(true),
            (false, false, false),
        ),
        (
            "tool_loop",
            Value::Null,
            true,
            Ok(true),
            (false, false, false),
        ),
        ("task_loop", passive, true, Ok(true), (false, false, false)),
    ];
    for (layer, details, memory, durable, expected) in cases {
        let memory_read = Cell::new(false);
        let durable_read = Cell::new(false);
        let parked = parked_on_completion(
            layer,
            &details,
            || {
                memory_read.set(true);
                memory
            },
            async {
                durable_read.set(true);
                durable
            },
        )
        .await;
        assert_eq!(
            (parked, memory_read.get(), durable_read.get()),
            expected,
            "{layer} {details}"
        );
    }
}
