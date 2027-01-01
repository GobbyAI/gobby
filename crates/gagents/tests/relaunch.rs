//! The relaunch transitions of parked runs, on a migrated database of each test's own.
//!
//! Python's rows are in `tests/storage/test_agent_resume.py`. A refusal row compares every
//! stored run, session, waiter and lease before and after the call.

use std::time::Duration;

use gobby_agents::runs::RunReadError;
use gobby_agents::runs::relaunch::{
    FinalizeRefusal, Finalized, Relaunch, RelaunchError, Rollback, count_failure, finalize, refuse,
    rollback_prepared,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "relaunch/reap.rs"]
mod reap;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const PARENT: Uuid = Uuid::from_u128(301);
/// A run no row seeds.
const NOBODY: Uuid = Uuid::from_u128(999_999);
const DEPLOYMENT: &str = "0123456789abcdef";

struct World {
    url: String,
    pool: Pool,
}

fn pool(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            // Three: the transition, a holder that blocks it, and a reader.
            max_size: 3,
            application_name: "gobby-gdaemon-relaunch-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("fixture pool")
}

fn fixture(test: impl AsyncFnOnce(&World)) {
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
    connect_readwrite_without_grant(database.url())
        .expect("seed connection")
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'relaunch@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'relaunch', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'relaunch');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'relaunch-parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');
             INSERT INTO deployment_runtime
               (deployment_token, fencing_epoch, grant_signing_secret) VALUES
               ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .expect("fixture rows");
    let world = World {
        url: database.url().to_owned(),
        pool: pool(database.url()).with_fence(WriteFence::new(DEPLOYMENT, 1)),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test(&world));
}

fn task_of(relaunch: Relaunch) -> Uuid {
    Uuid::from_u128(relaunch.original.as_u128() + 3000)
}

impl World {
    async fn sql(&self, statements: &str) {
        self.pool
            .get()
            .await
            .expect("seed connection")
            .batch_execute(statements)
            .await
            .expect("seed statements");
    }

    /// One JSON value, or null when the query answers no row.
    async fn json(&self, query: &str) -> Value {
        self.pool
            .get()
            .await
            .expect("read connection")
            .query_opt(query, &[])
            .await
            .expect("fixture query")
            .and_then(|row| row.get(0))
            .unwrap_or(Value::Null)
    }

    /// Every row a transition may write.
    async fn stored(&self) -> Value {
        self.json(
            "SELECT jsonb_build_object(
               'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM agent_runs r),
               'sessions', (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s),
               'waiters', (SELECT jsonb_agg(to_jsonb(c) ORDER BY completion_id, session_id)
                           FROM completion_subscribers c),
               'leases', (SELECT jsonb_agg(to_jsonb(m) ORDER BY task_id)
                          FROM task_dispatch_mutex m))",
        )
        .await
    }

    async fn metadata(&self, run: Uuid) -> Value {
        self.json(&format!(
            "SELECT resume_metadata_json FROM agent_runs WHERE id = '{run}'"
        ))
        .await
    }

    async fn session(&self, id: Uuid) -> Value {
        self.json(&format!(
            "SELECT jsonb_build_array(status, agent_run_id) FROM sessions WHERE id = '{id}'"
        ))
        .await
    }

    async fn waiters(&self, run: Uuid) -> Value {
        self.json(&format!(
            "SELECT COALESCE(jsonb_agg(session_id ORDER BY session_id), '[]'::jsonb)
             FROM completion_subscribers WHERE completion_id = '{run}'"
        ))
        .await
    }

    /// Seed scene `n`: a parked original with a task, and its session, still owned by it.
    async fn parked(&self, n: u128, metadata: &Value) -> Relaunch {
        let relaunch = Relaunch {
            original: Uuid::from_u128(10_000 + n),
            successor: Uuid::from_u128(11_000 + n),
            child_session: Uuid::from_u128(12_000 + n),
        };
        let Relaunch {
            original,
            child_session,
            ..
        } = relaunch;
        let task = task_of(relaunch);
        let seq = n + 10;
        self.sql(&format!(
            "INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{child_session}', '{child_session}', '{MACHINE}', 'codex', '{PROJECT}', {seq},
                'paused');
             INSERT INTO tasks (id, project_id, title, seq_num, path_cache) VALUES
               ('{task}', '{PROJECT}', 'relaunch {n}', {seq}, '{seq}');
             INSERT INTO agent_runs
               (id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
                terminal_reason, task_id, resume_metadata_json) VALUES
               ('{original}', '{MACHINE}', '{PARENT}', '{child_session}', 'fixture', '',
                'cancelled', 'daemon_stop', '{task}', '{metadata}'::jsonb);
             UPDATE sessions SET agent_run_id = '{original}' WHERE id = '{child_session}';"
        ))
        .await;
        relaunch
    }

    /// [`World::parked`] with a successor in `phase` that owns the session.
    async fn resumed(&self, n: u128, metadata: &Value, status: &str, phase: &str) -> Relaunch {
        let relaunch = self.parked(n, metadata).await;
        let Relaunch {
            original,
            successor,
            child_session,
        } = relaunch;
        let metadata = json!({
            "resumed_from_run_id": original,
            "daemon_stop_resume_phase": phase,
            "kept": "successor",
        });
        self.sql(&format!(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
                resume_metadata_json) VALUES
               ('{successor}', '{MACHINE}', '{PARENT}', '{child_session}', 'fixture', '',
                '{status}', '{metadata}'::jsonb);
             UPDATE sessions SET agent_run_id = '{successor}' WHERE id = '{child_session}';"
        ))
        .await;
        relaunch
    }

    async fn wait_for(&self, run: Uuid, session: Uuid) {
        self.sql(&format!(
            "INSERT INTO completion_subscribers (completion_id, session_id)
             VALUES ('{run}', '{session}');"
        ))
        .await;
    }

    async fn patch(&self, run: Uuid, metadata: &Value) {
        self.sql(&format!(
            "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
               || '{metadata}'::jsonb WHERE id = '{run}';"
        ))
        .await;
    }
}

