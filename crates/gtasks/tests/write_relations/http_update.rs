//! `PATCH /api/tasks/{id}` (`tasks.py:345-393`) on the Tasks family router (RED 3653).
//!
//! Python's recorded calls replay over each recording's own seed in its own project: the
//! status and body exactly, with `@ts:N@` taking the answered timestamp and
//! `@large_body:N@` the generated text, every recorded row delta, and the `task_updated`
//! frames. The route runs no mutation policy, as Python's calls storage directly, and a UUID
//! names its task in any project (ruling 50). Statuses and bodies are the recordings', 500
//! included (coordinator ruling fde6a478), except that a recorded 422 answers the same body with
//! the `Validation` class's 400 under the fixture waivers in
//! `tests/fixtures/tasks_validation_waivers.json`. Labels (RED 4197) replace the whole list
//! with no claim authority or live-session rule; only storage's security-review removal rule
//! (`_label_policy.py:37-73`) applies, and an operator principal passes it
//! (`tasks.py:374-379`). Cases marked source-derived have no recording.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::route_family::BoxFut;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use tower_service::Service;

use super::{RecordingPublisher, bound_router, family_router, with_relations};

macro_rules! update_case {
    ($name:literal, $project:literal, $peer:expr) => {
        UpdateCase {
            name: $name,
            project: $project,
            peer: $peer,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            )),
        }
    };
}

/// One recorded PATCH case: its recorder project (`uuid5` of the name) and peer project.
struct UpdateCase {
    name: &'static str,
    project: &'static str,
    peer: Option<&'static str>,
    json: &'static str,
    sql: &'static str,
}

/// Storage's answer to a security-review removal by a caller that is not the operator.
const SECURITY_REVIEW_OWNER: &str =
    "Removing security-review requires the operator or authorized policy owner.";
const UNIT_TEXT: &str = "synthetic large body text. ";

fn recorded_cases() -> Vec<UpdateCase> {
    vec![
        update_case!(
            "tasks_http_update_title",
            "90364c35-4105-56e4-b783-65b9ca48ce01",
            None
        ),
        update_case!(
            "tasks_http_update_affected_files",
            "cc3ee520-ecb8-527e-863c-5912d7033041",
            None
        ),
        update_case!(
            "tasks_http_update_branch_parent",
            "f3988fec-8b81-576d-a6a2-9489a14a5517",
            None
        ),
        update_case!(
            "tasks_http_update_parent_move",
            "c39668d7-d26a-5669-8533-1776a692e52f",
            None
        ),
        update_case!(
            "tasks_http_update_vacated_parent",
            "9ae9ee7a-de57-5660-8f8b-4f954496e30e",
            None
        ),
        update_case!(
            "tasks_http_update_empty_body",
            "a42f0522-f299-5fa1-86aa-62b27136e463",
            None
        ),
        update_case!(
            "tasks_http_update_noop",
            "ed65ac21-1957-5691-aeba-27c745f1217d",
            None
        ),
        update_case!(
            "tasks_http_update_large_body",
            "b962a6ab-b2be-5c33-bbd8-e0da818dbcb1",
            None
        ),
        update_case!(
            "tasks_http_update_null_category",
            "01947309-6584-5fcc-a550-1eb5b19fe04a",
            None
        ),
        update_case!(
            "tasks_http_update_null_description",
            "62bca053-740a-5abe-9534-6a29aa2e519f",
            None
        ),
        update_case!(
            "tasks_http_update_null_implementation_domain",
            "f55c6881-d87e-5bc5-95c8-5dfc722d39ed",
            None
        ),
        update_case!(
            "tasks_http_update_null_parent_task_id",
            "e5680d2e-e247-51db-a1a5-b56d68e25684",
            None
        ),
        update_case!(
            "tasks_http_update_null_priority",
            "271eb93c-d7c3-516f-a397-95ff408beed1",
            None
        ),
        update_case!(
            "tasks_http_update_null_validation_criteria",
            "eea54337-137c-5025-a0a4-ba6618c6e24f",
            None
        ),
        update_case!(
            "tasks_http_update_self_parent",
            "77fce19a-e1b1-5e3c-a8d1-c07bf4a56534",
            None
        ),
        update_case!(
            "tasks_http_update_descendant_parent",
            "4508ff1a-6a3e-52b5-bcb2-6eef05b3707d",
            None
        ),
        update_case!(
            "tasks_http_update_unknown_field",
            "3240dda3-526b-5ac0-bc43-a410e5908a59",
            None
        ),
        update_case!(
            "tasks_http_update_null_task_type",
            "3e32f3f4-257b-5b59-bfba-4359e70d757c",
            None
        ),
        update_case!(
            "tasks_http_update_null_affected_files",
            "a91d798b-7ea4-50ea-82fa-a7c5512e93ec",
            None
        ),
        update_case!(
            "tasks_http_update_null_title",
            "426e8964-02d5-5fbd-8e59-cf9a10c79b5a",
            None
        ),
        update_case!(
            "tasks_http_authority_foreign_project_update_patch",
            "6d6e5d6f-1c6e-5bbb-a516-a0039c728245",
            Some("1b4d5ab0-fd25-5490-a4f4-ca89f227966f")
        ),
    ]
}

