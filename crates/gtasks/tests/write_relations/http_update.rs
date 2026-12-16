//! `PATCH /api/tasks/{id}` (`tasks.py:345-393`) on the Tasks family router (RED 3653).
//!
//! Python's recorded calls replay over each recording's own seed in its own project: the
//! status and body exactly, with `@ts:N@` taking the answered timestamp and
//! `@large_body:N@` the generated text, every recorded row delta, and the `task_updated`
//! frames. The route runs no mutation policy, as Python's calls storage directly, and a UUID
//! names its task in any project (ruling 50). Statuses and bodies are the recordings', 422 and
//! 500 included (coordinator ruling fde6a478). Labels wait for the labels pair and refuse
//! the whole request until then (a declared difference). Cases marked source-derived have no
//! recording.

use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use tower_service::Service;

use super::{RecordingPublisher, family_router, with_relations};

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

/// The answer the route gives to any `labels` key until the labels pair lands.
const LABELS_WAIT: &str = "PATCH /api/tasks/{id} cannot change labels yet.";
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

fn generated(size: usize) -> String {
    UNIT_TEXT.repeat(size / UNIT_TEXT.len() + 1)[..size].to_owned()
}

/// The size a `@large_body:N@` placeholder names, if `text` is one.
fn large_body(text: &str) -> Option<usize> {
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
    let request = Request::builder()
        .method(Method::PATCH)
        .uri(path)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "update-user".into(),
            machine_id: "update-machine".into(),
            key_id: "update-key".into(),
        }))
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
    let mut router = family_router(pool, Arc::clone(&publisher)).await?;
    let path = recording["request"]["path"].as_str().unwrap_or_default();
    let body = unmasked(&recording["request"]["body"], &Value::Null);
    let (status, answer) = patch(&mut router, path, &body).await?;
    let expected = unmasked(&recording["response"]["body"], &answer);
    ensure!(
        recording["response"]["status"] == status.as_u16() && expected == answer,
        "{}: answered {status} {answer:.400}, recorded {} {expected:.400}",
        case.name,
        recording["response"]["status"],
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

/// Python's 21 recorded admitted PATCH calls other than the deferred labels pair.
#[test]
fn patch_replays_pythons_recorded_updates() -> Result<()> {
    for case in recorded_cases() {
        with_relations(async |client, pool, url| replay(&client, &url, pool, &case).await)?;
    }
    Ok(())
}

/// Labels wait for the labels pair: a body naming `labels`, null included, refuses the whole
/// request with one fixed 400 answer, writes nothing and publishes nothing.
#[test]
fn patch_refuses_labels_until_the_labels_pair() -> Result<()> {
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
        with_relations(async |client, pool, url| {
            seed(&client, &case).await?;
            let recording: Value = serde_json::from_str(case.json)?;
            let columns: Vec<String> = ["id", "title", "labels", "updated_at"]
                .map(str::to_owned)
                .to_vec();
            let before = table_rows(&client, "tasks", &columns).await?;
            let publisher = Arc::new(RecordingPublisher::new(url.clone(), "tasks"));
            let mut router = family_router(pool, Arc::clone(&publisher)).await?;
            let mut body = recording["request"]["body"].clone();
            body["title"] = json!("Unused");
            let answer = patch(
                &mut router,
                recording["request"]["path"].as_str().unwrap_or_default(),
                &body,
            )
            .await?;
            ensure!(
                answer == (StatusCode::BAD_REQUEST, json!({"detail": LABELS_WAIT})),
                "{}: answered {answer:?}",
                case.name
            );
            ensure!(
                table_rows(&client, "tasks", &columns).await? == before,
                "{}: a refused request changed a task",
                case.name
            );
            ensure!(
                publisher.publications.lock().unwrap().is_empty(),
                "{}: a refused request published",
                case.name
            );
            Ok(())
        })?;
    }
    Ok(())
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
