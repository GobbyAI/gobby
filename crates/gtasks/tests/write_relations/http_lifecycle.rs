//! `POST /api/tasks/{id}/release-claim`, `/escalate`, `/de-escalate` and `/reopen`
//! (`tasks_lifecycle_routes.py:153-266`) on the Tasks family router. Each answers the
//! committed task (`to_dict()`) and publishes one `task_event` frame naming it after the
//! write commits. A refused write changes nothing and publishes nothing.
//!
//! Bodies are compared with the `tasks_http_*` recordings: exactly where the recording names
//! no fixture id, with the task id substituted where its detail embeds one, and by key set and
//! changed fields for a 200, whose recorded task is another fixture's. Cases marked
//! source-derived have no recording; they follow the Python route source. Where FastAPI
//! answers 422, the native route answers the same body with the `Validation` class's 400
//! (`docs/contracts/domain-errors.md:121-124`) under the fixture waivers in
//! `tests/fixtures/lifecycle_validation_waivers.json`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::family::TasksFamily;
use serde_json::{Value, json};
use tokio_postgres::Client;
use tower_service::Service;

use super::support::{BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, PROJECT, ROOT};
use super::{FENCE, RecordingPublisher, family_router, with_relations};

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

const MACHINE: &str = "53000000-0000-4000-8000-000000000001";
const HOLDER: &str = "53000000-0000-4000-8000-000000000002";
const PARENT: &str = "53000000-0000-4000-8000-000000000003";
/// An expected status and body.
type Expected = (u16, Value);

/// A task id no fixture row has.
const MISSING: &str = "53000000-0000-4000-8000-0000000000ff";

fn api_key() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "lifecycle-user".into(),
        machine_id: "lifecycle-machine".into(),
        key_id: "lifecycle-key".into(),
    })
}

/// One lifecycle POST; `None` sends no body. A body that is not JSON is returned as text.
async fn lifecycle(
    router: &mut Router,
    admission: Admission,
    task: &str,
    action: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value)> {
    match body {
        Some(body) => {
            let bytes = body.to_string().into_bytes();
            raw(
                router,
                admission,
                task,
                action,
                Some("application/json"),
                bytes,
            )
            .await
        }
        None => raw(router, admission, task, action, None, Vec::new()).await,
    }
}

/// One lifecycle POST of `bytes` as sent, with `content_type` if any.
async fn raw(
    router: &mut Router,
    admission: Admission,
    task: &str,
    action: &str,
    content_type: Option<&str>,
    bytes: Vec<u8>,
) -> Result<(StatusCode, Value)> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/tasks/{task}/{action}"))
        .extension(admission);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let request = request.body(Body::from(bytes))?;
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Ok((status, body))
}

/// A publisher whose probe reads committed state: the frame's task must be a row of
/// `committed_rows`, a subquery over `tasks`, on another connection while publishing.
fn probe(url: &str, committed_rows: &'static str) -> Arc<RecordingPublisher> {
    Arc::new(RecordingPublisher::new(url.to_owned(), committed_rows))
}

async fn state(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'tasks', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action), '[]'::jsonb) FROM session_tasks s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e))",
        &[],
    ).await?.get(0))
}

/// A machine with two active sessions of the fixture project: `HOLDER` and `PARENT`.
async fn seed_sessions(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'task-lifecycle@example.invalid', 'task lifecycle', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{HOLDER}', 'holder', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                    ('{PARENT}', 'parent', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active')"
        ))
        .await?;
    Ok(())
}