pub(super) fn generated(size: usize) -> String {
    UNIT_TEXT.repeat(size / UNIT_TEXT.len() + 1)[..size].to_owned()
}

/// The size a `@large_body:N@` placeholder names, if `text` is one.
pub(super) fn large_body(text: &str) -> Option<usize> {
    text.strip_prefix("@large_body:")?
        .strip_suffix('@')?
        .parse()
        .ok()
}

fn is_timestamp_mask(text: &str) -> bool {
    text.strip_prefix("@ts:")
        .and_then(|rest| rest.strip_suffix('@'))
        .is_some_and(|rank| !rank.is_empty() && rank.bytes().all(|b| b.is_ascii_digit()))
}

/// `recorded` with each large-body placeholder expanded and each timestamp mask given the
/// value `actual` holds at the same place, when that value is a string.
fn unmasked(recorded: &Value, actual: &Value) -> Value {
    match recorded {
        Value::String(text) if is_timestamp_mask(text) && actual.is_string() => actual.clone(),
        Value::String(text) => {
            large_body(text).map_or_else(|| recorded.clone(), |size| json!(generated(size)))
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), unmasked(value, &actual[key.as_str()])))
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(index, value)| unmasked(value, &actual[index]))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// One admitted API-key PATCH; a body that is not JSON is returned as text. Reads up to 8 MiB,
/// enough for the large-body answer.
async fn patch(router: &mut Router, path: &str, body: &Value) -> Result<(StatusCode, Value)> {
    let api_key = Admission::Admitted(Caller::ApiKey {
        user_id: "update-user".into(),
        machine_id: "update-machine".into(),
        key_id: "update-key".into(),
    });
    patch_as(router, api_key, path, body).await
}

/// One PATCH under `admission`.
async fn patch_as(
    router: &mut Router,
    admission: Admission,
    path: &str,
    body: &Value,
) -> Result<(StatusCode, Value)> {
    let request = Request::builder()
        .method(Method::PATCH)
        .uri(path)
        .header("content-type", "application/json")
        .extension(admission)
        .body(Body::from(body.to_string()))?;
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024).await?;
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Ok((status, body))
}

async fn seed(client: &Client, case: &UpdateCase) -> Result<()> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&case.project, &case.name],
        )
        .await?;
    if let Some(peer) = case.peer {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&peer, &format!("{}/peer", case.name)],
            )
            .await?;
    }
    client.batch_execute(case.sql).await?;
    Ok(())
}

/// The rows of `table`, each as an object of `columns`, ordered by their text.
async fn table_rows(client: &Client, table: &str, columns: &[String]) -> Result<Vec<Value>> {
    let rows: Value = client
        .query_one(
            &format!("SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM {table} t"),
            &[],
        )
        .await?
        .get(0);
    let mut projected: Vec<Value> = rows
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            Value::Object(
                columns
                    .iter()
                    .map(|column| (column.clone(), row[column.as_str()].clone()))
                    .collect(),
            )
        })
        .collect();
    projected.sort_by_key(Value::to_string);
    Ok(projected)
}

