mod support;

#[path = "write_relations/http_claim_edits.rs"]
mod http_claim_edits;
#[path = "write_relations/http_delete.rs"]
mod http_delete;
#[path = "write_relations/http_lifecycle.rs"]
mod http_lifecycle;
#[path = "write_relations/http_recordings.rs"]
mod http_recordings;
#[path = "write_relations/http_update.rs"]
mod http_update;
#[path = "write_relations/http_validation.rs"]
mod http_validation;
#[path = "support/recorded_delta.rs"]
mod recorded_delta;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::closure::{ClosureEvaluator, ClosureEvaluatorPort};
use gobby_tasks::family::TasksFamily;
use gobby_tasks::files::get_artifacts;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::annotations::{
    IsolationFamily, append_description_section, clear_isolation_pair, replace_declared_files,
    set_artifacts_atomic,
};
use gobby_test_support::hub_guard::database_url_for_tests;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use tower_service::Service;

use support::{BLOCKER, CHILD, FOREIGN, PROJECT, ROOT, with_database_url};

const FENCE: &str = "task-relations-test";
const OTHER_COMMENT: &str = "52000000-0000-4000-8000-000000000001";
const PROTECTED_COMMENT: &str = "52000000-0000-4000-8000-000000000002";
const WORKTREE: &str = "52000000-0000-4000-8000-000000000003";
const BASE: &str = "370f771a3f7ab6bab858639c83ba753c408b9a05";

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

fn with_relations(test: impl AsyncFnOnce(Client, Pool, String) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&FENCE],
            )
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-relations-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(client, pool, url).await
    })
}

struct Publication {
    event: Value,
    frames: Vec<Value>,
    /// Whether another connection saw the frame's `task.id` row while publishing.
    committed: bool,
}

/// Records each publication with whether `table` held the frame's `task.id` row, read
/// from a separate connection, so only committed state is visible.
struct RecordingPublisher {
    database_url: String,
    table: &'static str,
    publications: Mutex<Vec<Publication>>,
}

impl RecordingPublisher {
    fn new(database_url: String, table: &'static str) -> Self {
        Self {
            database_url,
            table,
            publications: Mutex::default(),
        }
    }
}

impl FramePublisher for RecordingPublisher {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let id = filter["task"]["id"].as_str().ok_or(PublishRefused)?;
        let probe = format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = $1::text::uuid)",
            self.table
        );
        // Query on a separate thread because the synchronous publisher runs inside Tokio.
        // Read before returning from publication so a later commit cannot satisfy the check.
        let committed = std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<bool> {
                    let mut reader = connect_readwrite_without_grant(&self.database_url)?;
                    Ok(reader.query_one(&probe, &[&id])?.get(0))
                })
                .join()
        })
        .map_err(|_| PublishRefused)?
        .map_err(|_| PublishRefused)?;
        let frames = frames
            .iter()
            .map(|frame| serde_json::from_str(frame))
            .collect::<serde_json::Result<_>>()
            .map_err(|_| PublishRefused)?;
        self.publications
            .lock()
            .map_err(|_| PublishRefused)?
            .push(Publication {
                event: filter.clone(),
                frames,
                committed,
            });
        Ok(())
    }
}

/// The Tasks family router with an allowing synthetic closure evaluator bound.
async fn family_router(pool: Pool, publisher: Arc<RecordingPublisher>) -> Result<Router> {
    let evaluator = Arc::new(http_delete::Synthetic::allowing());
    bound_router(pool, publisher, Some(evaluator)).await
}

/// The Tasks family router with `evaluator` bound through the family context, or none.
async fn bound_router(
    pool: Pool,
    publisher: Arc<RecordingPublisher>,
    evaluator: Option<Arc<dyn ClosureEvaluator>>,
) -> Result<Router> {
    homed_router(pool, publisher, evaluator, PathBuf::new()).await
}