/// The statements that give `relaunch`'s successor a credential issued by `machine`. Only
/// seeding uses the issuer role; they run inside a transaction.
fn issue(relaunch: Relaunch, execution: Uuid, machine: Uuid) -> String {
    format!(
        "SET LOCAL ROLE gobby_agent_issuer;
         INSERT INTO gobby_agent_auth.principal_bindings (
            role_name, owner_kind, managed_execution_id, agent_run_id, session_id, project_id,
            issuing_machine_id, expires_at, credential_generation, revocation_requested_at
         ) VALUES (
            'relaunch-fixture-{execution}', 'agent_run', '{execution}', '{}', '{}', '{PROJECT}',
            '{machine}', clock_timestamp() + interval '10 minutes', 1, clock_timestamp());",
        relaunch.successor, relaunch.child_session
    )
}

/// Run `transition` while another transaction holds the advisory key `key` (a SQL expression).
/// Once the transition waits for it, `meanwhile` runs in the holder, which then commits.
/// Answers whether the transition waited, and its result.
async fn behind<T>(
    world: &World,
    key: &str,
    meanwhile: &str,
    transition: impl Future<Output = T>,
) -> (bool, T) {
    let holder = world.pool.get().await.expect("holder connection");
    holder
        .batch_execute(&format!("BEGIN; SELECT pg_advisory_xact_lock({key});"))
        .await
        .expect("hold the key");
    let release = async {
        let mut waited = false;
        for _ in 0..100 {
            waited = world
                .json(
                    "SELECT to_jsonb(EXISTS (SELECT 1 FROM pg_locks
                       WHERE locktype = 'advisory' AND NOT granted
                         AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database())))",
                )
                .await
                == json!(true);
            if waited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        holder
            .batch_execute(&format!("{meanwhile} COMMIT;"))
            .await
            .expect("release the key");
        waited
    };
    let (answer, waited) = tokio::join!(transition, release);
    (waited, answer)
}