/// Each recorded table delta's table, columns, key and recorded change.
fn deltas(case: &Value) -> Vec<(String, Vec<String>, Vec<String>, Value)> {
    let strings = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    case["db_delta"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|delta| {
            (
                delta["table"].as_str().unwrap_or_default().to_owned(),
                strings(&delta["columns"]),
                strings(&delta["key"]),
                unmasked(&delta["recorded"], &Value::Null),
            )
        })
        .collect()
}

/// `before` with one recorded delta applied: removed rows gone, changed columns set, added
/// rows present.
fn applied(before: &[Value], key: &[String], columns: &[String], recorded: &Value) -> Vec<Value> {
    let matches =
        |row: &Value, wanted: &Value| key.iter().all(|k| row[k.as_str()] == wanted[k.as_str()]);
    let mut rows: Vec<Value> = before
        .iter()
        .filter(|row| {
            !recorded["removed"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|removed| matches(row, removed))
        })
        .cloned()
        .collect();
    for change in recorded["changed"].as_array().into_iter().flatten() {
        let column = change["column"].as_str().unwrap_or_default();
        for row in rows.iter_mut().filter(|row| matches(row, &change["key"])) {
            row[column] = change["after"].clone();
        }
    }
    for added in recorded["added"].as_array().into_iter().flatten() {
        rows.push(Value::Object(
            columns
                .iter()
                .map(|column| (column.clone(), added[column.as_str()].clone()))
                .collect(),
        ));
    }
    rows.sort_by_key(Value::to_string);
    rows
}

/// The frames Python publishes for a case: the recorded ones when the recording observed the
/// channel; otherwise one `task_updated` frame for a 200 with a non-empty body
/// (`tasks.py:368-385`), and none for anything else.
fn expected_frames(case: &Value, answer: &Value) -> Vec<Value> {
    let channel = case["side_effects"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|effect| effect["channel"] == "ws_publish");
    match channel {
        Some(effect) => effect["recorded"].as_array().cloned().unwrap_or_default(),
        None if case["response"]["status"] == 200
            && case["request"]["body"]
                .as_object()
                .is_some_and(|body| !body.is_empty()) =>
        {
            vec![json!({
                "type": "task_event",
                "event": "task_updated",
                "task_id": answer["id"],
                "timestamp": "@ts:2@",
                "task": answer,
            })]
        }
        None => Vec::new(),
    }
}

/// A synthetic closure evaluator that allows a close only when the snapshot says every child is
/// closed, as the recordings' rules did: a vacated parent left with an open child stays open.
pub(super) struct ChildrenClosed;

impl ClosureEvaluator for ChildrenClosed {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        let allowed = snapshot.facts.get("children_closed") == Some(&Value::Bool(true));
        let decision = ClosureDecision {
            allowed,
            blockers: if allowed {
                Vec::new()
            } else {
                vec!["synthetic open child".into()]
            },
            policy_revision: "policy".into(),
            snapshot_revision: format!("revision-{}", snapshot.task["id"]),
        };
        Box::pin(async move { Ok(decision) })
    }
}

async fn replay(
    client: &Client,
    url: &str,
    pool: gobby_core::postgres_pool::Pool,
    case: &UpdateCase,
) -> Result<()> {
    seed(client, case).await?;
    let recording: Value = serde_json::from_str(case.json)?;
    let mut before = Vec::new();
    for (table, columns, _, _) in deltas(&recording) {
        before.push(table_rows(client, &table, &columns).await?);
    }
    let publisher = Arc::new(RecordingPublisher::new(url.to_owned(), "tasks"));
    let mut router =
        bound_router(pool, Arc::clone(&publisher), Some(Arc::new(ChildrenClosed))).await?;
    let path = recording["request"]["path"].as_str().unwrap_or_default();
    let body = unmasked(&recording["request"]["body"], &Value::Null);
    let (status, answer) = patch(&mut router, path, &body).await?;
    let expected = unmasked(&recording["response"]["body"], &answer);
    // A recorded 422 is answered with the same body and the `Validation` class's 400
    // (docs/contracts/domain-errors.md:121-124; tests/fixtures/tasks_validation_waivers.json).
    let expected_status = match recording["response"]["status"].as_u64() {
        Some(422) => 400,
        other => other.unwrap_or_default(),
    };
    ensure!(
        u64::from(status.as_u16()) == expected_status && expected == answer,
        "{}: answered {status} {answer:.400}, expected {expected_status} {expected:.400}",
        case.name,
    );
    for ((table, columns, key, recorded), before) in deltas(&recording).into_iter().zip(before) {
        let after = table_rows(client, &table, &columns).await?;
        ensure!(
            after == applied(&before, &key, &columns, &recorded),
            "{}: {table} rows after the call differ from the recorded delta",
            case.name
        );
    }
    let publications = publisher.publications.lock().unwrap();
    let frames: Vec<Value> = publications.iter().map(|p| p.event.clone()).collect();
    let wanted: Vec<Value> = expected_frames(&recording, &answer)
        .iter()
        .zip(frames.iter().chain(std::iter::repeat(&Value::Null)))
        .map(|(frame, actual)| unmasked(frame, actual))
        .collect();
    ensure!(
        frames == wanted,
        "{}: published {frames:.400?}, expected {wanted:.400?}",
        case.name
    );
    ensure!(
        publications
            .iter()
            .all(|p| p.frames == vec![p.event.clone()] && p.committed),
        "{}: a frame was published unframed or before the update committed",
        case.name
    );
    Ok(())
}