/// [`bound_router`] with the daemon's home directory, for a route that reads the machine id.
async fn homed_router(
    pool: Pool,
    publisher: Arc<RecordingPublisher>,
    evaluator: Option<Arc<dyn ClosureEvaluator>>,
    home: PathBuf,
) -> Result<Router> {
    let mut extensions = Extensions::new();
    if let Some(evaluator) = evaluator {
        extensions.insert(ClosureEvaluatorPort(evaluator));
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home,
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let family = TasksFamily::new();
    RouteFamily::<()>::start(&family, &context)
        .await
        .map_err(|error| anyhow::anyhow!("starting Tasks test family: {error:?}"))?;
    Ok(family.router())
}

async fn comment_request(
    router: &mut Router,
    method: Method,
    comment_id: Option<&str>,
    body: Value,
) -> Result<(StatusCode, Value)> {
    let path = match comment_id {
        Some(id) => format!("/api/tasks/{ROOT}/comments/{id}"),
        None => format!("/api/tasks/{ROOT}/comments"),
    };
    task_request(router, method, &path, body).await
}

/// One admitted API-key request to the Tasks family; a body that is not JSON is returned as text.
async fn task_request(
    router: &mut Router,
    method: Method,
    path: &str,
    body: Value,
) -> Result<(StatusCode, Value)> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "relations-user".into(),
            machine_id: "relations-machine".into(),
            key_id: "relations-key".into(),
        }))
        .body(Body::from(body.to_string()))?;
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Ok((status, body))
}

async fn comment_rows(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT coalesce(jsonb_agg(jsonb_build_array(id, task_id, parent_comment_id, author_type, body)
                                  ORDER BY id), '[]'::jsonb)
         FROM task_comments",
        &[],
    ).await?.get(0))
}

fn python_http_response(case: &Value, actual: (StatusCode, Value)) -> Result<()> {
    ensure!(
        case["response"]["status"] == actual.0.as_u16() && case["response"]["body"] == actual.1,
        "{} returned {} {}, expected {}",
        case["name"],
        actual.0,
        actual.1,
        case["response"],
    );
    Ok(())
}

/// The dependency routes resolve the blocker as storage `get_task(ref, project_id=
/// task.project_id)` (tasks_dependency_routes.py:160-185, storage/tasks/_read.py:19-46): a
/// reference holding a `#` resolves in the task's project and checks its qualifier (#26234),
/// and a UUID must name a task of that project. Adding answers 400, removing 404.
#[test]
fn dependency_routes_resolve_blockers_in_the_tasks_project() -> Result<()> {
    database_url_for_tests()?;
    with_relations(async |_client, pool, url| {
        let mut router = family_router(
            pool,
            Arc::new(RecordingPublisher::new(url, "task_comments")),
        )
        .await?;
        let add = format!("/api/tasks/{ROOT}/dependencies");
        let unknown = "20000000-0000-0000-0000-0000000000ff";
        for (blocker, detail) in [
            (
                "seed-other#1",
                "Task reference 'seed-other#1' does not match scoped project 'seed-primary'"
                    .to_owned(),
            ),
            (FOREIGN, format!("Task {FOREIGN} not found in project")),
            (unknown, format!("Task {unknown} not found in project")),
            ("seed-primary", "Task seed-primary not found".to_owned()),
        ] {
            assert_eq!(
                task_request(
                    &mut router,
                    Method::POST,
                    &add,
                    json!({"depends_on": blocker})
                )
                .await?,
                (StatusCode::BAD_REQUEST, json!({"detail": detail})),
                "{blocker}"
            );
        }
        let (status, edge) = task_request(
            &mut router,
            Method::POST,
            &add,
            json!({"depends_on": "seed-primary#5"}),
        )
        .await?;
        assert_eq!(
            (status, &edge["task_id"], &edge["depends_on"]),
            (StatusCode::CREATED, &json!(ROOT), &json!(BLOCKER)),
            "{edge}"
        );
        assert_eq!(
            task_request(
                &mut router,
                Method::DELETE,
                &format!("{add}/{FOREIGN}"),
                Value::Null
            )
            .await?,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": format!("Task {FOREIGN} not found in project")}),
            ),
        );
        assert_eq!(
            task_request(
                &mut router,
                Method::DELETE,
                &format!("{add}/seed-primary%235"),
                Value::Null
            )
            .await?,
            (
                StatusCode::OK,
                json!({"removed": true, "task_id": ROOT, "depends_on": BLOCKER}),
            ),
        );
        ensure!(
            edge["created_at"]
                .as_str()
                .is_some_and(|time| time.ends_with("+00:00")),
            "HTTP created_at is not Python's UTC +00:00: {}",
            edge["created_at"]
        );
        Ok(())
    })
}