#[test]
fn refusing_a_parked_run_requests_its_reap_and_keeps_it_parked() {
    fixture(async |world| {
        let scene = world.parked(1, &json!({"kept": "original"})).await;
        // Older rows hold the metadata as JSON text.
        let text = world
            .parked(2, &json!(json!({"kept": "text"}).to_string()))
            .await;
        for (scene, kept) in [(scene, "original"), (text, "text")] {
            let refused = refuse(&world.pool, scene.original, scene.child_session, "gone").await;
            assert!(matches!(refused, Ok(true)), "{kept}: {refused:?}");
            let metadata = world.metadata(scene.original).await;
            assert_eq!(metadata["kept"], kept);
            assert!(
                metadata["daemon_stop_orphan_reap_requested_at"].is_string(),
                "{metadata}"
            );
            assert_eq!(
                world
                    .json(&format!(
                        "SELECT jsonb_build_array(status, terminal_reason, error)
                         FROM agent_runs WHERE id = '{}'",
                        scene.original
                    ))
                    .await,
                json!(["cancelled", "daemon_stop", "gone"])
            );
            let before = world.stored().await;
            let again = refuse(&world.pool, scene.original, scene.child_session, "again").await;
            assert!(matches!(again, Ok(false)), "{kept}: {again:?}");
            assert_eq!(world.stored().await, before, "{kept}");
        }
    });
}

#[test]
fn a_run_that_moved_on_is_not_refused() {
    fixture(async |world| {
        let control = world.parked(1, &json!({})).await;
        let refused = refuse(&world.pool, control.original, control.child_session, "gone").await;
        assert!(matches!(refused, Ok(true)), "{refused:?}");

        let mut scenes = Vec::new();
        for (n, key) in (2..).zip([
            "daemon_stop_resume_consumed_at",
            "daemon_stop_orphan_reap_started_at",
            "daemon_stop_orphan_reap_requested_at",
        ]) {
            scenes.push((key, world.parked(n, &json!({key: "2026-01-01"})).await));
        }
        let resumed = world
            .resumed(5, &json!({}), "running", "runtime_persisted")
            .await;
        scenes.push(("successor owns the session", resumed));
        let ended = world.parked(6, &json!({})).await;
        world
            .sql(&format!(
                "UPDATE agent_runs SET terminal_reason = 'user_cancelled' WHERE id = '{}';",
                ended.original
            ))
            .await;
        scenes.push(("ended for another reason", ended));
        let before = world.stored().await;
        for (case, scene) in scenes {
            let refused = refuse(&world.pool, scene.original, scene.child_session, "gone").await;
            assert!(matches!(refused, Ok(false)), "{case}: {refused:?}");
        }
        assert_eq!(world.stored().await, before);
    });
}

#[test]
fn finalizing_moves_session_and_waiters_once() {
    fixture(async |world| {
        for (n, (phase, status)) in (1..).zip([
            ("launch_requested", "paused"),
            ("runtime_persisted", "waiting"),
            ("runtime_persisted", "idle"),
            ("runtime_persisted", "active"),
        ]) {
            let scene = world
                .resumed(n, &json!({"kept": "original"}), "running", phase)
                .await;
            let Relaunch {
                original,
                successor,
                child_session,
            } = scene;
            world
                .sql(&format!(
                    "UPDATE sessions SET status = '{status}' WHERE id = '{child_session}';"
                ))
                .await;
            // The parent waits on both runs, the child on the original only.
            world.wait_for(original, PARENT).await;
            world.wait_for(original, child_session).await;
            world.wait_for(successor, PARENT).await;
            let subscribers = vec![PARENT, child_session];

            let first = finalize(&world.pool, scene).await.expect("hand-off");
            assert_eq!(
                first,
                Finalized {
                    subscribers: subscribers.clone(),
                    already_finalized: false,
                },
                "{phase} {status}"
            );
            assert_eq!(
                world.session(child_session).await,
                json!(["active", successor])
            );
            assert_eq!(world.waiters(original).await, json!([]));
            assert_eq!(world.waiters(successor).await, json!(subscribers));
            let consumed = world.metadata(original).await;
            assert_eq!(consumed["kept"], "original");
            assert_eq!(
                consumed["daemon_stop_resume_consumed_by_run_id"],
                json!(successor)
            );
            assert!(
                consumed["daemon_stop_resume_consumed_at"].is_string(),
                "{consumed}"
            );
            let finalized = world.metadata(successor).await;
            assert_eq!(finalized["kept"], "successor");
            assert_eq!(finalized["daemon_stop_resume_phase"], "finalized");
            assert!(
                finalized["daemon_stop_resume_finalized_at"].is_string(),
                "{finalized}"
            );
            assert_eq!(finalized.get("spawn_lease_run_id"), None);

            // A repeat answers the committed hand-off even after the session ended.
            world
                .sql(&format!(
                    "UPDATE sessions SET status = 'expired', agent_run_id = NULL
                     WHERE id = '{child_session}';"
                ))
                .await;
            let before = world.stored().await;
            let again = finalize(&world.pool, scene).await.expect("repeat");
            assert_eq!(
                again,
                Finalized {
                    subscribers,
                    already_finalized: true,
                }
            );
            assert_eq!(world.stored().await, before);
        }
    });
}

