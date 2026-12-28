//! Python's recorded HTTP task writes, replayed with their recorded row deltas (order 5162).
//!
//! Every case runs its recording's own seed and request through the Tasks family router and is
//! held to the recorded status, content type and body, the rows its `db_delta` names before and
//! after the call, and the `task_event` frames. A refusal's recorded delta is empty, so it must
//! leave those rows as they were. A recorded 422 answers the same body with the `Validation`
//! class's 400 (`tests/fixtures/tasks_validation_waivers.json`).
//!
//! Two parts of a recording are treated differently. The claim that seeds
//! `tasks_http_release_claimed` is written by the native claim the HTTP route performs, because
//! that route needs ports this router does not bind. A frame's own `timestamp` is checked alone
//! and not ranked against the row times, because the process clock stamps the frame and the
//! database clock stamps the rows.
//!
//! A test runs all its cases and reports every difference of each: the answer, the rows and the
//! frames are checked independently, so a differing answer hides no write. An expectation
//! here is never changed to what the native route answers: a difference is a finding.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::family::TasksFamily;
use gobby_tasks::write::claims::{Claim, ClaimMode, ClaimPath, claim_task};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use tower_service::Service;

use super::http_update::{ChildrenClosed, generated, large_body};
use super::recorded_delta::{Unit, compare_delta, report, snapshot};
use super::{FENCE, RecordingPublisher, bound_router, with_relations};

/// `tasks_http_dependency_add_cross_project_blocker`'s second project, as its seed names it.
const PEER: &str = "4f467ff5-9bb2-5be2-ab6c-38c0312bc31e";

struct Recorded {
    name: &'static str,
    json: &'static str,
    sql: Option<&'static str>,
}

macro_rules! recorded {
    ($name:literal) => {
        Recorded {
            name: $name,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: None,
        }
    };
    ($name:literal, seeded) => {
        Recorded {
            name: $name,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: Some(include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            ))),
        }
    };
}

/// The recording with every `@large_body:N@` written out.
fn expanded(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            large_body(text).map_or_else(|| value.clone(), |size| json!(generated(size)))
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(name, value)| (name.clone(), expanded(value)))
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(expanded).collect()),
        other => other.clone(),
    }
}

/// Sends the recorded request as the operator and answers status, content type and body.
async fn send(router: &mut Router, request: &Value) -> Result<(u16, Value, Value)> {
    let path = request["path"].as_str().context("request path")?;
    let query: Vec<String> = request["query"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| format!("{name}={}", value.as_str().unwrap_or_default()))
        .collect();
    let uri = if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", query.join("&"))
    };
    let mut builder = Request::builder()
        .method(request["method"].as_str().context("request method")?)
        .uri(uri)
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "recordings-user".into(),
            machine_id: "recordings-machine".into(),
            key_id: "recordings-key".into(),
        }));
    for (name, value) in request["headers"].as_object().into_iter().flatten() {
        builder = builder.header(name, value.as_str().context("request header")?);
    }
    let body = match &request["body"] {
        Value::Null => Body::empty(),
        body => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
    };
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(builder.body(body)?).await?;
    let status = response.status().as_u16();
    let content_type = match response.headers().get(header::CONTENT_TYPE) {
        Some(value) => json!(value.to_str()?),
        None => Value::Null,
    };
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024).await?;
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Ok((status, content_type, body))
}

/// Writes the recording's project, the peer project or a seeded session.
async fn seed_owner(
    client: &Client,
    case: &Recorded,
    project: &str,
    step: &Value,
) -> Result<Option<String>> {
    if let Some(named) = step.get("project") {
        let (id, name) = match named["as"].as_str() {
            None => (project, case.name.to_owned()),
            Some("peer") => (PEER, format!("{}/peer", case.name)),
            Some(other) => anyhow::bail!("unknown seed project {other}"),
        };
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&id, &name],
            )
            .await?;
        return Ok(None);
    }
    let principal = &step["principal"];
    ensure!(principal["kind"] == "session", "unknown seed step {step}");
    let label = principal["label"].as_str().context("principal label")?;
    let external = format!("{}/{label}", case.name);
    let session = client
        .query_one(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), $1::text || '@example.invalid', $1::text, 'unused')
                RETURNING id
             ), machine AS (
                INSERT INTO machines (id, owner_user_id)
                SELECT gen_random_uuid(), id FROM owner RETURNING id
             )
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, status)
             SELECT gen_random_uuid(), $1::text, id, 'claude', $2::text::uuid, 1, 'active'
             FROM machine
             RETURNING id::text",
            &[&external, &project],
        )
        .await?
        .get(0);
    Ok(Some(session))
}