/// Python's 21 recorded admitted PATCH calls other than the two label calls.
#[test]
fn patch_replays_pythons_recorded_updates() -> Result<()> {
    for case in recorded_cases() {
        with_relations(async |client, pool, url| replay(&client, &url, pool, &case).await)?;
    }
    Ok(())
}

/// Python's two recorded label calls (RED 4197): a list replaces the task's labels and `null`
/// clears them, replayed as every other recorded update is, row delta and `task_updated` frame
/// included.
#[test]
fn patch_replays_pythons_recorded_label_updates() -> Result<()> {
    for case in [
        update_case!(
            "tasks_http_update_labels",
            "7a3c23a3-fa66-5f77-9ff0-8032948c879b",
            None
        ),
        update_case!(
            "tasks_http_update_null_labels",
            "f26b31f4-97c4-5024-bbe1-f72d4b888a7b",
            None
        ),
    ] {
        with_relations(async |client, pool, url| replay(&client, &url, pool, &case).await)?;
    }
    Ok(())
}

/// Overwrite one task's labels and drop any claim, as a fixture step.
async fn set_labels(client: &Client, task: &str, labels: &Value) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET labels = $2, claimed_by_session_id = NULL
             WHERE id = $1::text::uuid",
            &[&task, labels],
        )
        .await?;
    Ok(())
}