#[test]
fn finalizing_hands_the_spawn_lease_to_the_successor() {
    let rival = Uuid::from_u128(888_888);
    fixture(async |world| {
        for (n, (held, lease, successor_owns, recorded)) in (1..).zip([
            (true, None, true, true),
            (true, Some("- interval '1 hour'"), true, true),
            // A live rival keeps the lease; Python records the hand-off all the same.
            (true, Some("+ interval '10 minutes'"), false, true),
            (false, None, false, false),
        ]) {
            let scene = world
                .resumed(
                    n,
                    &json!({"daemon_stop_dispatch_lease_held": held}),
                    "running",
                    "runtime_persisted",
                )
                .await;
            let task = task_of(scene);
            if let Some(until) = lease {
                world
                    .sql(&format!(
                        "INSERT INTO task_dispatch_mutex
                           (task_id, lease_until, lease_holder, run_id, action_kind) VALUES
                           ('{task}', now() {until}, 'rival', '{rival}', 'spawn_agent');"
                    ))
                    .await;
            }
            finalize(&world.pool, scene).await.expect("hand-off");
            let stored = world
                .json(&format!(
                    "SELECT jsonb_build_array(run_id, lease_holder, action_kind,
                       lease_until BETWEEN now() + interval '9 minutes'
                                       AND now() + interval '11 minutes')
                     FROM task_dispatch_mutex WHERE task_id = '{task}'"
                ))
                .await;
            let successor = scene.successor;
            let expected = if successor_owns {
                json!([
                    successor,
                    format!("spawn-agent:resume:{successor}"),
                    "spawn_agent",
                    true
                ])
            } else if lease.is_some() {
                json!([rival, "rival", "spawn_agent", true])
            } else {
                Value::Null
            };
            assert_eq!(stored, expected, "held {held}, rival {lease:?}");
            assert_eq!(
                world.metadata(successor).await.get("spawn_lease_run_id"),
                recorded.then(|| json!(successor)).as_ref(),
                "held {held}, rival {lease:?}"
            );
        }
    });
}

#[test]
fn a_refused_hand_off_writes_nothing() {
    use FinalizeRefusal::*;
    let run = |run: &str, change: &str| format!("UPDATE agent_runs SET {change} WHERE id = {run};");
    let merge = |target: &str, patch: Value| {
        run(
            target,
            &format!("resume_metadata_json = resume_metadata_json || '{patch}'::jsonb"),
        )
    };
    let session = |change: &str| format!("UPDATE sessions SET {change} WHERE id = :child;");
    let cases = [
        (NotParked, run(":original", "status = 'success'")),
        (
            NotParked,
            run(":original", "terminal_reason = 'user_cancelled'"),
        ),
        (
            ForeignSuccessor,
            run(":successor", &format!("child_session_id = '{PARENT}'")),
        ),
        (SessionNotOwned, session("agent_run_id = :original")),
        (SessionTerminal, session("status = 'expired'")),
        (SessionTerminal, session("status = 'deleted'")),
        (
            Reaping,
            merge(
                ":original",
                json!({"daemon_stop_orphan_reap_started_at": "2026-01-01"}),
            ),
        ),
        (
            NotReferenced,
            merge(":successor", json!({"resumed_from_run_id": NOBODY})),
        ),
        (
            Consumed,
            merge(
                ":original",
                json!({"daemon_stop_resume_consumed_by_run_id": NOBODY}),
            ),
        ),
        (
            Consumed,
            merge(
                ":original",
                json!({"daemon_stop_resume_consumed_at": "2026-01-01"}),
            ),
        ),
        (
            Phase,
            merge(
                ":successor",
                json!({"daemon_stop_resume_phase": "prepared"}),
            ),
        ),
    ];
    fixture(async |world| {
        for (n, (expected, change)) in (1..).zip(cases) {
            let scene = world
                .resumed(
                    n,
                    &json!({"daemon_stop_dispatch_lease_held": true}),
                    "running",
                    "runtime_persisted",
                )
                .await;
            world.wait_for(scene.original, PARENT).await;
            world
                .sql(
                    &change
                        .replace(":original", &format!("'{}'", scene.original))
                        .replace(":successor", &format!("'{}'", scene.successor))
                        .replace(":child", &format!("'{}'", scene.child_session)),
                )
                .await;
            let before = world.stored().await;
            let answer = finalize(&world.pool, scene).await;
            assert!(
                matches!(&answer, Err(RelaunchError::Refused(refusal)) if *refusal == expected),
                "{change}: {answer:?}"
            );
            assert_eq!(world.stored().await, before, "{change}");
        }
        let scene = world
            .resumed(50, &json!({}), "running", "runtime_persisted")
            .await;
        let before = world.stored().await;
        for (expected, scene) in [
            (
                RunMissing,
                Relaunch {
                    original: NOBODY,
                    ..scene
                },
            ),
            (
                RunMissing,
                Relaunch {
                    successor: NOBODY,
                    ..scene
                },
            ),
            (
                SessionMissing,
                Relaunch {
                    child_session: NOBODY,
                    ..scene
                },
            ),
        ] {
            let answer = finalize(&world.pool, scene).await;
            assert!(
                matches!(&answer, Err(RelaunchError::Refused(refusal)) if *refusal == expected),
                "{expected:?}: {answer:?}"
            );
        }
        assert_eq!(world.stored().await, before);
    });
}