/// The keys of a recorded task answer, sorted.
fn keys(task: &Value) -> Vec<String> {
    let mut keys: Vec<String> = task
        .as_object()
        .map(|task| task.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// A 200 answers a task with the recorded key set and no warnings, and the publisher saw
/// exactly `published` frames, the last of them `event` for this task carrying the answer,
/// read while its committed row was visible from another connection.
fn answered(
    case: &Value,
    actual: &(StatusCode, Value),
    publisher: &RecordingPublisher,
    published: usize,
    event: &str,
    task: &str,
) -> Result<()> {
    let (status, body) = actual;
    ensure!(
        *status == StatusCode::OK,
        "{}: {status} {body}",
        case["name"]
    );
    ensure!(
        keys(body) == keys(&case["response"]["body"]),
        "{}: answer keys {:?}, recorded {:?}",
        case["name"],
        keys(body),
        keys(&case["response"]["body"])
    );
    ensure!(
        body["id"] == task,
        "{}: answered {}",
        case["name"],
        body["id"]
    );
    let recorded = &case["side_effects"][0]["recorded"];
    ensure!(
        recorded.as_array().map(Vec::len) == Some(1) && recorded[0]["event"] == event,
        "{}: recording publishes {recorded}",
        case["name"]
    );
    let publications = publisher.publications.lock().unwrap();
    ensure!(
        publications.len() == published,
        "{}: {} publications, expected {published}",
        case["name"],
        publications.len()
    );
    let last = publications.last().unwrap();
    ensure!(
        last.event["type"] == "task_event"
            && last.event["event"] == event
            && last.event["task_id"] == task
            && last.event["task"] == *body
            && last.frames == vec![last.event.clone()]
            && last.committed,
        "{}: published {} committed={}",
        case["name"],
        last.event,
        last.committed
    );
    Ok(())
}

/// A refusal answers `expected`, changes no row and publishes nothing.
async fn refused(
    client: &Client,
    before: &Value,
    publisher: &RecordingPublisher,
    published: usize,
    label: &str,
    actual: (StatusCode, Value),
    expected: (u16, Value),
) -> Result<()> {
    ensure!(
        actual.0.as_u16() == expected.0 && actual.1 == expected.1,
        "{label}: {} {}, expected {} {}",
        actual.0,
        actual.1,
        expected.0,
        expected.1
    );
    ensure!(state(client).await? == *before, "{label} changed state");
    let count = publisher.publications.lock().unwrap().len();
    ensure!(
        count == published,
        "{label}: {count} publications, expected {published}"
    );
    Ok(())
}

/// The recorded answer with the recorded task id replaced by `task`.
fn substituted(case: &Value, task: &str) -> (u16, Value) {
    let recorded = case["request"]["path"]
        .as_str()
        .and_then(|path| path.split('/').nth(3))
        .unwrap_or_default();
    let body = case["response"]["body"].to_string().replace(recorded, task);
    (
        case["response"]["status"].as_u64().unwrap_or_default() as u16,
        serde_json::from_str(&body).unwrap_or(Value::Null),
    )
}

fn recorded(case: &Value) -> (u16, Value) {
    (
        case["response"]["status"].as_u64().unwrap_or_default() as u16,
        case["response"]["body"].clone(),
    )
}

/// FastAPI's request-validation body for a required body field, answered with the
/// `Validation` class's 400 under the fixture waiver for the route.
fn missing(loc: Value, input: Value) -> (u16, Value) {
    (
        400,
        json!({"detail": [{"type": "missing", "loc": loc, "msg": "Field required", "input": input}]}),
    )
}

/// A recorded FastAPI 422 as the native route answers it: the same body with status 400.
fn waived(case: &Value) -> Result<(u16, Value)> {
    ensure!(
        case["response"]["status"] == 422,
        "{} records {}, not FastAPI's 422",
        case["name"],
        case["response"]["status"]
    );
    Ok((400, case["response"]["body"].clone()))
}

#[test]
fn the_family_claims_the_four_lifecycle_posts() -> Result<()> {
    let claims = |method: Method, action: &str| -> Result<bool> {
        let (parts, ()) = Request::builder()
            .method(method)
            .uri(format!("/api/tasks/{ROOT}/{action}"))
            .body(())?
            .into_parts();
        Ok(RouteFamily::<()>::claims(&TasksFamily::new(), &parts))
    };
    for action in ["release-claim", "escalate", "de-escalate", "reopen"] {
        ensure!(
            claims(Method::POST, action)?,
            "POST {action} is not claimed"
        );
        ensure!(!claims(Method::GET, action)?, "GET {action} is claimed");
    }
    for action in ["close", "delegate", "release", "escalate/extra"] {
        ensure!(!claims(Method::POST, action)?, "POST {action} is claimed");
    }
    Ok(())
}

#[test]
fn release_claim_clears_the_owner_and_publishes_after_commit() -> Result<()> {
    with_relations(async |client, pool, url| {
        seed_sessions(&client).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&HOLDER, &ROOT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_tasks (session_id, task_id, action)
                 VALUES ($1::text::uuid, $2::text::uuid, 'claimed')",
                &[&HOLDER, &ROOT],
            )
            .await?;
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE claimed_by_session_id IS NULL) AS released",
        );
        let mut router = family_router(pool, publisher.clone()).await?;

        let claimed = recording!("tasks_http_release_claimed");
        let actual = lifecycle(&mut router, api_key(), ROOT, "release-claim", None).await?;
        answered(
            &claimed,
            &actual,
            &publisher,
            1,
            "task_claim_released",
            ROOT,
        )?;
        let body = &actual.1;
        ensure!(
            body["claimed_by_session_id"].is_null()
                && body["owner_session_ref"].is_null()
                && body["state"]["name"] == "open"
                && body["state"]["is_claimed"] == false
                && body["ref"] == "#1",
            "released answer {body}"
        );
        let owner: Option<String> = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        ensure!(owner.is_none(), "owner kept: {owner:?}");
        let link: i64 = client
            .query_one(
                "SELECT count(*) FROM session_tasks WHERE task_id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        ensure!(link == 1, "claim history changed: {link} links");

        let unclaimed = recording!("tasks_http_release_unclaimed");
        let actual = lifecycle(&mut router, api_key(), CHILD, "release-claim", None).await?;
        answered(
            &unclaimed,
            &actual,
            &publisher,
            2,
            "task_claim_released",
            CHILD,
        )?;

        let before = state(&client).await?;
        let absent = recording!("tasks_http_release_missing");
        let actual = lifecycle(&mut router, api_key(), MISSING, "release-claim", None).await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "release missing",
            actual,
            substituted(&absent, MISSING),
        )
        .await
    })
}

