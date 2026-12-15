mod support;

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::sweep::sweep_stale_claims;
use serde_json::{Value, json};
use tokio_postgres::Client;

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
        let released = sweep_stale_claims(&pool, now).await;
        assert!(released.is_ok(), "sweep must succeed: {released:?}");
        let count = u64::try_from(expected.iter().filter(|(case, _, _)| case.released).count())?;
        assert_eq!(released?, count);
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
        assert_eq!(sweep_stale_claims(&pool, now).await?, 0);
        assert_eq!(all_tasks(&client).await?, expected_all);
        assert_eq!(side_effects(&client).await?, history);
        Ok(())
    })
}