/// The recording's seed steps in order.
async fn seed(
    client: &Client,
    pool: &Pool,
    router: &mut Router,
    case: &Recorded,
    recording: &Value,
) -> Result<()> {
    let project = recording["request"]["headers"]["X-Gobby-Project-Id"]
        .as_str()
        .context("the recorded project")?;
    let mut session = None;
    for step in recording["seed"].as_array().context("seed steps")? {
        if step.get("sql").is_some() {
            let sql = case
                .sql
                .context("the recording's seed SQL is not included")?;
            client.batch_execute(sql).await?;
            continue;
        }
        let Some(request) = step.get("http") else {
            session = seed_owner(client, case, project, step).await?.or(session);
            continue;
        };
        let path = request["path"].as_str().context("seed path")?;
        let claimed = path
            .strip_prefix("/api/tasks/")
            .and_then(|path| path.strip_suffix("/claim"));
        if let Some(task_id) = claimed {
            ensure!(
                request["body"] == json!({"session_id": "#1"}),
                "seed {request}"
            );
            let claim = Claim {
                task_id,
                session_id: session.as_deref().context("the seed claim's session")?,
                mode: ClaimMode::Guarded,
                path: ClaimPath::Http,
                handed: false,
            };
            claim_task(pool, &claim).await?;
        } else {
            let (status, _, body) = send(router, request).await?;
            ensure!(status == 200, "seed request {path}: {status} {body}");
        }
    }
    Ok(())
}

/// Holds the published frames to the recorded ones and answers the ids the recording masks.
fn compare_frames(
    recording: &Value,
    publisher: &RecordingPublisher,
    differences: &mut Vec<String>,
) -> Result<BTreeMap<u64, String>> {
    let effects = recording["side_effects"]
        .as_array()
        .context("side effects")?;
    ensure!(
        effects.len() == 1 && effects[0]["channel"] == "ws_publish",
        "recorded effects"
    );
    let mut wanted = effects[0]["recorded"]
        .as_array()
        .context("recorded frames")?
        .clone();
    let publications = publisher.publications.lock().unwrap();
    let mut frames: Vec<Value> = publications.iter().map(|p| p.event.clone()).collect();
    for (index, (recorded, frame)) in wanted.iter_mut().zip(&mut frames).enumerate() {
        let recorded = recorded.as_object_mut().context("recorded frame")?;
        let stamp = frame.as_object_mut().and_then(|f| f.remove("timestamp"));
        let at = format!("frames/{index}/timestamp");
        let mut unit = Unit::default();
        unit.compare(
            &at,
            &recorded.remove("timestamp").context("recorded timestamp")?,
            &stamp.unwrap_or_default(),
        );
        unit.finish(&at, differences);
    }
    let mut unit = Unit::default();
    unit.compare("frames", &Value::Array(wanted), &Value::Array(frames));
    // The publisher looks for the frame's row: a committed write has it, a committed delete not.
    if !publications.iter().all(|p| {
        p.frames == vec![p.event.clone()] && p.committed == (p.event["event"] != "task_deleted")
    }) {
        differences.push("a frame was sent unframed or before its write committed".into());
    }
    Ok(unit.finish("frames", differences))
}