#[test]
fn escalate_records_the_reason_and_refuses_without_delta() -> Result<()> {
    with_relations(async |client, pool, url| {
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE is_escalated) AS escalated",
        );
        let mut router = family_router(pool, publisher.clone()).await?;

        let ok = recording!("tasks_http_escalate_ok");
        let reason = ok["request"]["body"].clone();
        let actual = lifecycle(&mut router, api_key(), ROOT, "escalate", Some(reason)).await?;
        answered(&ok, &actual, &publisher, 1, "task_escalated", ROOT)?;
        let body = &actual.1;
        ensure!(
            body["is_escalated"] == true
                && body["escalation_reason"] == ok["response"]["body"]["escalation_reason"]
                && body["state"]["name"] == "escalated"
                && body["escalated_at"].is_string(),
            "escalated answer {body}"
        );

        let empty = recording!("tasks_http_escalate_empty_reason");
        let reason = empty["request"]["body"].clone();
        let actual = lifecycle(&mut router, api_key(), CHILD, "escalate", Some(reason)).await?;
        answered(&empty, &actual, &publisher, 2, "task_escalated", CHILD)?;
        ensure!(
            actual.1["escalation_reason"] == "",
            "empty reason answer {}",
            actual.1
        );

        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = $1::text::uuid",
                &[&BLOCKER],
            )
            .await?;
        let before = state(&client).await?;
        let again = recording!("tasks_http_escalate_already_escalated");
        let actual = lifecycle(
            &mut router,
            api_key(),
            ROOT,
            "escalate",
            Some(again["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "escalate again",
            actual,
            substituted(&again, ROOT),
        )
        .await?;
        let closed = recording!("tasks_http_escalate_closed");
        let actual = lifecycle(
            &mut router,
            api_key(),
            BLOCKER,
            "escalate",
            Some(closed["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "escalate closed",
            actual,
            substituted(&closed, BLOCKER),
        )
        .await?;

        // Source-derived: `TaskEscalateRequest.reason` is required, the body itself too, and
        // `resolve_task` raises `ValueError` for an unknown id (as the recorded release does).
        // FastAPI answers the first two 422; the native answer is the waived 400.
        let actual =
            lifecycle(&mut router, api_key(), BLOCKED, "escalate", Some(json!({}))).await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "escalate without reason",
            actual,
            missing(json!(["body", "reason"]), json!({})),
        )
        .await?;
        let actual = lifecycle(&mut router, api_key(), BLOCKED, "escalate", None).await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "escalate without body",
            actual,
            missing(json!(["body"]), Value::Null),
        )
        .await?;
        let actual = lifecycle(
            &mut router,
            api_key(),
            MISSING,
            "escalate",
            Some(json!({"reason": "synthetic"})),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            2,
            "escalate missing",
            actual,
            (400, json!({"detail": format!("Task {MISSING} not found")})),
        )
        .await
    })
}

