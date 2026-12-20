mod support;

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::sweep::{
    HeldClaim, HeldClaimWarnings, RunSessionGuard, SweepOutcome, sweep_stale_claims,
};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use support::{PROJECT, with_database_url};

const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const FENCE: &str = "task-sweep-test";
const NOW: &str = "2026-12-07T12:00:00.123456+00:00";

struct Case {
    name: &'static str,
    status: &'static str,
    session_type: &'static str,
    variables: Value,
    labels: Value,
    closed: bool,
    escalated: bool,
    escalation_flag: bool,
    claimed: bool,
    released: bool,
}

impl Case {
    fn stale(name: &'static str) -> Self {
        Self {
            name,
            status: "expired",
            session_type: "terminal",
            variables: json!({}),
            labels: json!([]),
            closed: false,
            escalated: false,
            escalation_flag: false,
            claimed: true,
            released: true,
        }
    }

    fn kept(name: &'static str) -> Self {
        Self {
            released: false,
            ..Self::stale(name)
        }
    }
}

fn compact(stamp: &str) -> Value {
    json!({"handoff_compact_continue_pending": {"created_at": stamp}})
}

fn contested(cause: &str, stamp: &str) -> Value {
    json!({"contested_terminal_expiry": {"cause": cause, "created_at": stamp}})
}

fn operator_hold(actor: Value, reason: &str, stamp: &str) -> Value {
    json!({"operator_claim_hold": {"actor_session_id": actor, "reason": reason, "created_at": stamp}})
}

fn cases() -> Vec<Case> {
    // A missing owner is unrepresentable at commit under the intact
    // tasks_claimed_by_session_id_fkey (baseline.sql:5757).
    let recent = "2026-12-07T11:00:00.123456+00:00";
    let mut rows = vec![
        Case::stale("expired terminal owner"),
        Case {
            session_type: "web_chat",
            ..Case::stale("expired nonterminal owner")
        },
        Case {
            status: "completed",
            ..Case::stale("completed owner")
        },
        Case {
            variables: compact("2026-12-07T11:49:59.123456+00:00"),
            ..Case::stale("stale compact marker")
        },
        Case {
            variables: compact("2026-12-07T12:00:01.123456+00:00"),
            ..Case::stale("future compact marker")
        },
        Case {
            session_type: "web_chat",
            variables: contested("context_reuse", recent),
            ..Case::stale("nonterminal contested expiry")
        },
        Case {
            variables: contested("synthetic_unknown", recent),
            ..Case::stale("unknown contested cause")
        },
        Case {
            variables: contested("context_reuse", "2026-12-07T11:00:00+00:00"),
            ..Case::stale("contested stamp without fraction")
        },
        Case {
            variables: contested("context_reuse", "2026-12-07T12:00:00.123456+01:00"),
            ..Case::stale("contested stamp with non-UTC offset")
        },
        Case {
            variables: contested("context_reuse", "2026-12-06T11:59:59.123456+00:00"),
            ..Case::stale("expired contested stamp")
        },
        Case {
            variables: operator_hold(json!("synthetic-actor"), "", recent),
            ..Case::stale("empty operator hold reason")
        },
        Case {
            variables: operator_hold(json!(123), "fixture", recent),
            ..Case::stale("non-string operator hold actor")
        },
        Case {
            labels: json!(["live-session"]),
            ..Case::kept("live-session label")
        },
        Case {
            closed: true,
            ..Case::kept("closed task")
        },
        Case {
            escalated: true,
            ..Case::kept("escalation timestamp")
        },
        Case {
            escalation_flag: true,
            ..Case::kept("escalation flag")
        },
        Case {
            variables: compact("2026-12-07T11:59:00.123456+00:00"),
            ..Case::kept("fresh compact marker")
        },
        Case {
            variables: compact("2026-12-07T11:59:00+00:00"),
            ..Case::kept("fresh whole-second compact marker")
        },
        Case {
            variables: contested("context_reuse", recent),
            ..Case::kept("valid contested expiry")
        },
        Case {
            variables: operator_hold(json!("synthetic-actor"), "fixture", recent),
            ..Case::kept("valid operator hold")
        },
        Case {
            claimed: false,
            ..Case::kept("unclaimed task")
        },
    ];
    for status in [
        "active",
        "paused",
        "waiting",
        "idle",
        "interrupted",
        "awaiting_input",
        "awaiting_approval",
        "awaiting_handoff",
    ] {
        rows.push(Case {
            status,
            ..Case::kept(status)
        });
    }
    rows
}