/// The recorded label case's task path and id, seeded with security-review beside one label.
async fn seed_reviewed(client: &Client) -> Result<(String, String)> {
    let case = update_case!(
        "tasks_http_update_labels",
        "7a3c23a3-fa66-5f77-9ff0-8032948c879b",
        None
    );
    seed(client, &case).await?;
    let recording: Value = serde_json::from_str(case.json)?;
    let path = recording["request"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let task = path.trim_start_matches("/api/tasks/").to_owned();
    set_labels(client, &task, &json!(["security-review", "synthetic-red"])).await?;
    Ok((path, task))
}

/// Source-derived (`tasks.py:374-379`, `_updates.py:260-268`, `_label_policy.py:37-73`,
/// `auth_service.py:488-499, 581-598`, RED 4197): every caller the front door lets reach this
/// route is the operator to storage's security-review rule. Python's request principal is
/// `None` for break-glass, a verified front-door identity such as an API key, and a valid
/// browser session; a managed agent bearer never reaches the route, because neither Python's
/// `_AGENT_CAPABILITY_MATRIX` nor native's `AGENT_CAPABILITY_MATRIX`/`NATIVE_ONLY_ROWS` lists
/// `/api/tasks` (pinned at admission by `crates/gdaemon/tests/admission_agent.rs`
/// `every_matrix_row_equals_python_s_table_in_order` and
/// `a_verified_token_off_the_matrix_is_route_not_permitted_with_no_liveness_read`). Each such
/// caller drops security-review with a list or with `null`, and the removal is written.
#[test]
fn patch_removes_security_review_for_every_admitted_caller() -> Result<()> {
    with_relations(async |client, pool, url| {
        let (path, task) = seed_reviewed(&client).await?;
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let callers = [
            (
                "api key",
                Admission::Admitted(Caller::ApiKey {
                    user_id: "update-user".into(),
                    machine_id: "update-machine".into(),
                    key_id: "update-key".into(),
                }),
            ),
            ("break-glass", Admission::Admitted(Caller::BreakGlass)),
            (
                "browser",
                Admission::Admitted(Caller::Browser {
                    user_id: "update-user".into(),
                }),
            ),
        ];
        for (name, admission) in callers {
            for (body, kept) in [
                (
                    json!({"labels": ["synthetic-red"]}),
                    json!(["synthetic-red"]),
                ),
                (json!({"labels": null}), json!([])),
            ] {
                set_labels(&client, &task, &json!(["security-review", "synthetic-red"])).await?;
                let (status, answer) =
                    patch_as(&mut router, admission.clone(), &path, &body).await?;
                ensure!(
                    status == StatusCode::OK && answer["labels"] == kept,
                    "{name} {body}: answered {status} {answer}"
                );
                let stored: Value = client
                    .query_one(
                        "SELECT labels FROM tasks WHERE id = $1::text::uuid",
                        &[&task],
                    )
                    .await?
                    .get(0);
                ensure!(stored == kept, "{name} {body}: stored {stored}");
            }
        }
        Ok(())
    })
}

/// Defense in depth only, not transport parity: Python's route is never reached by a managed
/// agent bearer (see [`patch_removes_security_review_for_every_admitted_caller`]). Handed one
/// directly, past the front door, the handler still treats it as no operator, so storage's rule
/// refuses its security-review removal with the 400 Python's handler would give a non-`None`
/// principal (`_label_policy.py:58-73`), whatever else the body sets, and nothing is written or
/// published.
#[test]
fn patch_handler_refuses_a_managed_agents_security_review_removal() -> Result<()> {
    with_relations(async |client, pool, url| {
        let (path, _task) = seed_reviewed(&client).await?;
        let columns: Vec<String> = ["id", "title", "labels", "updated_at"]
            .map(str::to_owned)
            .to_vec();
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let agent = || {
            Admission::Admitted(Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: "0d6b1f3e-7a51-4c2e-9f80-3b4c5d6e7f01".into(),
                project_id: "7a3c23a3-fa66-5f77-9ff0-8032948c879b".into(),
                machine_id: "update-machine".into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            }))
        };

        let before = table_rows(&client, "tasks", &columns).await?;
        for body in [
            json!({"labels": ["synthetic-red"]}),
            json!({"labels": null}),
            json!({"labels": ["synthetic-red"], "title": "Unused"}),
        ] {
            let answer = patch_as(&mut router, agent(), &path, &body).await?;
            let refused = (
                StatusCode::BAD_REQUEST,
                json!({"detail": SECURITY_REVIEW_OWNER}),
            );
            ensure!(answer == refused, "agent {body}: answered {answer:?}");
        }
        ensure!(
            table_rows(&client, "tasks", &columns).await? == before,
            "a refused security-review removal changed a task"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refused security-review removal published"
        );
        Ok(())
    })
}

/// Source-derived (`tasks.py:350-393`, `_models.py:90-110`): an unknown task answers 404 with
/// the storage text; fields only the MCP tool takes are unsupported here and named sorted; a
/// category outside the set answers the validator's 400. None writes or publishes.
#[test]
fn patch_answers_pythons_refusals() -> Result<()> {
    let case = update_case!(
        "tasks_http_update_title",
        "90364c35-4105-56e4-b783-65b9ca48ce01",
        None
    );
    with_relations(async |client, pool, url| {
        seed(&client, &case).await?;
        let task = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0101";
        let missing = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b01ff";
        let columns: Vec<String> = ["id", "title", "category", "assigned_agent", "updated_at"]
            .map(str::to_owned)
            .to_vec();
        let before = table_rows(&client, "tasks", &columns).await?;
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        for (path, body, expected) in [
            (
                format!("/api/tasks/{missing}"),
                json!({"title": "Unused"}),
                (
                    StatusCode::NOT_FOUND,
                    json!({"detail": format!("Task {missing} not found")}),
                ),
            ),
            (
                format!("/api/tasks/{task}"),
                json!({"title": "Unused", "status": "closed", "assigned_agent": "synthetic"}),
                (
                    StatusCode::BAD_REQUEST,
                    json!({"detail": "Unsupported task field(s): assigned_agent, status."}),
                ),
            ),
            (
                format!("/api/tasks/{task}"),
                json!({"category": "Bogus"}),
                (
                    StatusCode::BAD_REQUEST,
                    json!({"detail": "Invalid category 'Bogus'. Expected one of: code, config, docs, manual, planning, refactor, research, test."}),
                ),
            ),
        ] {
            let answer = patch(&mut router, &path, &body).await?;
            ensure!(
                answer == expected,
                "{body}: answered {answer:?}, expected {expected:?}"
            );
        }
        ensure!(
            table_rows(&client, "tasks", &columns).await? == before,
            "a refused request changed a task"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refused request published"
        );
        Ok(())
    })
}