#[test]
fn de_escalate_appends_the_decision_and_refuses_without_delta() -> Result<()> {
    with_relations(async |client, pool, url| {
        client
            .execute(
                "UPDATE tasks SET is_escalated = true, escalated_at = now(),
                    escalation_reason = 'Synthetic escalation reason.',
                    description = 'Synthetic description.'
                 WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE NOT is_escalated) AS cleared",
        );
        let mut router = family_router(pool, publisher.clone()).await?;

        let ok = recording!("tasks_http_de_escalate_ok");
        let decision = ok["request"]["body"].clone();
        let actual = lifecycle(&mut router, api_key(), ROOT, "de-escalate", Some(decision)).await?;
        answered(&ok, &actual, &publisher, 1, "task_de_escalated", ROOT)?;
        let body = &actual.1;
        ensure!(
            body["is_escalated"] == false
                && body["escalation_reason"].is_null()
                && body["escalated_at"].is_null()
                && body["description"] == ok["response"]["body"]["description"]
                && body["state"]["name"] == "open",
            "de-escalated answer {body}"
        );

        let before = state(&client).await?;
        let calm = recording!("tasks_http_de_escalate_not_escalated");
        let actual = lifecycle(
            &mut router,
            api_key(),
            CHILD,
            "de-escalate",
            Some(calm["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "de-escalate open",
            actual,
            substituted(&calm, CHILD),
        )
        .await?;
        let extra = recording!("tasks_http_de_escalate_extra_field");
        let actual = lifecycle(
            &mut router,
            api_key(),
            CHILD,
            "de-escalate",
            Some(extra["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "de-escalate extra field",
            actual,
            waived(&extra)?,
        )
        .await?;
        // Source-derived: `decision_context` is required.
        let actual = lifecycle(
            &mut router,
            api_key(),
            CHILD,
            "de-escalate",
            Some(json!({})),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "de-escalate without decision",
            actual,
            missing(json!(["body", "decision_context"]), json!({})),
        )
        .await
    })
}

#[test]
fn reopen_notes_the_reason_and_refuses_without_delta() -> Result<()> {
    with_relations(async |client, pool, url| {
        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done',
                    description = 'Synthetic description.'
                 WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE closed_at IS NULL) AS open",
        );
        let mut router = family_router(pool, publisher.clone()).await?;

        let ok = recording!("tasks_http_reopen_ok");
        let reason = ok["request"]["body"].clone();
        let actual = lifecycle(&mut router, api_key(), ROOT, "reopen", Some(reason)).await?;
        answered(&ok, &actual, &publisher, 1, "task_reopened", ROOT)?;
        let body = &actual.1;
        ensure!(
            body["closed_at"].is_null()
                && body["closed_reason"].is_null()
                && body["description"] == ok["response"]["body"]["description"]
                && body["state"]["name"] == "open",
            "reopened answer {body}"
        );

        let before = state(&client).await?;
        let open = recording!("tasks_http_reopen_already_open");
        let actual = lifecycle(
            &mut router,
            api_key(),
            ROOT,
            "reopen",
            Some(open["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "reopen open",
            actual,
            recorded(&open),
        )
        .await?;
        // Source-derived: `TaskReopenRequest.reason` is `str | None`, so FastAPI answers a
        // number 422; the native answer is the waived 400 with the same body.
        let actual = lifecycle(
            &mut router,
            api_key(),
            ROOT,
            "reopen",
            Some(json!({"reason": 5})),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "reopen with a number reason",
            actual,
            (
                400,
                json!({"detail": [{
                    "type": "string_type", "loc": ["body", "reason"],
                    "msg": "Input should be a valid string", "input": 5,
                }]}),
            ),
        )
        .await?;

        seed_sessions(&client).await?;
        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex', 'running', 'fixture', $4::text::uuid)",
            &[&MACHINE, &PARENT, &HOLDER, &ROOT],
        ).await?;
        let before = state(&client).await?;
        let running = recording!("tasks_http_reopen_active_run");
        let actual = lifecycle(
            &mut router,
            api_key(),
            ROOT,
            "reopen",
            Some(running["request"]["body"].clone()),
        )
        .await?;
        refused(
            &client,
            &before,
            &publisher,
            1,
            "reopen with active run",
            actual,
            recorded(&running),
        )
        .await
    })
}

#[test]
fn reopen_without_a_reason_reopens_closed_ancestors() -> Result<()> {
    with_relations(async |client, pool, url| {
        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                 WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid)",
                &[&ROOT, &CHILD, &BLOCKED, &BLOCKED_CHILD],
            )
            .await?;
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE closed_at IS NULL) AS open",
        );
        let mut router = family_router(pool, publisher.clone()).await?;

        let ancestors = recording!("tasks_http_reopen_reopened_ancestors");
        let body = ancestors["request"]["body"].clone();
        let actual = lifecycle(&mut router, api_key(), CHILD, "reopen", Some(body)).await?;
        answered(&ancestors, &actual, &publisher, 1, "task_reopened", CHILD)?;
        ensure!(
            actual.1["ref"] == "#2" && actual.1["description"].is_null(),
            "reopened child {}",
            actual.1
        );
        // Source-derived: `TaskReopenRequest | None = None` takes no body at all.
        let actual = lifecycle(&mut router, api_key(), BLOCKED_CHILD, "reopen", None).await?;
        answered(
            &ancestors,
            &actual,
            &publisher,
            2,
            "task_reopened",
            BLOCKED_CHILD,
        )?;
        let still_closed: i64 = client
            .query_one(
                "SELECT count(*) FROM tasks WHERE closed_at IS NOT NULL OR closed_reason IS NOT NULL",
                &[],
            )
            .await?
            .get(0);
        ensure!(still_closed == 0, "{still_closed} tasks left closed");
        Ok(())
    })
}

