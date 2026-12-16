//! Project updates through the native route family and an isolated hub database.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, header};
use futures_util::stream;
use gobby_core::admission::{Caller, ObjectScope};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_projects::ProjectsFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

struct Updates {
    routes: ProjectsFamily,
    pool: Arc<Pool>,
    root: PathBuf,
    _checkout: tempfile::TempDir,
    _home: Fixture,
    database: RunDatabase,
}

impl Updates {
    async fn new() -> Option<Self> {
        let (database, pool) = database().await?;
        let checkout = tempfile::tempdir().unwrap();
        let root = checkout.path().canonicalize().unwrap();
        let metadata = root.join(".gobby");
        fs::create_dir(&metadata).unwrap();
        fs::write(
            metadata.join("project.json"),
            serde_json::to_vec(&json!({
                "id": PROJECT,
                "name": "Fixture",
                "tool_approvals": {"allow": ["mcp__fixture__read"]},
                "custom": "preserved"
            }))
            .unwrap(),
        )
        .unwrap();
        let connection = pool.get().await.unwrap();
        connection
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &root.to_str().unwrap()],
            )
            .await
            .unwrap();
        drop(connection);

        let home = Fixture::new();
        let routes = home
            .start(None, configured_limits(), Some(Arc::clone(&pool)))
            .await;
        Some(Self {
            routes,
            pool,
            root,
            _checkout: checkout,
            _home: home,
            database,
        })
    }

    fn marker(&self) -> PathBuf {
        self.root.join(".gobby/project.json")
    }

    async fn row(&self) -> Value {
        let connection = self.pool.get().await.unwrap();
        let row = connection
            .query_one(
                "SELECT to_jsonb(p)::text FROM projects AS p WHERE id = $1::text::uuid",
                &[&PROJECT],
            )
            .await
            .unwrap();
        serde_json::from_str(row.get::<_, &str>(0)).unwrap()
    }

    async fn snapshot(&self) -> (Value, Vec<u8>) {
        (self.row().await, fs::read(self.marker()).unwrap())
    }

    async fn checkout_count(&self) -> i64 {
        let connection = self.pool.get().await.unwrap();
        connection
            .query_one(
                "SELECT count(*) FROM project_checkouts WHERE project_id = $1::text::uuid",
                &[&PROJECT],
            )
            .await
            .unwrap()
            .get(0)
    }

    async fn send(&self, method: Method, body: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{PROJECT}");
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(serde_json::to_vec(&body).unwrap())
        };
        let mut request = request(method, &path, body, Caller::BreakGlass);
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let routes: &dyn RouteFamily<()> = &self.routes;
        assert!(
            routes.route_claims().iter().any(|claim| claim.matches(
                request.method(),
                request.uri().path(),
                false
            )),
            "native Projects must claim {} {path}",
            request.method()
        );
        let response = routes
            .serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 0)), request)
            .await
            .expect_err("Projects must answer its update route");
        json_response(response).await
    }
}

#[tokio::test]
async fn put_matches_python() {
    let Some(project) = Updates::new().await else {
        return;
    };
    let before = project.snapshot().await;

    for body in [
        json!({}),
        json!({"approval_rules": null, "validation_detection": null}),
    ] {
        let (status, payload) = project.send(Method::PUT, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["id"], PROJECT);
        assert_eq!(payload["approval_rules"], json!(["mcp__fixture__read"]));
        assert_eq!(project.snapshot().await, before);
    }

    let (status, payload) = project
        .send(Method::PUT, json!({"approval_rules": []}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], PROJECT);
    assert_eq!(payload["approval_rules"], json!([]));
    assert_eq!(payload["validation_detection"], Value::Null);
    let (row, bytes) = project.snapshot().await;
    assert_eq!(row, before.0);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"id": PROJECT, "name": "Fixture", "custom": "preserved"})
    );
}