async fn seed_case(client: &Client, case: &Case, seq: i32) -> Result<String> {
    let owner: String = client
        .query_one(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'claude', $3::text::uuid, $4, $5, $6)
             RETURNING id::text",
            &[&case.name, &MACHINE, &PROJECT, &seq, &case.status, &case.session_type],
        )
        .await?
        .get(0);
    let claimed_by = case.claimed.then_some(owner.as_str());
    let task: String = client
        .query_one(
            "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id,
                labels, closed_at, closed_reason, escalated_at, is_escalated, created_at, updated_at)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::integer, $3::integer::text, $4::text::uuid,
                $5, CASE WHEN $6 THEN TIMESTAMPTZ '2026-01-01 00:00:00+00' END,
                CASE WHEN $6 THEN 'done' END,
                CASE WHEN $7 THEN TIMESTAMPTZ '2026-01-01 00:00:00+00' END, $8,
                TIMESTAMPTZ '2026-01-01 00:00:00+00', TIMESTAMPTZ '2026-01-01 00:00:00+00')
             RETURNING id::text",
            &[&PROJECT, &case.name, &seq, &claimed_by, &case.labels, &case.closed, &case.escalated, &case.escalation_flag],
        )
        .await?
        .get(0);
    let mut variables = case.variables.clone();
    variables["fixture_unrelated"] = json!(["keep", 1]);
    if case.claimed {
        variables["active_task_id"] = json!(task);
        variables["claimed_tasks"] = json!({(&task): format!("#{seq}")});
        variables["task_claimed"] = json!(true);
        client.execute(
            "INSERT INTO session_tasks (session_id, task_id, action) VALUES ($1::text::uuid, $2::text::uuid, 'claimed')",
            &[&owner, &task],
        ).await?;
        client.execute(
            "INSERT INTO task_lifecycle_events (task_id, to_state, reason, by_actor) VALUES ($1::text::uuid, 'claim:started', 'fixture', 'fixture')",
            &[&task],
        ).await?;
    }
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&owner, &variables],
        )
        .await?;
    Ok(task)
}

async fn task_row(client: &Client, id: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT to_jsonb(t) FROM tasks t WHERE id=$1::text::uuid",
            &[&id],
        )
        .await?
        .get(0))
}

async fn side_effects(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'sessions', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]'::jsonb) FROM sessions s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action COLLATE \"C\"), '[]'::jsonb) FROM session_tasks s),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e))",
        &[],
    ).await?.get(0))
}

async fn all_tasks(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t",
            &[],
        )
        .await?
        .get(0))
}

#[test]
fn sweep_releases_stale_claims_without_touching_protected_or_historical_state() -> Result<()> {
    with_database_url(async |client, url| {
        client.execute(
            "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')",
            &[&FENCE],
        ).await?;
        client.execute(
            "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
             VALUES (gen_random_uuid(), 'task-sweep@example.invalid', 'task sweep', 'unused') RETURNING id)
             INSERT INTO machines (id, owner_user_id) SELECT $1::text::uuid, id FROM owner",
            &[&MACHINE],
        ).await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-sweep-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        let now: DateTime<Utc> = NOW.parse()?;
        let mut expected = Vec::new();
        for (index, case) in cases().into_iter().enumerate() {
            let seq = i32::try_from(index)? + 100;
            let id = seed_case(&client, &case, seq).await?;
            let before = task_row(&client, &id).await?;
            expected.push((case, id, before));
        }
        let history = side_effects(&client).await?;
        let before_all = all_tasks(&client).await?;
        let released = sweep_stale_claims(&pool, now, RunSessionGuard::Off).await;
        assert!(released.is_ok(), "sweep must succeed: {released:?}");
        let count = u64::try_from(expected.iter().filter(|(case, _, _)| case.released).count())?;
        assert_eq!(released?.released, count);
        let mut expected_all = before_all;
        for (case, id, mut before) in expected {
            let after = task_row(&client, &id).await?;
            if case.released {
                assert_ne!(
                    after["updated_at"], before["updated_at"],
                    "{} timestamp",
                    case.name
                );
                before["updated_at"] = after["updated_at"].clone();
                before["claimed_by_session_id"] = Value::Null;
                // The shared schema derives the bucket from the claim transition
                // (migration 477, tasks_state_bucket_au), as it does in Python.
                before["state_bucket"] = json!("open");
            }
            assert_eq!(after, before, "{}", case.name);
            let rows = expected_all.as_array_mut().expect("task snapshot array");
            let row = rows
                .iter_mut()
                .find(|row| row["id"] == id)
                .expect("seeded task in snapshot");
            *row = before;
        }
        assert_eq!(all_tasks(&client).await?, expected_all);
        assert_eq!(side_effects(&client).await?, history);
        assert_eq!(
            sweep_stale_claims(&pool, now, RunSessionGuard::Off)
                .await?
                .released,
            0
        );
        assert_eq!(all_tasks(&client).await?, expected_all);
        assert_eq!(side_effects(&client).await?, history);
        Ok(())
    })
}