#[test]
fn unadmitted_and_confined_callers_change_nothing() -> Result<()> {
    with_relations(async |client, pool, url| {
        let publisher = probe(&url, "tasks");
        let mut router = family_router(pool, publisher.clone()).await?;
        let before = state(&client).await?;
        let unauthenticated = [
            (recording!("tasks_http_release_none"), "release-claim"),
            (recording!("tasks_http_escalate_none"), "escalate"),
            (recording!("tasks_http_de_escalate_none"), "de-escalate"),
            (recording!("tasks_http_reopen_none"), "reopen"),
        ];
        for (case, action) in unauthenticated {
            let body = Some(case["request"]["body"].clone()).filter(|body| !body.is_null());
            let actual = lifecycle(
                &mut router,
                Admission::Unauthenticated,
                ROOT,
                action,
                body.clone(),
            )
            .await?;
            refused(
                &client,
                &before,
                &publisher,
                0,
                action,
                actual,
                recorded(&case),
            )
            .await?;
            // Unrecorded: the front door refuses a confined cookie on these routes
            // (`browser_authority_refused`); the route refuses one bound to the task's own
            // project as the native claim route does.
            let confined = Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "lifecycle-user".into(),
                project_id: PROJECT.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }));
            let actual = lifecycle(&mut router, confined, ROOT, action, body).await?;
            ensure!(
                actual.0 == StatusCode::FORBIDDEN && actual.1["code"] == "route_not_permitted",
                "confined {action}: {} {}",
                actual.0,
                actual.1
            );
            ensure!(
                state(&client).await? == before,
                "confined {action} changed state"
            );
        }
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refusal published"
        );
        Ok(())
    })
}