/// The `task_updated` frame is published only after the update commits: another connection
/// already reads the new title while the frame is published.
#[test]
fn patch_publishes_task_updated_after_the_update_commits() -> Result<()> {
    let case = update_case!(
        "tasks_http_update_title",
        "90364c35-4105-56e4-b783-65b9ca48ce01",
        None
    );
    with_relations(async |client, pool, url| {
        seed(&client, &case).await?;
        let publisher = Arc::new(RecordingPublisher::new(
            url.clone(),
            "(SELECT id FROM tasks WHERE title = 'Synthetic committed title') AS retitled",
        ));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let (status, _) = patch(
            &mut router,
            "/api/tasks/08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0101",
            &json!({"title": "Synthetic committed title"}),
        )
        .await?;
        ensure!(status == StatusCode::OK, "answered {status}");
        let publications = publisher.publications.lock().unwrap();
        ensure!(
            publications.len() == 1
                && publications[0].event["event"] == "task_updated"
                && publications[0].committed,
            "published {} frames, committed {:?}",
            publications.len(),
            publications.first().map(|p| p.committed)
        );
        Ok(())
    })
}

const ANCESTOR: &str = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0801";
const DESCENDANT: &str = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0802";
const HIERARCHY_PROJECT: &str = "4508ff1a-6a3e-52b5-bcb2-6eef05b3707d";

/// The recorded ancestor and descendant, in the project their recording names.
fn hierarchy() -> UpdateCase {
    update_case!(
        "tasks_http_update_descendant_parent",
        "4508ff1a-6a3e-52b5-bcb2-6eef05b3707d",
        None
    )
}