#[test]
fn comments_keep_thread_and_evidence_integrity() -> Result<()> {
    with_relations(async |client, pool, url| {
        client
            .execute(
                "INSERT INTO task_comments (id, task_id, author, author_type, body)
             VALUES ($1::text::uuid, $2::text::uuid, 'tester', 'session', 'other task'),
                    ($3::text::uuid, $4::text::uuid, 'tester', 'task_attestation', 'protected')",
                &[&OTHER_COMMENT, &CHILD, &PROTECTED_COMMENT, &ROOT],
            )
            .await?;
        let publisher = Arc::new(RecordingPublisher::new(url, "task_comments"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;

        for (create, delete) in [
            (
                recording!("tasks_http_comment_create_protected_task_attestation"),
                recording!("tasks_http_comment_delete_protected_task_attestation"),
            ),
            (
                recording!("tasks_http_comment_create_protected_task_step"),
                recording!("tasks_http_comment_delete_protected_task_step"),
            ),
            (
                recording!("tasks_http_comment_create_protected_task_claim_flow"),
                recording!("tasks_http_comment_delete_protected_task_claim_flow"),
            ),
            (
                recording!("tasks_http_comment_create_protected_close_receipt"),
                recording!("tasks_http_comment_delete_protected_close_receipt"),
            ),
            (
                recording!("tasks_http_comment_create_protected_system_migration"),
                recording!("tasks_http_comment_delete_protected_system_migration"),
            ),
        ] {
            let body = &create["request"]["body"];
            let kind = body["author_type"]
                .as_str()
                .context("recorded protected kind")?;
            let author = body["author"]
                .as_str()
                .context("recorded protected author")?;
            client
                .execute(
                    "UPDATE task_comments SET author_type = $1, author = $2 WHERE id = $3::text::uuid",
                    &[&kind, &author, &PROTECTED_COMMENT],
                )
                .await?;
            let before = comment_rows(&client).await?;
            python_http_response(
                &create,
                comment_request(&mut router, Method::POST, None, body.clone()).await?,
            )?;
            ensure!(
                comment_rows(&client).await? == before,
                "protected create changed comments"
            );
            python_http_response(
                &delete,
                comment_request(
                    &mut router,
                    Method::DELETE,
                    Some(PROTECTED_COMMENT),
                    Value::Null,
                )
                .await?,
            )?;
            ensure!(
                comment_rows(&client).await? == before,
                "protected delete changed comments"
            );
        }
        let cross_task = recording!("tasks_http_comment_create_cross_task_parent_400");
        let other_delete = recording!("tasks_http_comment_delete_other_task");
        let mut cross_body = cross_task["request"]["body"].clone();
        cross_body["parent_comment_id"] = json!(OTHER_COMMENT);
        let before = comment_rows(&client).await?;
        for (case, method, id, body) in [
            (&cross_task, Method::POST, None, cross_body),
            (
                &other_delete,
                Method::DELETE,
                Some(OTHER_COMMENT),
                Value::Null,
            ),
        ] {
            python_http_response(case, comment_request(&mut router, method, id, body).await?)?;
            ensure!(
                comment_rows(&client).await? == before,
                "{} changed comment rows",
                case["name"]
            );
        }
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refused comment published"
        );

        let reply = recording!("tasks_http_comment_create_reply");
        let mut body = reply["request"]["body"].clone();
        body["parent_comment_id"] = json!(PROTECTED_COMMENT);
        let (status, inserted) =
            comment_request(&mut router, Method::POST, None, body.clone()).await?;
        ensure!(
            status == StatusCode::OK,
            "comment creation returned {status} {inserted}"
        );
        let id = inserted["id"].as_str().context("created comment id")?;
        ensure!(inserted["task_id"] == ROOT && inserted["parent_comment_id"] == PROTECTED_COMMENT);
        ensure!(inserted["author_type"] == "session" && inserted["body"] == body["body"]);
        let after = comment_rows(&client).await?;
        ensure!(after.as_array().is_some_and(|rows| rows.len() == 3
            && rows.contains(&json!([
                id,
                ROOT,
                PROTECTED_COMMENT,
                "session",
                body["body"]
            ]))));
        let deleted = recording!("tasks_http_comment_delete_ok");
        python_http_response(
            &deleted,
            comment_request(&mut router, Method::DELETE, Some(id), Value::Null).await?,
        )?;
        ensure!(
            comment_rows(&client).await? == before,
            "deleting the reply changed other comments"
        );
        let observed = publisher.publications.lock().unwrap();
        ensure!(
            observed.len() == 1,
            "expected publication only for comment creation"
        );
        ensure!(observed[0].event["task"]["id"] == id);
        Ok(())
    })
}

async fn task_count(client: &Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM tasks", &[])
        .await?
        .get(0))
}

