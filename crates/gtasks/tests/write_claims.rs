mod support;

use std::time::Duration;

use anyhow::{Result, ensure};
use axum::http::Request;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::family::TasksFamily;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::claims::{
    Claim, ClaimMode, ClaimPath, ObserverLinkAction, claim_lineage_task, claim_task,
    link_session_task, release_task_claim,
};
use gobby_tasks::write::transitions::{de_escalate_task, escalate_task, reopen_task};
use gobby_test_support::hub_guard::database_url_for_tests;
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use support::{BLOCKED, CHILD, PROJECT, ROOT, with_database_url};

const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const FIRST: &str = "40000000-0000-4000-8000-000000000001";
const SECOND: &str = "40000000-0000-4000-8000-000000000002";
const PIPELINE: &str = "40000000-0000-4000-8000-000000000003";
const FENCE: &str = "task-claim-test";

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

fn with_claims(test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client.execute(
            "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')", &[&FENCE]
        ).await?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'task-claim@example.invalid', 'task claim', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{FIRST}', 'first', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                    ('{SECOND}', 'second', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                    ('{PIPELINE}', 'pipeline', '{MACHINE}', 'pipeline', '{PROJECT}', 3, 'active')"
            ))
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-claim-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(client, pool).await
    })
}

fn claim<'a>(task: &'a str, session: &'a str, mode: ClaimMode<'a>) -> Claim<'a> {
    Claim {
        task_id: task,
        session_id: session,
        mode,
        path: ClaimPath::Agent,
        handed: false,
    }
}

async fn snapshot(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'tasks', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t),
          'sessions', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]'::jsonb) FROM sessions s),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action), '[]'::jsonb) FROM session_tasks s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e))",
        &[],
    ).await?.get(0))
}

async fn owner(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

async fn variables(client: &Client, session: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id=$1::text::uuid",
            &[&session],
        )
        .await?
        .get(0))
}

async fn links(client: &Client, task: &str) -> Result<Value> {
    Ok(client.query_one(
        "SELECT COALESCE(jsonb_agg(jsonb_build_array(session_id, action) ORDER BY session_id, action COLLATE \"C\"), '[]'::jsonb)
         FROM session_tasks WHERE task_id=$1::text::uuid", &[&task]
    ).await?.get(0))
}

async fn set_edits(client: &Client, value: Value) -> Result<()> {
    client
        .execute(
            "INSERT INTO session_variables(session_id, variables) VALUES ($1::text::uuid, $2)
         ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&FIRST, &value],
        )
        .await?;
    Ok(())
}

async fn seed_claim(client: &Client) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id=$1::text::uuid WHERE id=$2::text::uuid",
            &[&FIRST, &ROOT],
        )
        .await?;
    client.execute("INSERT INTO session_tasks(session_id, task_id, action) VALUES ($1::text::uuid, $2::text::uuid, 'claimed')", &[&FIRST, &ROOT]).await?;
    set_edits(client, json!({"active_task_id": ROOT, "task_claimed": true, "claimed_tasks": {(ROOT): "#1"}, "task_has_commits": true, "task_edited_files": {(ROOT): ["synthetic.rs"]}})).await
}