/// Replays one case and adds its differences to `differences`. An `Err` is a broken recording or
/// a failed request or query, not a difference.
async fn replay(
    client: &Client,
    url: &str,
    pool: &Pool,
    case: &Recorded,
    differences: &mut Vec<String>,
) -> Result<()> {
    let recording = expanded(&serde_json::from_str(case.json)?);
    ensure!(
        recording["name"] == case.name,
        "the file holds another case"
    );
    let table = if case.name.starts_with("tasks_http_comment_") {
        "task_comments"
    } else {
        "tasks"
    };
    let publisher = Arc::new(RecordingPublisher::new(url.to_owned(), table));
    let routed = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-task-recordings-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(FENCE, 1));
    let mut router = bound_router(
        routed,
        Arc::clone(&publisher),
        Some(Arc::new(ChildrenClosed)),
    )
    .await?;
    seed(client, pool, &mut router, case, &recording).await?;
    publisher.publications.lock().unwrap().clear();

    let entries = recording["db_delta"].as_array().context("db_delta")?;
    ensure!(!entries.is_empty(), "no recorded delta");
    let mut before = Vec::new();
    for entry in entries {
        before.push(snapshot(client, entry).await?);
    }
    let (status, content_type, answer) = send(&mut router, &recording["request"]).await?;

    let response = &recording["response"];
    let expected = match response["status"].as_u64().context("recorded status")? {
        422 => 400,
        other => other,
    };
    if u64::from(status) != expected {
        differences.push(format!("answered {status} {answer}, recorded {expected}"));
    }
    if content_type != response["headers"]["content-type"] {
        differences.push(format!("answered {content_type}"));
    }
    if response["body"]["id"] == "@seq:1@" {
        // A dependency's masked id is in no recorded delta, so it is held to the stored edge.
        let stored: Option<i64> = client
            .query_opt(
                "SELECT id::bigint FROM task_dependencies
                 WHERE task_id::text = $1 AND depends_on::text = $2 AND dep_type = $3",
                &[
                    &answer["task_id"].as_str(),
                    &answer["depends_on"].as_str(),
                    &answer["dep_type"].as_str(),
                ],
            )
            .await?
            .map(|row| row.get(0));
        if stored.is_none() || answer["id"].as_i64() != stored {
            differences.push(format!("answered {answer}, stored {stored:?}"));
        }
    }
    // A comment holds `datetime`s, which FastAPI encodes with `Z`; a task's and a dependency's
    // `to_dict` write `isoformat()` (`+00:00`).
    let encoded = case.name.starts_with("tasks_http_comment_");
    let mut answered = Unit::answer(if encoded { "Z" } else { "+00:00" });
    answered.compare("answer", &response["body"], &answer);
    let answered = answered.finish("answer", differences);

    let mut named = Vec::new();
    for (entry, before) in entries.iter().zip(&before) {
        let after = snapshot(client, entry).await?;
        named.push(compare_delta(entry, before, &after, differences)?);
    }
    named.push(compare_frames(&recording, &publisher, differences)?);
    // These recordings mask one id at most, the new row's, so all three places must name it.
    for ids in named {
        if !ids.is_empty() && ids != answered {
            differences.push(format!(
                "the answer names {answered:?}, the rows or frames {ids:?}"
            ));
        }
    }
    Ok(())
}

fn replay_all(cases: &[Recorded]) -> Result<()> {
    with_relations(async |client, pool, url| {
        let mut replayed = Vec::new();
        for case in cases {
            let mut differences = Vec::new();
            if let Err(error) = replay(&client, &url, &pool, case, &mut differences).await {
                differences.push(format!("{error:#}"));
            }
            replayed.push((case.name, differences));
        }
        report(&replayed)
    })
}

#[test]
fn close_replays_pythons_recorded_rows() -> Result<()> {
    let mut replayed = Vec::new();
    for case in [
        recorded!("tasks_http_close_no_body", seeded),
        recorded!("tasks_http_close_reason", seeded),
        recorded!("tasks_http_close_sessionless_default", seeded),
        recorded!("tasks_http_close_ancestor_auto_close", seeded),
        recorded!("tasks_http_close_epic_ancestor", seeded),
        recorded!("tasks_http_close_missing"),
        recorded!("tasks_http_close_reason_121_chars", seeded),
    ] {
        let mut differences = Vec::new();
        let result = with_relations(async |client, pool, url| {
            replay(&client, &url, &pool, &case, &mut differences).await
        });
        if let Err(error) = result {
            differences.push(format!("{error:#}"));
        }
        replayed.push((case.name, differences));
    }
    assert!(
        replayed
            .iter()
            .all(|(_, differences)| differences.is_empty()),
        "recorded close mismatches: {replayed:#?}"
    );
    Ok(())
}