/// `broadcast_task("task_created" | "task_deleted", ...)` in `routes/tasks.py:326,409`:
/// one frame per committed create or delete, and none for a refused write.
#[test]
fn task_writes_publish_python_frames_only_after_commit() -> Result<()> {
    with_relations(async |client, pool, url| {
        let publisher = Arc::new(RecordingPublisher::new(url, "tasks"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let before = task_count(&client).await?;
        let missing = "7f000000-0000-4000-8000-000000000099";
        for (method, path, body, expected) in [
            (
                Method::POST,
                "/api/tasks".to_owned(),
                json!({"title": "refused code task", "category": "code", "project_id": PROJECT}),
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::DELETE,
                format!("/api/tasks/{ROOT}"),
                Value::Null,
                StatusCode::CONFLICT,
            ),
            (
                Method::DELETE,
                format!("/api/tasks/{BLOCKER}"),
                Value::Null,
                StatusCode::CONFLICT,
            ),
            (
                Method::DELETE,
                format!("/api/tasks/{missing}"),
                Value::Null,
                StatusCode::NOT_FOUND,
            ),
        ] {
            let (status, answer) = task_request(&mut router, method, &path, body).await?;
            ensure!(status == expected, "{path} answered {status} {answer}");
        }
        ensure!(
            task_count(&client).await? == before,
            "a refused write changed tasks"
        );
        ensure!(
            publisher.publications.lock().unwrap().is_empty(),
            "a refused task write published"
        );

        let minimal = recording!("tasks_http_create_minimal");
        let mut body = minimal["request"]["body"].clone();
        body["project_id"] = json!(PROJECT);
        let (status, created) = task_request(&mut router, Method::POST, "/api/tasks", body).await?;
        ensure!(
            status == StatusCode::CREATED,
            "create answered {status} {created}"
        );
        // `_apply_owner_ref` mutates the returned dict in place, so the body carries it too.
        ensure!(
            created.get("owner_session_ref") == Some(&Value::Null),
            "the 201 body lacks Python's owner_session_ref: {created}"
        );
        let id = created["id"]
            .as_str()
            .context("created task id")?
            .to_owned();
        let (status, deleted) = task_request(
            &mut router,
            Method::DELETE,
            &format!("/api/tasks/{id}"),
            Value::Null,
        )
        .await?;
        ensure!(status == StatusCode::OK && deleted == json!({"deleted": true, "id": id}));

        let recorded_task = &minimal["side_effects"][0]["recorded"][0]["task"];
        let keys = |value: &Value| {
            value.as_object().map(|object| {
                let mut keys = object.keys().cloned().collect::<Vec<String>>();
                keys.sort();
                keys
            })
        };
        let observed = publisher.publications.lock().unwrap();
        ensure!(
            observed.len() == 2,
            "expected task_created then task_deleted, got {}",
            observed.len()
        );
        for (publication, event, task, present) in [
            (&observed[0], "task_created", created.clone(), true),
            (
                &observed[1],
                "task_deleted",
                json!({"id": id, "owner_session_ref": null}),
                false,
            ),
        ] {
            let frame = &publication.event;
            ensure!(
                publication.frames == [frame.clone()],
                "{event} frame differs from its filter"
            );
            ensure!(
                keys(frame)
                    == Some(vec![
                        "event".into(),
                        "task".into(),
                        "task_id".into(),
                        "timestamp".into(),
                        "type".into()
                    ]),
                "{event} frame keys: {frame}"
            );
            ensure!(
                frame["type"] == "task_event"
                    && frame["event"] == event
                    && frame["task_id"] == id.as_str()
            );
            ensure!(
                frame["task"] == task,
                "{event} task payload: {}",
                frame["task"]
            );
            ensure!(
                frame["timestamp"]
                    .as_str()
                    .is_some_and(|stamp| stamp.ends_with("+00:00")),
                "{event} timestamp is not isoformat UTC: {}",
                frame["timestamp"]
            );
            ensure!(
                publication.committed == present,
                "{event} published before its commit"
            );
        }
        ensure!(
            keys(&observed[0].event["task"]) == keys(recorded_task),
            "task_created payload keys differ from Python's recorded frame"
        );
        Ok(())
    })
}

async fn artifact_batch(client: &Client, pool: &Pool) -> Result<()> {
    let fields = Map::from_iter([
        ("plan_file_path".into(), json!("plans/relation.md")),
        ("worktree_path".into(), json!("worktrees/relation")),
        ("worktree_id".into(), json!(WORKTREE)),
        ("base_commit_sha".into(), json!(BASE)),
    ]);
    let artifacts = set_artifacts_atomic(pool, ROOT, &fields)
        .await
        .context("valid atomic artifact batch")?;
    for (key, value) in fields {
        ensure!(
            artifacts.get(&key) == Some(&value),
            "artifact {key} differs"
        );
    }
    ensure!(
        artifacts["expansion_attempts"] == 0 && artifacts["plan_enhancement_converged"] == false
    );
    ensure!(get_artifacts(client, ROOT).await? == Value::Object(artifacts.clone()));

    let unknown = Map::from_iter([
        ("plan_file_path".into(), json!("plans/invalid.md")),
        ("unknown_field".into(), json!("bad")),
    ]);
    let refused = set_artifacts_atomic(pool, ROOT, &unknown).await;
    ensure!(
        matches!(&refused, Err(WriteError::Invalid(message)) if message.contains("unknown_field")),
        "{refused:?}"
    );
    let broken_pair = Map::from_iter([
        ("plan_file_path".into(), json!("plans/invalid.md")),
        ("worktree_id".into(), Value::Null),
    ]);
    let refused = set_artifacts_atomic(pool, ROOT, &broken_pair).await;
    ensure!(
        matches!(&refused, Err(WriteError::ArtifactConstraint { predicate, message })
        if predicate == "worktree_pair" && message == "worktree_path and worktree_id must be set or cleared together"),
        "{refused:?}"
    );
    ensure!(
        get_artifacts(client, ROOT).await? == Value::Object(artifacts),
        "refused batch changed stored artifacts"
    );
    Ok(())
}

async fn isolation_pair(client: &Client, pool: &Pool) -> Result<()> {
    client.execute(
        "INSERT INTO task_artifacts (task_id, worktree_path, worktree_id, base_commit_sha, plan_file_path)
         VALUES ($1::text::uuid, 'worktrees/relation', $2::text::uuid, $3, 'plans/keep.md')",
        &[&CHILD, &WORKTREE, &BASE],
    ).await?;
    let cleared = clear_isolation_pair(pool, CHILD, IsolationFamily::Worktree)
        .await
        .context("clear isolation pair")?;
    for key in ["worktree_path", "worktree_id", "base_commit_sha"] {
        ensure!(
            cleared.get(key) == Some(&Value::Null),
            "{key} was not cleared"
        );
    }
    ensure!(cleared["plan_file_path"] == "plans/keep.md");
    ensure!(get_artifacts(client, CHILD).await? == Value::Object(cleared));
    Ok(())
}

async fn description_sections(client: &Client, pool: &Pool) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET description = 'Existing' WHERE id = $1::text::uuid",
            &[&ROOT],
        )
        .await?;
    let (first, second) = tokio::join!(
        append_description_section(pool, ROOT, "First", "First body"),
        append_description_section(pool, ROOT, "Second", "Second body"),
    );
    ensure!(first.context("append first description section")?);
    ensure!(second.context("append concurrent description section")?);
    ensure!(!append_description_section(pool, ROOT, "First", "duplicate").await?);
    let refused = append_description_section(pool, ROOT, "  ", "blank heading").await;
    ensure!(
        matches!(&refused, Err(WriteError::Invalid(message)) if message == "heading must not be blank"),
        "{refused:?}"
    );
    let description: String = client
        .query_one(
            "SELECT description FROM tasks WHERE id = $1::text::uuid",
            &[&ROOT],
        )
        .await?
        .get(0);
    ensure!(
        matches!(
            description.as_str(),
            "Existing\n\n## First\nFirst body\n\n## Second\nSecond body\n"
                | "Existing\n\n## Second\nSecond body\n\n## First\nFirst body\n"
        ),
        "{description:?}"
    );
    Ok(())
}