#[test]
fn claim_and_transfer_require_live_authority() -> Result<()> {
    with_claims(async |client, pool| {
        let first = claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await?;
        assert_eq!(first["title"], "fox trail");
        assert_eq!(first["claimed_by_session_id"], FIRST);
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        let selected = variables(&client, FIRST).await?;
        assert_eq!(selected["claimed_tasks"], json!({(ROOT): "#1"}));
        assert_eq!(selected["active_task_id"], ROOT);
        assert_eq!(selected["task_claimed"], true);
        assert_eq!(links(&client, ROOT).await?, json!([[FIRST, "claimed"]]));

        let before = snapshot(&client).await?;
        let refused = claim_task(&pool, &claim(ROOT, SECOND, ClaimMode::Guarded)).await;
        assert!(
            matches!(refused, Err(WriteError::AlreadyClaimed { ref task_id, ref claimed_by }) if task_id == ROOT && claimed_by == FIRST),
            "guarded claim did not report current owner: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        let stale = claim_task(
            &pool,
            &claim(ROOT, SECOND, ClaimMode::ExpectedOwner(PIPELINE)),
        )
        .await;
        assert!(
            matches!(stale, Err(WriteError::AlreadyClaimed { ref claimed_by, .. }) if claimed_by == FIRST),
            "expected-owner mismatch: {stale:?}"
        );
        assert_eq!(snapshot(&client).await?, before);

        let mut transfer = claim(ROOT, SECOND, ClaimMode::ExpectedOwner(FIRST));
        transfer.handed = true;
        claim_task(&pool, &transfer).await?;
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(SECOND));
        let prior = variables(&client, FIRST).await?;
        assert_eq!(prior["claimed_tasks"], json!({}));
        assert_eq!(prior["task_claimed"], false);
        assert_eq!(prior["active_task_id"], Value::Null);
        assert_eq!(variables(&client, SECOND).await?["active_task_id"], ROOT);
        assert_eq!(
            links(&client, ROOT).await?,
            json!([
                [FIRST, "claimed"],
                [SECOND, "claim_handed"],
                [SECOND, "claimed"]
            ])
        );

        // Same-owner reselection retains one history row. An explicitly authorized force
        // takeover moves the projection even if the prior owner remains active.
        claim_task(&pool, &claim(ROOT, SECOND, ClaimMode::Guarded)).await?;
        claim_task(
            &pool,
            &Claim {
                path: ClaimPath::Http,
                ..claim(ROOT, FIRST, ClaimMode::Force)
            },
        )
        .await?;
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        assert_eq!(variables(&client, SECOND).await?["task_claimed"], false);
        release_task_claim(&pool, ROOT).await?;
        assert_eq!(owner(&client, ROOT).await?, None);
        assert_eq!(
            variables(&client, FIRST).await?["active_task_id"],
            Value::Null
        );
        assert_eq!(client.query_one("SELECT count(*) FROM session_tasks WHERE task_id=$1::text::uuid AND action='claimed'", &[&ROOT]).await?.get::<_, i64>(0), 2);
        assert_eq!(client.query_one("SELECT count(*) FROM task_lifecycle_events WHERE task_id=$1::text::uuid AND to_state='claim:started'", &[&ROOT]).await?.get::<_, i64>(0), 1);
        Ok(())
    })
}

#[test]
fn observer_lineage_claim_compares_the_exact_owner() -> Result<()> {
    with_claims(async |client, pool| {
        claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await?;

        client
            .execute(
                "UPDATE sessions SET parent_session_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&PIPELINE, &SECOND],
            )
            .await?;
        let task_id = ROOT.parse()?;
        let prior = FIRST.parse()?;
        let successor = SECOND.parse()?;
        let repaired = claim_lineage_task(&pool, task_id, successor, prior).await;
        assert!(
            matches!(repaired, Ok(true)),
            "the observed owner still holds the task, so lineage repair transfers it: {repaired:?}"
        );
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(SECOND));
        assert_eq!(
            variables(&client, FIRST).await?["active_task_id"],
            Value::Null
        );
        assert_eq!(variables(&client, SECOND).await?["active_task_id"], ROOT);
        assert_eq!(
            links(&client, ROOT).await?,
            json!([[FIRST, "claimed"], [SECOND, "claimed"]])
        );

        let after = snapshot(&client).await?;
        assert!(!claim_lineage_task(&pool, task_id, successor, prior).await?);
        assert!(!claim_lineage_task(&pool, CHILD.parse()?, successor, prior).await?);
        assert!(!claim_lineage_task(&pool, Uuid::nil(), successor, prior).await?);
        assert_eq!(snapshot(&client).await?, after);

        client
            .execute(
                "UPDATE tasks SET is_escalated = TRUE WHERE id = $1",
                &[&task_id],
            )
            .await?;
        let escalated = snapshot(&client).await?;
        assert!(!claim_lineage_task(&pool, task_id, prior, successor).await?);
        assert_eq!(snapshot(&client).await?, escalated);
        Ok(())
    })
}