#[test]
fn compares_the_recorded_operator_close_without_writing() -> Result<()> {
    with_relations(async |client, pool, url| {
        let case = recorded!("tasks_http_authority_http_operator_close", seeded);
        let recording = expanded(&serde_json::from_str(case.json)?);
        let request = &recording["request"];
        let path = request["path"].as_str().context("recorded path")?;
        let project = request["headers"]["X-Gobby-Project-Id"]
            .as_str()
            .context("recorded project")?;
        seed(&client, &pool, &mut Router::new(), &case, &recording).await?;
        let task_rows = async || -> Result<Value> {
            Ok(client
                .query_one(
                    "SELECT jsonb_agg(to_jsonb(tasks) ORDER BY id) FROM tasks",
                    &[],
                )
                .await?
                .get(0))
        };

        let publisher = Arc::new(RecordingPublisher::new(url, "tasks"));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: publisher.clone(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: Default::default(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family = TasksFamily::new();
        let family: &dyn RouteFamily<()> = &family;
        family
            .start(&context)
            .await
            .map_err(|error| anyhow::anyhow!("starting Tasks test family: {error:?}"))?;

        let check =
            async |path: &str, admission: Admission, status, body: &Value, answer: &Value| {
                let (parts, ()) = Request::post(path)
                    .header("X-Gobby-Project-Id", project)
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(admission)
                    .body(())?
                    .into_parts();
                Ok::<_, anyhow::Error>(
                    family
                        .check_proxied(
                            &parts,
                            &serde_json::to_vec(body)?,
                            status,
                            &serde_json::to_vec(answer)?,
                        )
                        .await,
                )
            };
        let operator = Admission::Admitted(Caller::BreakGlass);
        let ok = StatusCode::OK;
        let body = &request["body"];
        let mut answer = recording["response"]["body"].clone();
        let stamp = "2026-02-01T00:00:00+00:00";
        answer["closed_at"] = json!(stamp);
        answer["updated_at"] = json!(stamp);
        answer["state"]["closed_at"] = json!(stamp);

        let (parts, ()) = Request::post(path)
            .header("X-Gobby-Project-Id", project)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(operator.clone())
            .body(())?
            .into_parts();
        let unbound = TasksFamily::new();
        assert_eq!(
            RouteFamily::<()>::check_proxied(
                &unbound,
                &parts,
                &serde_json::to_vec(body)?,
                ok,
                &serde_json::to_vec(&answer)?,
            )
            .await,
            ProxiedCheck::Mismatch("read_unavailable".into())
        );

        let before = task_rows().await?;
        let still_open = check(path, operator.clone(), ok, body, &answer).await?;
        assert_eq!(task_rows().await?, before);

        // Install the recorded committed outcome as fixture state. The full-daemon replay
        // obtains that outcome from the single Python POST.
        let id = answer["id"].as_str().context("recorded task")?;
        assert_eq!(
            client
                .execute(
                    "UPDATE tasks SET closed_at = $2::text::timestamptz,
                         updated_at = $2::text::timestamptz, closed_reason = 'done',
                         claimed_by_session_id = NULL, state_bucket = 'closed'
                     WHERE id = $1::text::uuid",
                    &[&id, &stamp],
                )
                .await?,
            1
        );
        let committed = task_rows().await?;
        let verified = check(path, operator.clone(), ok, body, &answer).await?;
        let wrong_id = "00000000-0000-4000-8000-000000000001";
        let wrong_target = format!("/api/tasks/{wrong_id}/close");
        let wrong_target = check(&wrong_target, operator.clone(), ok, body, &answer).await?;
        let mut forged = answer.clone();
        forged["id"] = json!(wrong_id);
        let wrong_answer = check(path, operator.clone(), ok, body, &forged).await?;
        let wrong_reason = check(
            path,
            operator.clone(),
            ok,
            &json!({"reason": "other"}),
            &answer,
        )
        .await?;

        let confined = Admission::Admitted(Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: project.into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }));
        for (path, admission, status, body) in [
            (path, Admission::Unauthenticated, ok, body.clone()),
            (path, confined, ok, body.clone()),
            ("/api/tasks", operator.clone(), ok, body.clone()),
            (
                path,
                operator.clone(),
                StatusCode::BAD_REQUEST,
                body.clone(),
            ),
            (path, operator, ok, json!({"commit_sha": "abcdef"})),
        ] {
            assert_eq!(
                check(path, admission, status, &body, &answer).await?,
                ProxiedCheck::Skipped
            );
        }
        assert_eq!(task_rows().await?, committed);
        assert!(publisher.publications.lock().unwrap().is_empty());
        assert_eq!(
            [
                verified,
                still_open,
                wrong_target,
                wrong_answer,
                wrong_reason
            ],
            [
                ProxiedCheck::Verified,
                ProxiedCheck::Mismatch("/state/is_closed".into()),
                ProxiedCheck::Mismatch("/task".into()),
                ProxiedCheck::Mismatch("/id".into()),
                ProxiedCheck::Mismatch("/closed_reason".into()),
            ]
        );
        Ok(())
    })
}