/// `sessions.agent_run_id` is ON DELETE SET NULL, so the session reads back as the original's
/// only if it was restored before the successor's row was deleted.
#[test]
fn rolling_back_a_prepared_successor_restores_the_original() {
    fixture(async |world| {
        for (n, (stored, expected)) in
            (1..).zip([(json!("waiting"), "waiting"), (Value::Null, "paused")])
        {
            let scene = world
                .resumed(n, &json!({"kept": "original"}), "pending", "prepared")
                .await;
            let Relaunch {
                original,
                successor,
                child_session,
            } = scene;
            world
                .patch(
                    successor,
                    &json!({"daemon_stop_resume_pre_bind_session_status": stored}),
                )
                .await;
            // Nobody would answer a waiter left on the deleted run.
            world.wait_for(original, PARENT).await;
            world.wait_for(successor, PARENT).await;
            world.wait_for(successor, child_session).await;
            let original_before = world.metadata(original).await;

            let answer = rollback_prepared(&world.pool, scene).await;
            assert!(matches!(answer, Ok(Rollback::RolledBack)), "{answer:?}");
            assert_eq!(
                world.session(child_session).await,
                json!([expected, original])
            );
            assert_eq!(world.metadata(successor).await, Value::Null);
            assert_eq!(world.metadata(original).await, original_before);
            assert_eq!(world.waiters(successor).await, json!([]));
            assert_eq!(
                world.waiters(original).await,
                json!([PARENT, child_session])
            );
        }
    });
}

#[test]
fn a_successor_that_moved_on_is_not_rolled_back() {
    fixture(async |world| {
        let control = world.resumed(1, &json!({}), "pending", "prepared").await;
        let answer = rollback_prepared(&world.pool, control).await;
        assert!(matches!(answer, Ok(Rollback::RolledBack)), "{answer:?}");

        let mut scenes = vec![
            (
                "launch requested",
                world
                    .resumed(2, &json!({}), "pending", "launch_requested")
                    .await,
            ),
            (
                "running",
                world.resumed(3, &json!({}), "running", "prepared").await,
            ),
        ];
        let other = world.resumed(4, &json!({}), "pending", "prepared").await;
        world
            .patch(other.successor, &json!({"resumed_from_run_id": NOBODY}))
            .await;
        scenes.push(("resumes another run", other));
        for (n, case, change) in [
            (5, "session not owned", "agent_run_id = NULL"),
            (6, "session expired", "status = 'expired'"),
        ] {
            let scene = world.resumed(n, &json!({}), "pending", "prepared").await;
            world
                .sql(&format!(
                    "UPDATE sessions SET {change} WHERE id = '{}';",
                    scene.child_session
                ))
                .await;
            world.wait_for(scene.successor, PARENT).await;
            scenes.push((case, scene));
        }
        scenes.push(("no successor", world.parked(7, &json!({})).await));
        let before = world.stored().await;
        for (case, scene) in scenes {
            let answer = rollback_prepared(&world.pool, scene).await;
            assert!(
                matches!(answer, Ok(Rollback::NotPrepared)),
                "{case}: {answer:?}"
            );
        }
        assert_eq!(world.stored().await, before);
    });
}