#[test]
fn observer_session_task_links_are_typed_and_idempotent() -> Result<()> {
    with_claims(async |client, pool| {
        let task_id = ROOT.parse()?;
        let session_id = FIRST.parse()?;
        link_session_task(&pool, session_id, task_id, ObserverLinkAction::WorkedOn).await?;
        assert_eq!(
            links(&client, ROOT).await?,
            json!([[FIRST, "worked_on"]]),
            "the worked-on action writes a session-task link"
        );
        link_session_task(&pool, session_id, task_id, ObserverLinkAction::Claimed).await?;
        assert_eq!(
            links(&client, ROOT).await?,
            json!([[FIRST, "claimed"], [FIRST, "worked_on"]])
        );
        assert_eq!(owner(&client, ROOT).await?, None);

        let after = snapshot(&client).await?;
        link_session_task(&pool, session_id, task_id, ObserverLinkAction::Claimed).await?;
        link_session_task(&pool, session_id, task_id, ObserverLinkAction::WorkedOn).await?;
        assert_eq!(snapshot(&client).await?, after);
        Ok(())
    })
}

#[test]
fn concurrent_guarded_claim_has_one_winner() -> Result<()> {
    with_claims(async |client, pool| {
        let left = claim(ROOT, FIRST, ClaimMode::Guarded);
        let right = claim(ROOT, SECOND, ClaimMode::Guarded);
        let (left, right) = tokio::join!(claim_task(&pool, &left), claim_task(&pool, &right));
        let winner = match (&left, &right) {
            (Ok(_), Err(WriteError::AlreadyClaimed { claimed_by, .. })) if claimed_by == FIRST => {
                FIRST
            }
            (Err(WriteError::AlreadyClaimed { claimed_by, .. }), Ok(_)) if claimed_by == SECOND => {
                SECOND
            }
            _ => anyhow::bail!("expected one winner and one conflict: {left:?}, {right:?}"),
        };
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(winner));
        assert_eq!(links(&client, ROOT).await?, json!([[winner, "claimed"]]));
        Ok(())
    })
}

#[test]
fn release_preserves_claim_history_and_edit_attribution() -> Result<()> {
    with_claims(async |client, pool| {
        seed_claim(&client).await?;
        release_task_claim(&pool, ROOT).await?;
        assert_eq!(owner(&client, ROOT).await?, None);
        assert_eq!(links(&client, ROOT).await?, json!([[FIRST, "claimed"]]));
        let vars = variables(&client, FIRST).await?;
        assert_eq!(vars["claimed_tasks"], json!({}));
        assert_eq!(vars["active_task_id"], Value::Null);
        assert_eq!(vars["task_claimed"], false);
        assert_eq!(vars["task_has_commits"], false);
        assert_eq!(vars["task_edited_files"], json!({(ROOT): ["synthetic.rs"]}));
        Ok(())
    })
}