#[tokio::test]
async fn patch_matches_python() {
    let Some(project) = Updates::new().await else {
        return;
    };
    let malformed = b"{incomplete\n";
    fs::write(project.marker(), malformed).unwrap();

    let (status, payload) = project
        .send(Method::PATCH, json!({"name": "Renamed fixture"}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["name"], "Renamed fixture");
    assert_eq!(payload["display_name"], "Renamed fixture");
    assert_eq!(payload["approval_rules"], json!([]));
    let (row, bytes) = project.snapshot().await;
    assert_eq!(row["name"], "Renamed fixture");
    assert_eq!(bytes, malformed);
}

#[tokio::test]
async fn compare_verifies_project_updates_without_replaying() {
    let project = Updates::new().await.expect("isolated test hub required");
    let path = format!("/api/projects/{PROJECT}");
    let routes: &dyn RouteFamily<()> = &project.routes;

    for (method, payload, changed, incorrect) in [
        (
            Method::PUT,
            json!({"approval_rules": []}),
            "approval_rules",
            json!(["mcp__fixture__read"]),
        ),
        (
            Method::PATCH,
            json!({"name": "Compare fixture", "validation_detection": {"enabled": false}}),
            "name",
            json!("Different fixture"),
        ),
    ] {
        let (status, answer) = project.send(method.clone(), payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
        assert_eq!(answer["id"], PROJECT);
        assert_eq!(answer[changed], payload[changed]);
        let snapshot = project.snapshot().await;
        let marker: Value = serde_json::from_slice(&snapshot.1).unwrap();
        if method == Method::PUT {
            assert!(marker.get("tool_approvals").is_none());
        } else {
            assert_eq!(snapshot.0["name"], payload["name"]);
            assert_eq!(
                marker["validation_detection"],
                answer["validation_detection"]
            );
            assert_eq!(marker["validation_detection"]["enabled"], false);
        }

        let mut request = request(method.clone(), &path, Body::empty(), Caller::BreakGlass);
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let (parts, _) = request.into_parts();
        let request_bytes = serde_json::to_vec(&payload).unwrap();
        let good_bytes = serde_json::to_vec(&answer).unwrap();
        let check = routes
            .check_proxied(&parts, &request_bytes, status, &good_bytes)
            .await;
        assert!(
            matches!(check, ProxiedCheck::Verified),
            "{method} {path}: {check:?}"
        );

        let mut wrong = answer;
        wrong[changed] = incorrect;
        let wrong_bytes = serde_json::to_vec(&wrong).unwrap();
        let check = routes
            .check_proxied(&parts, &request_bytes, status, &wrong_bytes)
            .await;
        assert!(
            matches!(check, ProxiedCheck::Mismatch(_)),
            "{method} {path}: {check:?}"
        );
        assert_eq!(project.snapshot().await, snapshot);
    }
}

#[tokio::test]
async fn soft_delete_matches_python() {
    let Some(project) = Updates::new().await else {
        return;
    };
    let before = project.snapshot().await;
    assert_eq!(project.checkout_count().await, 1);
    let recovery = project.root.join(".gobby/.project-update-recovery");
    fs::create_dir(&recovery).unwrap();
    let pending = recovery.join("pending.json");
    let evidence = br#"{"fixture":"pending recovery"}"#;
    fs::write(&pending, evidence).unwrap();

    assert_eq!(
        project.send(Method::DELETE, Value::Null).await,
        (StatusCode::OK, json!({"status": "deleted", "id": PROJECT}))
    );
    let (row, bytes) = project.snapshot().await;
    assert!(row["deleted_at"].is_string());
    assert_eq!(row["name"], before.0["name"]);
    assert_eq!(project.checkout_count().await, 0);
    assert_eq!(bytes, before.1);
    assert_eq!(fs::read(pending).unwrap(), evidence);
    assert_eq!(
        project.send(Method::DELETE, Value::Null).await,
        (
            StatusCode::NOT_FOUND,
            json!({"detail": "Project not found"})
        )
    );
}

#[tokio::test]
async fn compare_verifies_soft_delete_without_replaying() {
    let project = Updates::new().await.expect("isolated test hub required");
    let path = format!("/api/projects/{PROJECT}");
    let marker = fs::read(project.marker()).unwrap();
    assert_eq!(project.checkout_count().await, 1);
    let recovery = project.root.join(".gobby/.project-update-recovery");
    fs::create_dir(&recovery).unwrap();
    let pending = recovery.join("pending.json");
    let evidence = br#"{"fixture":"pending recovery"}"#;
    fs::write(&pending, evidence).unwrap();

    let (status, answer) = project.send(Method::DELETE, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({"status": "deleted", "id": PROJECT}));
    let snapshot = project.snapshot().await;
    assert!(snapshot.0["deleted_at"].is_string());
    assert_eq!(snapshot.1, marker);
    assert_eq!(project.checkout_count().await, 0);

    let (parts, _) = request(Method::DELETE, &path, Body::empty(), Caller::BreakGlass).into_parts();
    let routes: &dyn RouteFamily<()> = &project.routes;
    let answer = serde_json::to_vec(&answer).unwrap();
    let check = routes.check_proxied(&parts, b"", status, &answer).await;
    assert!(
        matches!(check, ProxiedCheck::Verified),
        "DELETE {path}: {check:?}"
    );

    let wrong = serde_json::to_vec(&json!({"status": "active", "id": PROJECT})).unwrap();
    let check = routes.check_proxied(&parts, b"", status, &wrong).await;
    assert!(
        matches!(check, ProxiedCheck::Mismatch(_)),
        "DELETE {path}: {check:?}"
    );
    let check = routes
        .check_proxied(
            &parts,
            b"",
            StatusCode::NOT_FOUND,
            br#"{"detail":"Project not found"}"#,
        )
        .await;
    assert!(
        matches!(check, ProxiedCheck::Skipped),
        "DELETE {path}: {check:?}"
    );
    assert_eq!(project.snapshot().await, snapshot);
    assert_eq!(project.checkout_count().await, 0);
    assert_eq!(fs::read(pending).unwrap(), evidence);
}

#[tokio::test]
async fn compare_distinguishes_missing_tombstone_from_unavailable_state() {
    let project = Updates::new().await.expect("isolated test hub required");
    let missing = uuid::Uuid::new_v4().to_string();
    let path = format!("/api/projects/{missing}");
    let answer = serde_json::to_vec(&json!({"status": "deleted", "id": missing})).unwrap();
    let routes: &dyn RouteFamily<()> = &project.routes;
    let (admitted, _) =
        request(Method::DELETE, &path, Body::empty(), Caller::BreakGlass).into_parts();
    let check = routes
        .check_proxied(&admitted, b"", StatusCode::OK, &answer)
        .await;
    assert_eq!(
        check,
        ProxiedCheck::Mismatch("project tombstone missing".into())
    );

    let (confined, _) =
        request(Method::DELETE, &path, Body::empty(), confined_caller()).into_parts();
    let check = routes
        .check_proxied(&confined, b"", StatusCode::OK, &answer)
        .await;
    assert!(
        matches!(check, ProxiedCheck::Skipped),
        "confined DELETE {path}: {check:?}"
    );

    // Make the read fail in this fixture's private database, then restore the
    // table before asserting the verifier's outcome.
    let execute_fixture_ddl = |statement: &'static str| {
        let url = project.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            let mut owner = connect_readwrite_without_grant(&url).unwrap();
            owner.batch_execute(statement).unwrap();
        })
    };
    execute_fixture_ddl("ALTER TABLE public.project_checkouts RENAME TO unavailable_checkouts")
        .await
        .unwrap();
    let check = routes
        .check_proxied(&admitted, b"", StatusCode::OK, &answer)
        .await;
    execute_fixture_ddl("ALTER TABLE public.unavailable_checkouts RENAME TO project_checkouts")
        .await
        .unwrap();
    assert!(
        matches!(check, ProxiedCheck::Skipped),
        "unavailable archive read: {check:?}"
    );
}