#[test]
fn a_successor_with_a_held_remote_stop_is_not_deleted() {
    fixture(async |world| {
        let scene = world.resumed(1, &json!({}), "pending", "prepared").await;
        world
            .patch(
                scene.successor,
                &json!({"remote_stop": {
                    "run_id": scene.successor,
                    "machine_id": MACHINE,
                    "terminal_id": NOBODY,
                    "attempt_generation": 1,
                    "expected_host_epoch": null,
                    "workspace_held": true,
                }}),
            )
            .await;
        let before = world.stored().await;
        let answer = rollback_prepared(&world.pool, scene).await;
        assert!(matches!(answer, Ok(Rollback::StopHeld)), "{answer:?}");
        assert_eq!(world.stored().await, before);
    });
}

/// The issuer takes the run's key before it reads the run, so a rollback behind it must see
/// the credential it commits. A requested revocation is not a finished one.
#[test]
fn a_successor_keeps_its_row_until_its_credentials_are_revoked() {
    fixture(async |world| {
        let scene = world.resumed(1, &json!({}), "pending", "prepared").await;
        let execution = Uuid::from_u128(777_777);
        let before = world.stored().await;
        let (waited, answer) = behind(
            world,
            &format!("hashtextextended('{}', 0)", scene.successor),
            &issue(scene, execution, MACHINE),
            rollback_prepared(&world.pool, scene),
        )
        .await;
        assert!(
            waited,
            "the rollback must wait for the run's key: {answer:?}"
        );
        assert!(
            matches!(&answer, Ok(Rollback::CredentialsLeft(left)) if *left == [execution]),
            "{answer:?}"
        );
        assert_eq!(world.stored().await, before);

        world
            .sql(
                "BEGIN; SET LOCAL ROLE gobby_agent_issuer;
                 UPDATE gobby_agent_auth.principal_bindings SET revoked_at = clock_timestamp();
                 COMMIT;",
            )
            .await;
        let answer = rollback_prepared(&world.pool, scene).await;
        assert!(matches!(answer, Ok(Rollback::RolledBack)), "{answer:?}");
    });
}

/// Deleting the run would leave the other machine's credential valid with no run to revoke it by.
#[test]
fn a_successor_keeps_its_row_while_another_machine_s_credential_stands() {
    fixture(async |world| {
        let elsewhere = Uuid::from_u128(202);
        let execution = Uuid::from_u128(777_778);
        let scene = world.resumed(1, &json!({}), "pending", "prepared").await;
        world
            .sql(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES
                   ('{elsewhere}', 'elsewhere', '50000000-0000-0000-0000-000000000001');
                 BEGIN; {} COMMIT;",
                issue(scene, execution, elsewhere)
            ))
            .await;
        let before = world.stored().await;
        let answer = rollback_prepared(&world.pool, scene).await;
        assert!(
            matches!(&answer, Ok(Rollback::CredentialsLeft(left)) if *left == [execution]),
            "{answer:?}"
        );
        assert_eq!(world.stored().await, before);
    });
}

#[test]
fn a_failure_count_starts_at_zero_unless_it_is_a_whole_number() {
    const KEY: &str = "daemon_stop_resume_failure_count";
    fixture(async |world| {
        for (n, (stored, expected)) in (1..).zip([
            (json!({"kept": true}), 1),
            (json!({"kept": true, KEY: "many"}), 1),
            (json!({"kept": true, KEY: -1}), 1),
            (json!({"kept": true, KEY: 2}), 3),
            (json!({"kept": true, KEY: "4"}), 5),
        ]) {
            let run = world.parked(n, &stored).await.original;
            let count = count_failure(&world.pool, run).await.expect("count");
            assert_eq!(count, expected, "{stored}");
            assert_eq!(
                world.metadata(run).await,
                json!({"kept": true, KEY: expected}),
                "{stored}"
            );
        }
        let missing = count_failure(&world.pool, NOBODY).await;
        assert!(
            matches!(missing, Err(RelaunchError::RunMissing(run)) if run == NOBODY),
            "{missing:?}"
        );
    });
}