#[test]
fn closed_task_claim_refuses_without_delta() -> Result<()> {
    with_claims(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET closed_at=now(), closed_reason='done' WHERE id=$1::text::uuid",
                &[&ROOT],
            )
            .await?;
        set_edits(
            &client,
            json!({"session_unclaimed_edits": {"/synthetic": {"file.rs": {"digest": "fixture"}}}}),
        )
        .await?;
        let before = snapshot(&client).await?;
        let refused = claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await;
        assert!(
            matches!(refused, Err(WriteError::TaskClosed(ref id)) if id == ROOT),
            "closed claim: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

#[test]
fn pipeline_descendant_claim_still_requires_edit_adoption() -> Result<()> {
    with_claims(async |client, pool| {
        client
            .execute(
                "UPDATE sessions SET parent_session_id=$1::text::uuid WHERE id=$2::text::uuid",
                &[&PIPELINE, &FIRST],
            )
            .await?;
        set_edits(
            &client,
            json!({"session_unclaimed_edits": {"/synthetic": {"file.rs": {"digest": "fixture"}}}}),
        )
        .await?;
        let before = snapshot(&client).await?;
        let refused = claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await;
        assert!(
            matches!(refused, Err(WriteError::UnadoptedEdits { ref session_id }) if session_id == FIRST),
            "unadopted edits must stay intact for a pipeline descendant: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

#[test]
fn unadopted_edits_refuse_native_claim() -> Result<()> {
    with_claims(async |client, pool| {
        set_edits(
            &client,
            json!({"session_unclaimed_edits": {"/synthetic": {"file.rs": {"digest": "fixture"}}}}),
        )
        .await?;
        let before = snapshot(&client).await?;
        let refused = claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await;
        assert!(
            matches!(refused, Err(WriteError::UnadoptedEdits { ref session_id }) if session_id == FIRST),
            "unadopted edits must stay intact: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        for empty in [
            json!({}),
            json!({"session_unclaimed_edits": null}),
            json!({"session_unclaimed_edits": "bad"}),
            json!({"session_unclaimed_edits": {"/empty": {}, "/malformed": null}}),
        ] {
            set_edits(&client, empty).await?;
            claim_task(&pool, &claim(ROOT, FIRST, ClaimMode::Guarded)).await?;
            let vars = variables(&client, FIRST).await?;
            assert_eq!(vars.get("session_unclaimed_edits"), Some(&Value::Null));
        }
        Ok(())
    })
}

#[test]
fn lifecycle_transitions_preserve_state_and_links() -> Result<()> {
    with_claims(async |client, pool| {
        seed_claim(&client).await?;
        let prior = variables(&client, FIRST).await?;
        let escalated =
            escalate_task(&pool, ROOT, "needs review", Some("fixture override")).await?;
        assert_eq!(escalated["is_escalated"], true);
        assert_eq!(escalated["escalation_reason"], "needs review");
        assert_eq!(escalated["validation_override_reason"], "fixture override");
        assert_eq!(owner(&client, ROOT).await?, None);
        assert_eq!(variables(&client, FIRST).await?, prior);
        assert_eq!(links(&client, ROOT).await?, json!([[FIRST, "claimed"]]));
        let before = snapshot(&client).await?;
        let refused = escalate_task(&pool, ROOT, "duplicate", None).await;
        assert!(
            matches!(refused, Err(WriteError::AlreadyEscalated(ref id)) if id == ROOT),
            "repeat escalation: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);

        Ok(())
    })
}

#[test]
fn de_escalation_keeps_current_claim() -> Result<()> {
    with_claims(async |client, pool| {
        seed_claim(&client).await?;
        client.execute("UPDATE tasks SET is_escalated=true, escalated_at=now(), escalation_reason='needs review', validation_override_reason='fixture override' WHERE id=$1::text::uuid", &[&ROOT]).await?;
        let prior = variables(&client, FIRST).await?;
        let clear = de_escalate_task(&pool, ROOT, "resolved").await?;
        assert_eq!(clear["is_escalated"], false);
        assert_eq!(clear["escalation_reason"], Value::Null);
        assert_eq!(clear["description"], "De-escalated: resolved");
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        assert_eq!(variables(&client, FIRST).await?, prior);
        assert_eq!(links(&client, ROOT).await?, json!([[FIRST, "claimed"]]));
        assert_eq!(clear["validation_override_reason"], "fixture override");
        let before = snapshot(&client).await?;
        let refused = de_escalate_task(&pool, ROOT, "again").await;
        assert!(
            matches!(refused, Err(WriteError::Invalid(ref message)) if message == &format!("Task {ROOT} is not escalated")),
            "repeat de-escalation: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

#[test]
fn reopen_clears_closed_child_and_ancestor() -> Result<()> {
    with_claims(async |client, pool| {
        client.execute("UPDATE tasks SET closed_at=now(), closed_reason='done' WHERE id IN ($1::text::uuid, $2::text::uuid)", &[&ROOT, &CHILD]).await?;
        let opened = reopen_task(&pool, CHILD, None).await?;
        assert_eq!(opened["closed_at"], Value::Null);
        assert_eq!(opened["closed_reason"], Value::Null);
        assert_eq!(client.query_one("SELECT count(*) FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid) AND (closed_at IS NOT NULL OR closed_reason IS NOT NULL)", &[&ROOT, &CHILD]).await?.get::<_, i64>(0), 0);
        let before = snapshot(&client).await?;
        let refused = reopen_task(&pool, CHILD, None).await;
        assert!(
            matches!(refused, Err(WriteError::Invalid(ref message)) if message.contains("already open")),
            "repeat reopen: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

/// Python stamps each reopened row as it writes it: the task, then its closed ancestors,
/// nearest first (`reopen_task` and `clear_closure_in_txn`, storage/tasks/_transitions.py).
#[test]
fn reopen_stamps_the_task_then_each_ancestor_nearest_first() -> Result<()> {
    database_url_for_tests()?;
    with_claims(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET parent_task_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&BLOCKED, &ROOT],
            )
            .await?;
        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                 WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
                &[&CHILD, &ROOT, &BLOCKED],
            )
            .await?;
        reopen_task(&pool, CHILD, None).await?;
        let row = client
            .query_one(
                "SELECT child.updated_at < parent.updated_at,
                        parent.updated_at < grandparent.updated_at,
                        concat_ws(', ', child.updated_at, parent.updated_at,
                                  grandparent.updated_at)
                 FROM tasks child
                 JOIN tasks parent ON parent.id = child.parent_task_id
                 JOIN tasks grandparent ON grandparent.id = parent.parent_task_id
                 WHERE child.id = $1::text::uuid
                   AND grandparent.closed_at IS NULL AND parent.closed_at IS NULL",
                &[&CHILD],
            )
            .await?;
        let order: (bool, bool) = (row.get(0), row.get(1));
        ensure!(
            order == (true, true),
            "child, parent, grandparent stamps: {}",
            row.get::<_, String>(2)
        );
        Ok(())
    })
}

fn no_task_native_route(operation: &str) -> Result<()> {
    let (parts, ()) = Request::builder()
        .method("POST")
        .uri(format!("/api/tasks/{ROOT}/{operation}"))
        .body(())?
        .into_parts();
    ensure!(
        !RouteFamily::<()>::claims(&TasksFamily::new(), &parts),
        "{operation} must remain on Python"
    );
    Ok(())
}

#[test]
fn only_bound_http_claim_sends_assignment() -> Result<()> {
    for operation in ["claim", "delegate"] {
        no_task_native_route(operation)?;
    }
    let success = recording!("tasks_http_claim_ok");
    let sent = success["db_delta"]
        .as_array()
        .unwrap()
        .iter()
        .find(|table| table["table"] == "inter_session_messages")
        .unwrap();
    assert_eq!(sent["recorded"]["added"].as_array().unwrap().len(), 1);
    assert_eq!(
        sent["recorded"]["added"][0]["message_type"],
        "task_assignment"
    );
    assert_eq!(
        success["side_effects"][0]["recorded"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        success["side_effects"][0]["recorded"][0]["event"],
        "task_claimed"
    );
    let http = recording!("tasks_http_claim_notification_failed_warning");
    assert_eq!(http["response"]["status"], 200);
    assert_eq!(
        http["response"]["body"]["warnings"][0]["source"],
        "assignment_notification"
    );
    assert_eq!(
        http["side_effects"][0]["recorded"][0]["event"],
        "task_claimed"
    );
    let failed = http["db_delta"]
        .as_array()
        .unwrap()
        .iter()
        .find(|table| table["table"] == "inter_session_messages")
        .unwrap();
    assert_eq!(failed["recorded"]["added"], json!([]));
    let mcp = recording!("tasks_mcp_claim_task_ok");
    assert_eq!(mcp["response"]["success"], true);
    assert_eq!(mcp["side_effects"][0]["recorded"], json!([]));
    Ok(())
}

#[test]
fn reopen_with_active_run_refuses_without_delta() -> Result<()> {
    with_claims(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET closed_at=now(), closed_reason='done' WHERE id=$1::text::uuid",
                &[&ROOT],
            )
            .await?;
        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex', 'running', 'fixture', $4::text::uuid)",
            &[&MACHINE, &SECOND, &FIRST, &ROOT],
        ).await?;
        let before = snapshot(&client).await?;
        let refused = reopen_task(&pool, ROOT, Some("synthetic reopen")).await;
        let oracle = recording!("tasks_http_reopen_active_run");
        assert!(
            matches!(refused, Err(WriteError::Invalid(ref message)) if oracle["response"]["body"]["detail"].as_str() == Some(message.as_str())),
            "active run reopen: {refused:?}"
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

fn assert_recorded_no_delta(case: &Value) -> Result<()> {
    for table in case["db_delta"].as_array().unwrap() {
        ensure!(
            table["recorded"] == json!({"added": [], "removed": [], "changed": []}),
            "{} changed {}",
            case["name"],
            table["table"]
        );
    }
    Ok(())
}

#[test]
fn dormant_claim_refusals_keep_python_envelopes() -> Result<()> {
    // Public MCP activity confirmation, session resolution and authority remain in
    // Python until their shared caller/definition contracts land. The storage tests
    // above cover only the post-admission transaction, not these public checks.
    for (case, code) in [
        (
            recording!("tasks_mcp_authority_no_session_context_claim"),
            "SESSION_REQUIRED",
        ),
        (
            recording!("tasks_mcp_claim_task_task_not_found"),
            "TASK_NOT_FOUND",
        ),
        (
            recording!("tasks_mcp_claim_task_session_inactive"),
            "SESSION_INACTIVE",
        ),
        (
            recording!("tasks_mcp_claim_task_task_closed"),
            "TASK_CLOSED",
        ),
        (
            recording!("tasks_mcp_claim_task_claim_conflict"),
            "TASK_CLAIM_CONFLICT",
        ),
        (
            recording!("tasks_mcp_hand_off_task_claim_transfer_refusal"),
            "task_claim_conflict",
        ),
        (
            recording!("tasks_mcp_release_task_claim_coordinator_required"),
            "coordinator_required",
        ),
        (
            recording!("tasks_mcp_release_task_claim_task_has_uncommitted_changes"),
            "task_has_uncommitted_changes",
        ),
    ] {
        assert_eq!(case["response"]["success"], false, "{}", case["name"]);
        assert_eq!(case["response"]["error_code"], code, "{}", case["name"]);
        assert_recorded_no_delta(&case)?;
    }
    let foreign = recording!("tasks_mcp_claim_task_cross_project");
    assert_eq!(
        foreign["response"]["error"],
        "Cannot claim a task from a different project"
    );
    assert!(foreign["response"].get("error_code").is_none());
    assert_recorded_no_delta(&foreign)?;
    Ok(())
}

#[test]
fn dormant_delegate_and_link_keep_distinct_recorded_deltas() -> Result<()> {
    no_task_native_route("delegate")?;
    let descriptor = recording!("tasks_mcp_schema_delegate_task");
    let tool = &descriptor["response"]["result"]["structuredContent"]["tool"];
    assert_eq!(tool["name"], "delegate_task");
    assert_eq!(
        tool["inputSchema"]["required"],
        json!(["task_id", "delegated_to_session_ref", "reason"])
    );
    let delegate = recording!("tasks_mcp_delegate_task_ok");
    assert_eq!(delegate["response"]["success"], true);
    assert_eq!(
        delegate["db_delta"][0]["recorded"]["changed"][0]["column"],
        "delegation_reason"
    );
    assert_eq!(
        delegate["db_delta"][0]["recorded"]["changed"][0]["after"],
        delegate["response"]["result"]["reason"]
    );
    let absent = recording!("tasks_mcp_delegate_task_not_found");
    assert_eq!(absent["response"]["success"], false);
    assert_recorded_no_delta(&absent)?;
    let link = recording!("tasks_mcp_link_task_to_session_ok");
    assert_eq!(link["response"]["success"], true);
    assert_eq!(
        link["db_delta"][0]["recorded"]["added"][0]["action"],
        "worked_on"
    );
    for case in [
        recording!("tasks_mcp_link_task_to_session_claim_conflict"),
        recording!("tasks_mcp_link_task_to_session_claim_authority_required"),
    ] {
        assert_eq!(case["response"]["error_code"], "TASK_CLAIM_CONFLICT");
        assert_recorded_no_delta(&case)?;
    }
    let handoff = recording!("tasks_mcp_hand_off_task_claim_ok");
    assert_eq!(handoff["response"]["success"], true);
    assert_eq!(
        handoff["db_delta"][0]["recorded"]["changed"][0]["column"],
        "claimed_by_session_id"
    );
    assert_eq!(
        handoff["db_delta"][2]["recorded"]["added"][0]["to_state"],
        "claim:handed_off"
    );
    let released = recording!("tasks_mcp_release_task_claim_ok");
    assert_eq!(released["response"]["success"], true);
    assert_eq!(
        released["db_delta"][0]["recorded"]["changed"][0]["after"],
        Value::Null
    );
    Ok(())
}