// RED 5172 (#26002): the sweep leaves the claims of an agent run's sessions to run recovery.

const GUARD_APPLICATION: &str = "gobby-gdaemon-task-sweep-run-guard-test";
/// Two hours before `NOW`: past the hour after which a held claim is warned about.
const LONG_AGO: &str = "2026-12-07T10:00:00.000000+00:00";
/// Ten minutes before `NOW`: inside that hour.
const RECENTLY: &str = "2026-12-07T11:50:00.000000+00:00";

/// The fence, the machine and a parent session for runs; returns the sweep's pool.
async fn guard_setup(client: &Client, url: &str) -> Result<(Pool, Uuid)> {
    client.execute(
        "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')",
        &[&FENCE],
    ).await?;
    client.execute(
        "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
         VALUES (gen_random_uuid(), 'task-sweep@example.invalid', 'task sweep', 'unused') RETURNING id)
         INSERT INTO machines (id, owner_user_id) SELECT $1::text::uuid, id FROM owner",
        &[&MACHINE],
    ).await?;
    let parent = guard_session(client, "guard-parent", 90, "active", RECENTLY, None).await?;
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: GUARD_APPLICATION.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(FENCE, 1));
    Ok((pool, parent))
}

/// A terminal session last updated at `updated_at`, optionally naming its run.
async fn guard_session(
    client: &Client,
    name: &str,
    seq: i32,
    status: &str,
    updated_at: &str,
    agent_run_id: Option<Uuid>,
) -> Result<Uuid> {
    Ok(client
        .query_one(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status,
                session_type, agent_run_id, updated_at)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'claude', $3::text::uuid, $4, $5,
                'terminal', $6, $7::text::timestamptz)
             RETURNING id",
            &[&name, &MACHINE, &PROJECT, &seq, &status, &agent_run_id, &updated_at],
        )
        .await?
        .get(0))
}

/// An agent run of `parent` in `status`, with `child` as its child session.
async fn guard_run(
    client: &Client,
    parent: Uuid,
    child: Option<Uuid>,
    status: &str,
) -> Result<Uuid> {
    Ok(client
        .query_one(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, 'claude', $4, 'fixture')
             RETURNING id",
            &[&MACHINE, &parent, &child, &status],
        )
        .await?
        .get(0))
}

/// An open task claimed by `owner`.
async fn guard_task(client: &Client, name: &str, seq: i32, owner: Uuid) -> Result<Uuid> {
    Ok(client
        .query_one(
            "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id,
                created_at, updated_at)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::integer, $3::integer::text, $4,
                TIMESTAMPTZ '2026-01-01 00:00:00+00', TIMESTAMPTZ '2026-01-01 00:00:00+00')
             RETURNING id",
            &[&PROJECT, &name, &seq, &owner],
        )
        .await?
        .get(0))
}

async fn claimant(client: &Client, task: Uuid) -> Result<Option<Uuid>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
            &[&task],
        )
        .await?
        .get(0))
}

/// An expired session that is the child of a run in `status`, and the task it claims.
async fn run_child_claim(
    client: &Client,
    parent: Uuid,
    seq: i32,
    status: &str,
    updated_at: &str,
) -> Result<(Uuid, Uuid, Uuid)> {
    let session = guard_session(
        client,
        &format!("run-child-{seq}"),
        seq,
        "expired",
        updated_at,
        None,
    )
    .await?;
    let run = guard_run(client, parent, Some(session), status).await?;
    let task = guard_task(client, &format!("run-child-task-{seq}"), seq, session).await?;
    Ok((session, run, task))
}