/// Unreadable metadata may hold a remote stop, so nothing overwrites it.
#[test]
fn unreadable_metadata_is_an_error_and_stays() {
    fixture(async |world| {
        let scene = world.resumed(1, &json!({}), "pending", "prepared").await;
        let parked = world.parked(2, &json!("not json")).await;
        world
            .sql(&format!(
                "UPDATE agent_runs SET resume_metadata_json = '\"not json\"'::jsonb
                 WHERE id = '{}';",
                scene.successor
            ))
            .await;
        let before = world.stored().await;
        let errors = [
            refuse(&world.pool, parked.original, parked.child_session, "gone")
                .await
                .err(),
            finalize(&world.pool, scene).await.err(),
            rollback_prepared(&world.pool, scene).await.err(),
            count_failure(&world.pool, parked.original).await.err(),
        ];
        for (transition, error) in ["refuse", "finalize", "rollback", "count"]
            .iter()
            .zip(errors)
        {
            assert!(
                matches!(
                    error,
                    Some(RelaunchError::Read(RunReadError::Decode {
                        column: "resume_metadata_json"
                    }))
                ),
                "{transition}: {error:?}"
            );
        }
        assert_eq!(world.stored().await, before);
    });
}

/// Python's daemon takes the same key, so the two never change one hand-off at once.
#[test]
fn every_transition_waits_for_the_original_s_resume_key() {
    fixture(async |world| {
        let parked = world.parked(1, &json!({})).await;
        let launched = world
            .resumed(2, &json!({}), "running", "runtime_persisted")
            .await;
        let prepared = world.resumed(3, &json!({}), "pending", "prepared").await;
        let key = |scene: Relaunch| format!("hashtext('daemon-resume:{}')", scene.original);
        let pool = &world.pool;
        let (waited, answer) = behind(
            world,
            &key(parked),
            "",
            refuse(pool, parked.original, parked.child_session, "gone"),
        )
        .await;
        assert!(waited && matches!(answer, Ok(true)), "refuse: {answer:?}");
        let (waited, answer) = behind(world, &key(launched), "", finalize(pool, launched)).await;
        assert!(waited && answer.is_ok(), "finalize: {answer:?}");
        let (waited, answer) =
            behind(world, &key(prepared), "", rollback_prepared(pool, prepared)).await;
        assert!(
            waited && matches!(answer, Ok(Rollback::RolledBack)),
            "rollback: {answer:?}"
        );
        let (waited, answer) = behind(
            world,
            &key(parked),
            "",
            count_failure(pool, parked.original),
        )
        .await;
        assert!(waited && matches!(answer, Ok(1)), "count: {answer:?}");
    });
}

#[test]
fn no_transition_writes_without_the_write_fence() {
    fixture(async |world| {
        let parked = world.parked(1, &json!({})).await;
        let launched = world
            .resumed(2, &json!({}), "running", "runtime_persisted")
            .await;
        let prepared = world.resumed(3, &json!({}), "pending", "prepared").await;
        let before = world.stored().await;
        let unarmed = pool(&world.url);
        let revoked = pool(&world.url).with_fence(WriteFence::new(DEPLOYMENT, 1));
        revoked.revoke_fence();
        for (pool, stale) in [(&unarmed, false), (&revoked, true)] {
            let errors = [
                refuse(pool, parked.original, parked.child_session, "gone")
                    .await
                    .err(),
                finalize(pool, launched).await.err(),
                rollback_prepared(pool, prepared).await.err(),
                count_failure(pool, parked.original).await.err(),
            ];
            for (transition, error) in ["refuse", "finalize", "rollback", "count"]
                .iter()
                .zip(errors)
            {
                let refused = match &error {
                    Some(RelaunchError::Read(RunReadError::Transaction(error))) => match error {
                        TransactionError::Unfenced => !stale,
                        TransactionError::Stale(_) => stale,
                        _ => false,
                    },
                    _ => false,
                };
                assert!(refused, "{transition}, stale {stale}: {error:?}");
            }
        }
        assert_eq!(world.stored().await, before);
    });
}