#[test]
fn create_replays_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!("tasks_http_create_minimal"),
        recorded!("tasks_http_create_code_without_domain"),
        recorded!("tasks_http_create_with_parent", seeded),
        recorded!("tasks_http_create_all_fields"),
        recorded!("tasks_http_create_bad_category"),
        recorded!("tasks_http_create_closed_parent", seeded),
        recorded!("tasks_http_create_large_body"),
        recorded!("tasks_http_create_missing_parent_500"),
        recorded!("tasks_http_create_null_category"),
        recorded!("tasks_http_create_null_description"),
        recorded!("tasks_http_create_null_implementation_domain"),
        recorded!("tasks_http_create_null_labels"),
        recorded!("tasks_http_create_null_parent_task_id"),
        recorded!("tasks_http_create_null_project_id"),
        recorded!("tasks_http_create_null_validation_criteria"),
        recorded!("tasks_http_create_seq_reuse_after_delete", seeded),
        recorded!("tasks_http_create_bad_type"),
        recorded!("tasks_http_create_missing_title"),
        recorded!("tasks_http_create_null_priority"),
        recorded!("tasks_http_create_null_task_type"),
    ])
}

#[test]
fn delete_replays_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!("tasks_http_delete_vacated_parent", seeded),
        recorded!("tasks_http_delete_cascade", seeded),
        recorded!("tasks_http_delete_children_409", seeded),
        recorded!("tasks_http_delete_dependents_409", seeded),
        recorded!("tasks_http_delete_leaf", seeded),
        recorded!("tasks_http_delete_missing"),
    ])
}

#[test]
fn comments_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!("tasks_http_comment_create_ok", seeded),
        recorded!("tasks_http_comment_create_reply", seeded),
        recorded!("tasks_http_comment_create_free_form_type", seeded),
        recorded!("tasks_http_comment_create_large_body", seeded),
        recorded!("tasks_http_comment_create_missing_task"),
        recorded!("tasks_http_comment_create_protected_on_missing_task"),
        recorded!("tasks_http_comment_delete_ok", seeded),
        recorded!("tasks_http_comment_delete_missing", seeded),
    ])
}

#[test]
fn dependencies_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!("tasks_http_dependency_add_blocks", seeded),
        recorded!("tasks_http_dependency_add_repeat", seeded),
        recorded!("tasks_http_dependency_add_related", seeded),
        recorded!("tasks_http_dependency_add_discovered_from", seeded),
        recorded!("tasks_http_dependency_add_cross_project_blocker", seeded),
        recorded!("tasks_http_dependency_add_cycle_409", seeded),
        recorded!("tasks_http_dependency_add_missing", seeded),
        recorded!("tasks_http_dependency_add_self", seeded),
        recorded!("tasks_http_dependency_add_bad_dep_type", seeded),
        recorded!("tasks_http_dependency_remove_blocks", seeded),
        recorded!("tasks_http_dependency_remove_missing", seeded),
        recorded!("tasks_http_dependency_remove_related_404", seeded),
    ])
}

#[test]
fn lifecycle_posts_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!("tasks_http_release_claimed", seeded),
        recorded!("tasks_http_release_unclaimed", seeded),
        recorded!("tasks_http_escalate_ok", seeded),
        recorded!("tasks_http_escalate_empty_reason", seeded),
        recorded!("tasks_http_de_escalate_ok", seeded),
        recorded!("tasks_http_reopen_ok", seeded),
        recorded!("tasks_http_reopen_reopened_ancestors", seeded),
    ])
}