async fn declared_rows(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT jsonb_object_agg(file_path, annotation_source) FROM task_affected_files
         WHERE task_id = $1::text::uuid",
            &[&ROOT],
        )
        .await?
        .get(0))
}

async fn declared_files(client: &Client, pool: &Pool) -> Result<()> {
    client
        .execute(
            "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
         VALUES ($1::text::uuid, 'drop.rs', 'hypothesis'), ($1::text::uuid, 'keep.rs', 'observed'),
                ($1::text::uuid, 'overlap.rs', 'observed')",
            &[&ROOT],
        )
        .await?;
    let requested = ["overlap.rs".into(), "add.rs".into(), "overlap.rs".into()];
    let stored = replace_declared_files(pool, ROOT, &requested)
        .await
        .context("replace declared files")?;
    ensure!(
        stored == ["overlap.rs", "add.rs"],
        "stored order: {stored:?}"
    );
    ensure!(
        declared_rows(client).await?
            == json!({"overlap.rs":"manual", "add.rs":"manual", "keep.rs":"observed"})
    );
    ensure!(replace_declared_files(pool, ROOT, &[]).await?.is_empty());
    ensure!(declared_rows(client).await? == json!({"keep.rs":"observed"}));
    Ok(())
}

#[test]
fn concurrent_declared_replacements_leave_one_complete_set() -> Result<()> {
    with_relations(async |mut client, pool, _| {
        let gate = client.transaction().await?;
        gate.query_one(
            "SELECT id FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&ROOT],
        )
        .await?;
        let open_gate = async {
            // Before serialization, each writer passes DELETE and waits on the FK check.
            // Once serialized, they wait here before DELETE. Include indirect blockers.
            let blocked = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let row = gate
                        .query_one(
                            "WITH RECURSIVE waiting(pid) AS (
                             SELECT pg_backend_pid()
                             UNION
                             SELECT pending.pid FROM waiting
                             JOIN pg_locks AS pending ON NOT pending.granted
                             WHERE waiting.pid = ANY(pg_blocking_pids(pending.pid))
                         )
                         SELECT count(*) FROM waiting WHERE pid <> pg_backend_pid()",
                            &[],
                        )
                        .await?;
                    if row.get::<_, i64>(0) == 2 {
                        return Ok::<_, tokio_postgres::Error>(());
                    }
                    // test-quality: allow SLEEP_IN_TEST -- bounded poll for both writers to wait on a PostgreSQL row lock
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            gate.commit().await?;
            blocked.context("both declared-file writers must reach the held task lock")??;
            Ok::<_, anyhow::Error>(())
        };
        let first = ["first-a.rs".to_owned(), "first-b.rs".to_owned()];
        let second = ["second-a.rs".to_owned(), "second-b.rs".to_owned()];
        let (opened, first_result, second_result) = tokio::join!(
            open_gate,
            replace_declared_files(&pool, ROOT, &first),
            replace_declared_files(&pool, ROOT, &second),
        );
        opened?;
        ensure!(first_result? == first && second_result? == second);
        let stored = declared_rows(&client).await?;
        ensure!(
            stored == json!({"first-a.rs": "manual", "first-b.rs": "manual"})
                || stored == json!({"second-a.rs": "manual", "second-b.rs": "manual"}),
            "concurrent replacements stored {stored}; expected one complete submitted set",
        );
        Ok(())
    })
}