/// The identity columns a refused parent change must leave alone.
fn identity_columns() -> Vec<String> {
    [
        "id",
        "project_id",
        "parent_task_id",
        "path_cache",
        "updated_at",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Coordinator ruling 9bd31045, a declared difference from `_updates.py:32-72`: the self and
/// descendant checks compare the database's identities, so a parent given in another spelling
/// of the same UUID, uppercase or one only PostgreSQL's parser accepts, is refused with
/// Python's texts and nothing is written. Python compares the strings as given and lets such a
/// spelling through.
#[test]
fn patch_refuses_self_and_descendant_parents_in_any_uuid_spelling() -> Result<()> {
    let case = hierarchy();
    with_relations(async |client, pool, url| {
        seed(&client, &case).await?;
        let before = table_rows(&client, "tasks", &identity_columns()).await?;
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let own = "Cannot set a task as its own parent";
        let descendant = "Cannot set a task parent to one of its descendants";
        for (task, parent, detail) in [
            (ANCESTOR, ANCESTOR.to_uppercase(), own),
            (ANCESTOR, DESCENDANT.to_uppercase(), descendant),
            (
                ANCESTOR,
                "{08b5d9f1-6e4c4fa0-b1c35e7f-9a1b0801}".to_owned(),
                own,
            ),
            (
                ANCESTOR,
                "{08b5d9f1-6e4c4fa0-b1c35e7f-9a1b0802}".to_owned(),
                descendant,
            ),
        ] {
            let answer = patch(
                &mut router,
                &format!("/api/tasks/{task}"),
                &json!({"parent_task_id": parent}),
            )
            .await?;
            let expected = (StatusCode::BAD_REQUEST, json!({"detail": detail}));
            ensure!(
                answer == expected,
                "parent {parent}: answered {answer:?}, expected {expected:?}"
            );
        }
        ensure!(
            table_rows(&client, "tasks", &identity_columns()).await? == before,
            "a refused parent was written"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refused parent published"
        );
        Ok(())
    })
}

/// Source-derived (`_updates.py:122-196`): the field checks run before the parent is read, so a
/// bad category is refused before a parent that is no UUID fails its cast.
#[test]
fn patch_refuses_a_bad_field_before_a_bad_parent() -> Result<()> {
    let case = hierarchy();
    with_relations(async |client, pool, url| {
        seed(&client, &case).await?;
        let before = table_rows(&client, "tasks", &identity_columns()).await?;
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let answer = patch(
            &mut router,
            &format!("/api/tasks/{DESCENDANT}"),
            &json!({"category": "Bogus", "parent_task_id": "not-a-uuid"}),
        )
        .await?;
        let expected = (
            StatusCode::BAD_REQUEST,
            json!({"detail": "Invalid category 'Bogus'. Expected one of: code, config, docs, manual, planning, refactor, research, test."}),
        );
        ensure!(
            answer == expected,
            "answered {answer:?}, expected {expected:?}"
        );
        ensure!(
            table_rows(&client, "tasks", &identity_columns()).await? == before,
            "a refused request changed a task"
        );
        Ok(())
    })
}

/// Ruling 50: a caller confined to one project reaches no parent outside it. Naming another
/// project's task answers exactly what a missing parent answers, and that task is neither
/// locked (a lock held on it does not stall the request) nor changed. An unconfined caller
/// keeps Python's answer and sets the parent. In the daemon the front door refuses a confined
/// cookie on this route first (Python's recorded 403); this is the route's own confinement.
#[test]
fn patch_confines_a_new_parent_to_the_callers_project() -> Result<()> {
    let case = hierarchy();
    with_relations(async |client, pool, url| {
        seed(&client, &case).await?;
        let foreign_project = "6f1b1c0e-5d3a-4c1e-9a7b-2c8d4e6f0a01";
        let foreign = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0901";
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{foreign_project}', 'synthetic foreign');
                 INSERT INTO tasks (id, project_id, title, priority, task_type, review_status,
                   category, review_fail_count, seq_num, path_cache, parent_task_id, labels,
                   created_at, updated_at)
                 VALUES ('{foreign}', '{foreign_project}', 'Synthetic foreign task', 2, 'task',
                   'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-03T00:00:00Z',
                   '2026-01-03T00:00:00Z');"
            ))
            .await?;
        let before = table_rows(&client, "tasks", &identity_columns()).await?;
        let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let path = format!("/api/tasks/{DESCENDANT}");
        let body = json!({"parent_task_id": foreign});
        let confined = || {
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "update-user".into(),
                project_id: HIERARCHY_PROJECT.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }))
        };

        client.batch_execute("BEGIN").await?;
        client
            .execute(
                "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&foreign],
            )
            .await?;
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            patch_as(&mut router, confined(), &path, &body),
        )
        .await;
        client.batch_execute("ROLLBACK").await?;
        let answer =
            answer.map_err(|_| anyhow!("the confined request waited on the foreign row"))??;
        let missing = (
            StatusCode::BAD_REQUEST,
            json!({"detail": format!("Task {foreign} not found")}),
        );
        ensure!(
            answer == missing,
            "confined: answered {answer:?}, expected {missing:?}"
        );
        // A parent that exists nowhere answers the same, confined or not; unconfined, it is
        // refused by the parent check itself.
        let absent = "08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b09ff";
        let absent_body = json!({"parent_task_id": absent});
        let expected = (
            StatusCode::BAD_REQUEST,
            json!({"detail": format!("Task {absent} not found")}),
        );
        for answer in [
            patch_as(&mut router, confined(), &path, &absent_body).await?,
            patch(&mut router, &path, &absent_body).await?,
        ] {
            ensure!(
                answer == expected,
                "a missing parent answered {answer:?}, expected {expected:?}"
            );
        }
        ensure!(
            table_rows(&client, "tasks", &identity_columns()).await? == before,
            "a confined refusal changed a task"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a confined refusal published"
        );

        let (status, task) = patch(&mut router, &path, &body).await?;
        ensure!(
            status == StatusCode::OK && task["parent_task_id"] == foreign,
            "unconfined: answered {status} {task}"
        );
        Ok(())
    })
}