/// Source-derived: `broadcast_with_warning` keeps the committed write and answers it with a
/// `broadcast` warning when publication fails. The probe names no relation, so every
/// publication is refused.
#[test]
fn a_refused_publication_keeps_the_write_and_warns() -> Result<()> {
    with_relations(async |client, pool, url| {
        let publisher = probe(&url, "no_such_relation");
        let mut router = family_router(pool, publisher.clone()).await?;
        let actual = lifecycle(
            &mut router,
            api_key(),
            ROOT,
            "escalate",
            Some(json!({"reason": "synthetic"})),
        )
        .await?;
        ensure!(
            actual.0 == StatusCode::OK
                && actual.1["is_escalated"] == true
                && actual.1["warnings"]
                    == json!([{"source": "broadcast", "error": "Task event publication failed"}]),
            "refused publication answer {} {}",
            actual.0,
            actual.1
        );
        let escalated: bool = client
            .query_one(
                "SELECT is_escalated FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        ensure!(escalated, "the escalation did not commit");
        Ok(())
    })
}

#[test]
fn bodies_are_read_as_fastapi_reads_them() -> Result<()> {
    with_relations(async |client, pool, url| {
        let publisher = probe(&url, "(SELECT id FROM tasks) AS any_row");
        let mut router = family_router(pool, publisher.clone()).await?;
        let before = state(&client).await?;
        // Source-derived from FastAPI's body read: `json.loads`' error position and message,
        // the raw text when the media type is not JSON, and its 400 for undecodable bytes.
        let decode = |at: usize, error: &str| {
            (
                400,
                json!({"detail": [{
                    "type": "json_invalid", "loc": ["body", at], "msg": "JSON decode error",
                    "input": {}, "ctx": {"error": error},
                }]}),
            )
        };
        let json = Some("application/json");
        let cases: [(&str, Option<&str>, &[u8], Expected); 6] = [
            (
                "escalate",
                json,
                br#"{"reason":"#,
                decode(10, "Expecting value"),
            ),
            (
                "de-escalate",
                json,
                b"{bad",
                decode(1, "Expecting property name enclosed in double quotes"),
            ),
            (
                "reopen",
                json,
                br#"{"reason": "a"} x"#,
                decode(16, "Extra data"),
            ),
            (
                "reopen",
                None,
                b"{bad",
                decode(1, "Expecting property name enclosed in double quotes"),
            ),
            (
                "escalate",
                Some("text/plain"),
                br#"{"reason":"a"}"#,
                (
                    400,
                    json!({"detail": [{
                        "type": "model_attributes_type", "loc": ["body"],
                        "msg": "Input should be a valid dictionary or object to extract fields from",
                        "input": r#"{"reason":"a"}"#,
                    }]}),
                ),
            ),
            (
                "escalate",
                json,
                b"{\"reason\":\"\xff\"}",
                (
                    400,
                    json!({"detail": "There was an error parsing the body"}),
                ),
            ),
        ];
        for (action, content_type, bytes, expected) in cases {
            let actual = raw(
                &mut router,
                api_key(),
                ROOT,
                action,
                content_type,
                bytes.to_vec(),
            )
            .await?;
            let label = format!("{action} {}", String::from_utf8_lossy(bytes));
            refused(&client, &before, &publisher, 0, &label, actual, expected).await?;
        }
        // The waived parser limit: Python ignores `n` and escalates; serde_json refuses the
        // number, and the answer carries serde_json's message at position 0.
        let (status, body) = raw(
            &mut router,
            api_key(),
            ROOT,
            "escalate",
            json,
            br#"{"reason": "x", "n": 1e999}"#.to_vec(),
        )
        .await?;
        let error = &body["detail"][0];
        ensure!(
            status == StatusCode::BAD_REQUEST
                && body["detail"].as_array().map(Vec::len) == Some(1)
                && error["type"] == "json_invalid"
                && error["loc"] == json!(["body", 0])
                && error["msg"] == "JSON decode error"
                && error["ctx"]["error"].is_string(),
            "out-of-range number answered {status} {body}"
        );
        ensure!(
            state(&client).await? == before,
            "an out-of-range number changed state"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "an out-of-range number published"
        );
        // The extractor's limit is the transport's 413.
        let oversized = vec![b' '; 2_097_153];
        let (status, _) = raw(&mut router, api_key(), ROOT, "escalate", json, oversized).await?;
        ensure!(
            status == StatusCode::PAYLOAD_TOO_LARGE,
            "oversized body answered {status}"
        );
        ensure!(
            state(&client).await? == before,
            "an oversized body changed state"
        );
        Ok(())
    })
}

/// The admission read returns its connection before the write takes one, so a pool with one
/// free connection completes the route. The pool's floor is two, so the test holds the other.
#[test]
fn a_pool_with_one_free_connection_completes_a_transition() -> Result<()> {
    with_relations(async |_client, _pool, url| {
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-lifecycle-pool-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        let held = pool.get().await?;
        let publisher = probe(
            &url,
            "(SELECT id FROM tasks WHERE is_escalated) AS escalated",
        );
        let mut router = family_router(pool, publisher.clone()).await?;
        let reason = Some(json!({"reason": "Needs a decision."}));
        let (status, body) = tokio::time::timeout(
            Duration::from_secs(20),
            lifecycle(&mut router, api_key(), ROOT, "escalate", reason),
        )
        .await??;
        ensure!(
            status == StatusCode::OK && body["is_escalated"] == true,
            "escalate with one free connection answered {status} {body}"
        );
        drop(held);
        Ok(())
    })
}

/// The fixture copy of the 400-for-422 waivers (D48, D84): one entry per body-reading route,
/// in the committed manifest's five-field shape, and none committed yet. The activation commit
/// that flips these surfaces moves the entries into docs/contracts/parity-waivers.json; this
/// test then fails and tells it to delete the fixture copy.
#[test]
fn validation_waivers_stay_a_fixture_copy() -> Result<()> {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/lifecycle_validation_waivers.json"
    ))?;
    let committed: Value = serde_json::from_str(include_str!(
        "../../../../docs/contracts/parity-waivers.json"
    ))?;
    ensure!(fixture["schema_version"] == committed["schema_version"]);
    let entries = fixture["waivers"].as_array().cloned().unwrap_or_default();
    let mut surfaces = Vec::new();
    for entry in &entries {
        let fields = entry.as_object().map(|object| {
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys
        });
        ensure!(
            fields
                == Some(vec![
                    "behaviour",
                    "decision",
                    "id",
                    "replacement",
                    "surface"
                ])
                && entry.as_object().is_some_and(|object| object
                    .values()
                    .all(|value| { value.as_str().is_some_and(|text| !text.is_empty()) })),
            "malformed waiver {entry}"
        );
        let id = entry["id"].as_str().unwrap_or_default();
        ensure!(
            committed["waivers"]
                .as_array()
                .is_some_and(|waivers| waivers.iter().all(|waiver| waiver["id"] != id)),
            "{id} is in the committed manifest; delete the fixture copy"
        );
        surfaces.push(entry["surface"].as_str().unwrap_or_default());
    }
    ensure!(
        surfaces
            == [
                "HTTP POST /api/tasks/{task_id}/escalate",
                "HTTP POST /api/tasks/{task_id}/de-escalate",
                "HTTP POST /api/tasks/{task_id}/reopen",
            ],
        "waived surfaces {surfaces:?}"
    );
    Ok(())
}