#[tokio::test]
async fn d64_invalid_metadata_never_changes_state() {
    let Some(project) = Updates::new().await else {
        return;
    };
    for invalid in [b"[\"not an object\"]\n".as_slice(), b"{incomplete\n"] {
        fs::write(project.marker(), invalid).unwrap();
        let before = project.snapshot().await;

        assert_eq!(
            project
                .send(Method::PUT, json!({"approval_rules": []}))
                .await,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "Project metadata is invalid"})
            )
        );
        assert_eq!(project.snapshot().await, before);
    }
}

#[tokio::test]
async fn all_metadata_writers_share_serialization() {
    let Some(project) = Updates::new().await else {
        return;
    };
    let guard = project_metadata::lock(&project.root, Duration::ZERO).unwrap();
    let before = project.snapshot().await;

    for (method, body) in [
        (Method::PUT, json!({"approval_rules": []})),
        (
            Method::PATCH,
            json!({"validation_detection": {"enabled": false}}),
        ),
    ] {
        assert_eq!(
            project.send(method, body).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "Project metadata is unavailable"})
            )
        );
        assert_eq!(project.snapshot().await, before);
    }
    drop(guard);

    let (status, payload) = project
        .send(
            Method::PATCH,
            json!({
                "approval_rules": ["mcp__fixture__list"],
                "validation_detection": {"enabled": false}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["validation_detection"]["enabled"], false);
    assert_eq!(payload["approval_rules"], json!(["mcp__fixture__list"]));
    let (row, bytes) = project.snapshot().await;
    let marker = serde_json::from_slice::<Value>(&bytes).unwrap();
    assert_eq!(row, before.0);
    assert_eq!(marker["custom"], "preserved");
    assert_eq!(marker["tool_approvals"]["allow"], payload["approval_rules"]);
    assert_eq!(
        marker["validation_detection"],
        payload["validation_detection"]
    );
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let family = ProjectsFamily::new();
    let routes: &dyn RouteFamily<()> = &family;
    let scope = routes.browser_scope().unwrap();
    let path = format!("/api/projects/{PROJECT}");
    for method in [Method::PUT, Method::PATCH, Method::DELETE] {
        assert_eq!(
            scope.object_scope(&method, &path),
            Some(ObjectScope::Refuse)
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let body_polls = Arc::clone(&polls);
        let body = Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(b"{}"))
        }));
        let request = request(method.clone(), &path, body, confined_caller());
        let response = gobby_projects::projects::serve(None, request)
            .await
            .expect_err("the native handler must refuse before accessing mutation services");

        assert_eq!(
            json_response(*response).await,
            (
                StatusCode::FORBIDDEN,
                json!({"code": "browser_route_forbidden", "error": "Request rejected"})
            )
        );
        assert_eq!(polls.load(Ordering::Relaxed), 0, "{method} polled its body");
    }
}

#[tokio::test]
async fn d64_refusal_rolls_back_project_row() {
    let Some(project) = Updates::new().await else {
        return;
    };
    fs::write(project.marker(), b"{incomplete\n").unwrap();
    let before = project.snapshot().await;

    assert_eq!(
        project
            .send(
                Method::PATCH,
                json!({"name": "Rename must roll back", "approval_rules": []})
            )
            .await,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "Project metadata is invalid"})
        )
    );
    assert_eq!(project.snapshot().await, before);
}