#[test]
fn description_heading_matches_python_whitespace() -> Result<()> {
    with_relations(async |client, pool, _| {
        let description = "Existing\n\n##\u{1c}First\u{1f}\nOriginal body";
        client
            .execute(
                "UPDATE tasks SET description = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &description],
            )
            .await?;
        let appended =
            append_description_section(&pool, ROOT, "\u{1d}First\u{1e}", "Duplicate").await?;
        ensure!(
            !appended,
            "append duplicated a heading padded with Python whitespace"
        );
        let actual: String = client
            .query_one(
                "SELECT description FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        ensure!(
            actual == description,
            "duplicate append changed the description"
        );
        Ok(())
    })
}

#[test]
fn annotations_and_artifacts_keep_atomic_rows() -> Result<()> {
    // S1 gates native caller-facing annotations. S8 also gates observed files. The Python
    // TestUpdateObservedFiles exercises no linked commits and Git failure without replacement.
    let observed = recording!("tasks_mcp_update_observed_files_ok");
    assert_eq!(observed["response"]["result"]["commits_processed"], 1);
    assert_eq!(
        observed["response"]["result"]["files"],
        json!(["synthetic/change.txt"])
    );
    assert_eq!(
        observed["db_delta"][0]["recorded"]["added"][0]["annotation_source"],
        "observed"
    );
    let denied = recording!("tasks_ops_set_artifacts_atomic_claim_authority_required");
    assert_eq!(denied["response"]["success"], false);
    assert_eq!(denied["response"]["error_code"], "TASK_CLAIM_CONFLICT");

    with_relations(async |client, pool, _| {
        let failures = [
            artifact_batch(&client, &pool).await,
            isolation_pair(&client, &pool).await,
            description_sections(&client, &pool).await,
            declared_files(&client, &pool).await,
        ]
        .into_iter()
        .filter_map(Result::err)
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>();
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn security_review_label_has_one_authority_gate() -> Result<()> {
    // Dormant native cases wait on S1, and replacement through HTTP PATCH also waits on S10.
    // Python test_security_labels and test_live_session_label cover operator, wildcard,
    // and unauthorized replacement. These recordings pin the same-project MCP boundary.
    let allowed = recording!("tasks_mcp_authority_label_remover_label_remove");
    assert_eq!(allowed["response"]["success"], true);
    let changed = &allowed["db_delta"][0]["recorded"]["changed"][0];
    assert_eq!(changed["column"], "labels");
    assert_eq!(changed["before"], json!(["security-review"]));
    assert_eq!(changed["after"], json!([]));
    let refused = recording!("tasks_mcp_authority_label_non_holder_label_remove");
    assert_eq!(
        refused["response"],
        json!({
            "success": false,
            "error": "Removing security-review requires the operator or authorized policy owner.",
        })
    );
    assert_eq!(
        refused["db_delta"][0]["recorded"],
        json!({"added": [], "removed": [], "changed": []})
    );
    let ordinary = recording!("tasks_mcp_remove_label_ok");
    assert_eq!(ordinary["response"]["success"], true);
    assert_eq!(
        ordinary["db_delta"][0]["recorded"]["changed"][0]["before"],
        json!(["synthetic-label"])
    );
    assert_eq!(
        ordinary["db_delta"][0]["recorded"]["changed"][0]["after"],
        json!([])
    );
    Ok(())
}

#[test]
fn events_follow_commit_only() -> Result<()> {
    // Python's task manager registers in-process listeners through after_commit. The WebSocket
    // recording below is the HTTP oracle. A cross-runtime invalidation test waits on S12.
    let oracle = recording!("tasks_http_comment_create_ok");
    let expected = &oracle["side_effects"][0]["recorded"][0];
    assert_eq!(oracle["side_effects"][0]["channel"], "ws_publish");

    with_relations(async |client, pool, url| {
        client
            .batch_execute(
                "CREATE FUNCTION forbid_fixture_comment() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.body = 'force commit failure' THEN
                     RAISE EXCEPTION 'test rejects comment at commit';
                 END IF;
                 RETURN NULL;
             END; $$;
             CREATE CONSTRAINT TRIGGER fixture_comment_rollback AFTER INSERT ON task_comments
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION forbid_fixture_comment();",
            )
            .await?;
        let publisher = Arc::new(RecordingPublisher::new(url, "task_comments"));
        let mut router = family_router(pool, Arc::clone(&publisher)).await?;
        let mut ids = Vec::new();
        for body in ["first committed comment", "second committed comment"] {
            let (status, inserted) = comment_request(
                &mut router,
                Method::POST,
                None,
                json!({"body":body,"author":"tester"}),
            )
            .await?;
            ensure!(
                status == StatusCode::OK,
                "comment creation returned {status} {inserted}"
            );
            for field in ["created_at", "updated_at"] {
                ensure!(
                    inserted[field]
                        .as_str()
                        .is_some_and(|time| time.ends_with('Z')),
                    "HTTP {field} is not UTC Z: {}",
                    inserted[field]
                );
            }
            ids.push(
                inserted["id"]
                    .as_str()
                    .context("created comment id")?
                    .to_owned(),
            );
        }
        let before_rollback = comment_rows(&client).await?;
        let (status, body) = comment_request(
            &mut router,
            Method::POST,
            None,
            json!({"body":"force commit failure","author":"tester"}),
        )
        .await?;
        ensure!(
            status == StatusCode::INTERNAL_SERVER_ERROR,
            "rollback returned {status} {body}"
        );
        ensure!(
            comment_rows(&client).await? == before_rollback,
            "rollback committed comment changes"
        );
        let observed = publisher.publications.lock().unwrap();
        ensure!(
            observed.len() == ids.len(),
            "expected one publication per committed insert and none on rollback"
        );
        for (publication, id) in observed.iter().zip(ids) {
            ensure!(
                publication.committed,
                "comment {id} was not committed during publication"
            );
            ensure!(
                publication.event["type"] == expected["type"]
                    && publication.event["event"] == expected["event"]
            );
            ensure!(publication.event["task_id"] == id && publication.event["task"]["id"] == id);
            ensure!(publication.event["task"]["task_id"] == ROOT);
            let frame = publication
                .frames
                .iter()
                .find(|frame| frame["event"] == expected["event"] && frame["task_id"] == id)
                .context("committed comment WebSocket frame")?;
            for field in ["created_at", "updated_at"] {
                ensure!(
                    frame["task"][field]
                        .as_str()
                        .is_some_and(|time| time.ends_with("+00:00")),
                    "WebSocket {field} is not isoformat UTC: {}",
                    frame["task"][field]
                );
            }
        }
        Ok(())
    })
}