/// An expired session that belongs to no run, and the task it claims.
async fn runless_claim(client: &Client, seq: i32) -> Result<(Uuid, Uuid)> {
    let session = guard_session(
        client,
        &format!("runless-{seq}"),
        seq,
        "expired",
        LONG_AGO,
        None,
    )
    .await?;
    let task = guard_task(client, &format!("runless-task-{seq}"), seq, session).await?;
    Ok((session, task))
}

/// A second connection that holds `task`'s row lock until it commits.
async fn lock_task(url: &str, task: Uuid) -> Result<Client> {
    let (locker, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(connection);
    locker.batch_execute("BEGIN").await?;
    locker
        .execute("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
        .await?;
    Ok(locker)
}

/// Returns once the sweep's connection waits on a row lock.
async fn sweep_waits_on_a_lock(client: &Client) -> Result<()> {
    for _ in 0..500 {
        let waiting: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1
                   AND wait_event_type = 'Lock')",
                &[&GUARD_APPLICATION],
            )
            .await?
            .get(0);
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::bail!("the sweep never waited on the task row")
}

/// Sweeps with the guard on while `locker` holds the task row; once the sweep waits, runs
/// `change` on `client` and lets the sweep go on.
async fn sweep_across(
    pool: &Pool,
    client: &Client,
    locker: Client,
    change: impl AsyncFnOnce(&Client) -> Result<()>,
) -> Result<SweepOutcome> {
    let now: DateTime<Utc> = NOW.parse()?;
    let (outcome, changed) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(sweep_stale_claims(pool, now, RunSessionGuard::On), async {
            sweep_waits_on_a_lock(client).await?;
            change(client).await?;
            locker.batch_execute("COMMIT").await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await?;
    changed?;
    Ok(outcome?)
}

#[test]
fn r26_guard_on_keeps_a_run_sessions_claim_and_releases_the_rest() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (session, _run, kept) =
            run_child_claim(&client, parent, 100, "error", LONG_AGO).await?;
        let (_, released) = runless_claim(&client, 101).await?;
        let outcome = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(
            claimant(&client, kept).await?,
            Some(session),
            "the run's claim stays"
        );
        assert_eq!(
            claimant(&client, released).await?,
            None,
            "the runless claim goes"
        );
        assert_eq!(outcome.released, 1);
        Ok(())
    })
}

#[test]
fn r27_guard_off_releases_a_run_sessions_claim_as_today() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (_, _run, run_task) = run_child_claim(&client, parent, 100, "error", LONG_AGO).await?;
        let (_, runless_task) = runless_claim(&client, 101).await?;
        let outcome = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::Off).await?;
        assert_eq!(claimant(&client, run_task).await?, None);
        assert_eq!(claimant(&client, runless_task).await?, None);
        assert_eq!(outcome.released, 2);
        assert_eq!(
            outcome.held,
            Vec::new(),
            "the guard holds nothing while it is off"
        );
        Ok(())
    })
}

#[test]
fn r28_a_run_bound_while_the_release_waits_keeps_the_claim() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (session, task) = runless_claim(&client, 100).await?;
        let locker = lock_task(&url, task).await?;
        let outcome = sweep_across(&pool, &client, locker, async |client| {
            guard_run(client, parent, Some(session), "running").await?;
            Ok(())
        })
        .await?;
        assert_eq!(
            claimant(&client, task).await?,
            Some(session),
            "a binding committed while the release waited for the task row keeps the claim"
        );
        assert_eq!(outcome.released, 0);
        Ok(())
    })
}

/// R28 on a pool with no write fence, which therefore keeps its connections' isolation default,
/// set here to REPEATABLE READ: the guarded release must still read after its lock wait.
#[test]
fn r28rr_a_run_bound_while_the_release_waits_keeps_the_claim_under_a_repeatable_read_default()
-> Result<()> {
    with_database_url(async |client, url| {
        let (_armed, parent) = guard_setup(&client, &url).await?;
        let separator = if url.contains('?') { '&' } else { '?' };
        let pool = Pool::build(
            &format!(
                "{url}{separator}options=-cdefault_transaction_isolation%3Drepeatable%5C%20read"
            ),
            PoolSettings {
                max_size: 2,
                application_name: GUARD_APPLICATION.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let isolation: String = pool
            .transaction(None, async |tx| {
                Ok::<_, anyhow::Error>(tx.query("SHOW transaction_isolation", &[]).await?[0].get(0))
            })
            .await?;
        assert_eq!(
            isolation, "repeatable read",
            "the pool's default is in force"
        );
        let (session, task) = runless_claim(&client, 100).await?;
        let locker = lock_task(&url, task).await?;
        let outcome = sweep_across(&pool, &client, locker, async |client| {
            guard_run(client, parent, Some(session), "running").await?;
            Ok(())
        })
        .await?;
        assert_eq!(
            claimant(&client, task).await?,
            Some(session),
            "a binding committed while the release waited keeps the claim under repeatable read"
        );
        assert_eq!(outcome.released, 0);
        Ok(())
    })
}

#[test]
fn r34_guard_on_keeps_the_claim_of_an_expired_session_whose_run_still_runs() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (session, _run, task) =
            run_child_claim(&client, parent, 100, "running", LONG_AGO).await?;
        let outcome = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(claimant(&client, task).await?, Some(session));
        assert_eq!(outcome.released, 0);
        Ok(())
    })
}

#[test]
fn r35s_an_operator_hold_set_while_the_release_waits_keeps_the_claim() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, _parent) = guard_setup(&client, &url).await?;
        let (session, task) = runless_claim(&client, 100).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, '{}'::jsonb)",
                &[&session],
            )
            .await?;
        let locker = lock_task(&url, task).await?;
        let hold = operator_hold(
            json!("operator-actor"),
            "operator keeps this claim",
            "2026-12-07T11:00:00.000000+00:00",
        );
        let outcome = sweep_across(&pool, &client, locker, async |client| {
            client
                .execute(
                    "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
                    &[&session, &hold],
                )
                .await?;
            Ok(())
        })
        .await?;
        assert_eq!(
            claimant(&client, task).await?,
            Some(session),
            "a hold committed while the release waited for the task row keeps the claim"
        );
        assert_eq!(outcome.released, 0);
        Ok(())
    })
}

#[test]
fn r37_a_parked_runs_claim_past_the_hour_is_held_and_warned_once() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (session, run, task) =
            run_child_claim(&client, parent, 100, "cancelled", LONG_AGO).await?;
        client
            .execute(
                "UPDATE agent_runs SET terminal_reason = 'daemon_stop' WHERE id = $1",
                &[&run],
            )
            .await?;
        let expected = vec![HeldClaim {
            task_id: task,
            session_id: session,
            run_id: run,
            run_status: "cancelled".to_owned(),
        }];
        let mut warnings = HeldClaimWarnings::default();
        let first = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(claimant(&client, task).await?, Some(session));
        assert_eq!(first.held, expected);
        assert_eq!(warnings.warn(&first.held), expected, "the first pass warns");
        let second = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(second.held, expected, "the claim is still held");
        assert_eq!(warnings.warn(&second.held), Vec::new(), "no second warning");
        Ok(())
    })
}

#[test]
fn r39g_guard_on_keeps_a_session_linked_to_its_run_only_by_agent_run_id() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let run = guard_run(&client, parent, None, "error").await?;
        let session = guard_session(
            &client,
            "linked-by-run-id",
            100,
            "expired",
            LONG_AGO,
            Some(run),
        )
        .await?;
        let task = guard_task(&client, "linked-by-run-id-task", 100, session).await?;
        let outcome = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(claimant(&client, task).await?, Some(session));
        assert_eq!(outcome.released, 0);
        Ok(())
    })
}

#[test]
fn r25w_an_ended_runs_unproven_claim_warns_once_after_the_hour() -> Result<()> {
    with_database_url(async |client, url| {
        let (pool, parent) = guard_setup(&client, &url).await?;
        let (old_session, old_run, old_task) =
            run_child_claim(&client, parent, 100, "error", LONG_AGO).await?;
        let (new_session, _new_run, new_task) =
            run_child_claim(&client, parent, 101, "error", RECENTLY).await?;
        let expected = vec![HeldClaim {
            task_id: old_task,
            session_id: old_session,
            run_id: old_run,
            run_status: "error".to_owned(),
        }];
        let mut warnings = HeldClaimWarnings::default();
        let first = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(claimant(&client, old_task).await?, Some(old_session));
        assert_eq!(claimant(&client, new_task).await?, Some(new_session));
        assert_eq!(
            first.held, expected,
            "only the claim held past the hour is reported"
        );
        assert_eq!(warnings.warn(&first.held), expected);
        let second = sweep_stale_claims(&pool, NOW.parse()?, RunSessionGuard::On).await?;
        assert_eq!(warnings.warn(&second.held), Vec::new(), "no second warning");
        Ok(())
    })
}
