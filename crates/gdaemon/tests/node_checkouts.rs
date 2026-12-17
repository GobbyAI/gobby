use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::node_commands::CONTRACT_VERSION;
use gobby_daemon::nodes::checkouts::serve;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};

use super::fixture_database::ready_database;

const HUB: &str = "67310000-0000-4000-8000-000000000001";
const NODE: &str = "67310000-0000-4000-8000-000000000002";
const OWNER: &str = "67310000-0000-4000-8000-000000000003";
const PROJECT: &str = "67310000-0000-4000-8000-000000000004";
const OTHER_PROJECT: &str = "67310000-0000-4000-8000-000000000005";
const UNKNOWN_PROJECT: &str = "67310000-0000-4000-8000-000000000006";
const ROOT: &str = "/node-only/fixture/checkouts";
const OTHER_ROOT: &str = "/node-only/fixture/other-checkout";
const CAP: usize = 512;

fn checkout(project: &str, root: &str) -> Value {
    json!({"v": CONTRACT_VERSION, "project_id": project, "root_path": root})
}

fn request(machine: Option<&str>, body: Body) -> Request<Body> {
    let mut request = Request::post("/api/nodes/checkouts");
    if let Some(machine_id) = machine {
        request = request
            .header("x-gobby-machine-id", machine_id)
            .extension(Admission::Admitted(Caller::ApiKey {
                machine_id: machine_id.into(),
                user_id: OWNER.into(),
                key_id: "fixture-key".into(),
            }));
    }
    request.body(body).unwrap()
}

async fn submit(machine: Option<&str>, body: Value, pool: Option<&Pool>) -> Response {
    serve(
        request(machine, Body::from(body.to_string())),
        HUB,
        pool,
        CAP,
        &[],
    )
    .await
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 16 * 1024).await?,
    )?)
}

async fn refusal(response: Response, status: StatusCode, detail: &str) -> Result<()> {
    assert_eq!(response.status(), status, "{detail}");
    assert_eq!(json_body(response).await?, json!({"detail": detail}));
    Ok(())
}

fn watched_body(polled: &Arc<AtomicBool>) -> Body {
    let polled = Arc::clone(polled);
    Body::from_stream(futures_util::stream::once(async move {
        polled.store(true, Ordering::Relaxed);
        Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(b"not json"))
    }))
}

struct Fixture {
    pool: Pool,
    _run: RunDatabase,
}

impl Fixture {
    async fn new() -> Result<Option<Self>> {
        let Some(run) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-node-checkouts".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'node-checkouts@example.test', 'Fixture', 'fixture')",
                &[&OWNER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, hostname, os, owner_user_id) VALUES \
             ($1::text::uuid, 'nodehub-fixture-hub', 'fixture', $3::text::uuid), \
             ($2::text::uuid, 'nodehub-fixture-node', 'fixture', $3::text::uuid)",
                &[&HUB, &NODE, &OWNER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES \
             ($1::text::uuid, 'nodehub-fixture-project'), \
             ($2::text::uuid, 'nodehub-fixture-other-project')",
                &[&PROJECT, &OTHER_PROJECT],
            )
            .await?;
        drop(client);
        Ok(Some(Self { pool, _run: run }))
    }
}

#[tokio::test]
async fn requires_remote_admission_before_consuming_the_body() -> Result<()> {
    let polled = Arc::new(AtomicBool::new(false));
    let mut forged = request(None, watched_body(&polled));
    forged
        .headers_mut()
        .insert("x-gobby-machine-id", NODE.parse()?);
    let missing = serve(forged, HUB, None, 1, &[HeaderValue::from_static(NODE)]).await;
    refusal(missing, StatusCode::FORBIDDEN, "node_identity_required").await?;
    assert!(!polled.load(Ordering::Relaxed));

    let local = serve(request(Some(HUB), watched_body(&polled)), HUB, None, 1, &[]).await;
    refusal(local, StatusCode::FORBIDDEN, "machine_is_local").await?;
    assert!(!polled.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn refuses_caller_machine_claims_and_invalid_streams_before_persistence() -> Result<()> {
    let mut spoofed_body = checkout(PROJECT, ROOT);
    spoofed_body["machine_id"] = json!(HUB);
    refusal(
        submit(Some(NODE), spoofed_body, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_body",
    )
    .await?;

    let honest = HeaderValue::from_static(NODE);
    let polled = Arc::new(AtomicBool::new(false));
    for incoming in [
        vec![HeaderValue::from_static(HUB)],
        vec![honest.clone(), honest],
        vec![HeaderValue::from_bytes(b"\xff")?],
    ] {
        let stamped = request(Some(NODE), watched_body(&polled));
        refusal(
            serve(stamped, HUB, None, CAP, &incoming).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_body",
        )
        .await?;
        assert!(!polled.load(Ordering::Relaxed));
    }

    let chunks = futures_util::stream::iter([
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{")),
        Ok(bytes::Bytes::from_static(b"malformed")),
    ]);
    refusal(
        serve(
            request(Some(NODE), Body::from_stream(chunks)),
            HUB,
            None,
            2,
            &[],
        )
        .await,
        StatusCode::PAYLOAD_TOO_LARGE,
        "checkout_too_large",
    )
    .await?;

    let mut version = checkout(PROJECT, ROOT);
    version["v"] = json!(CONTRACT_VERSION + 1);
    refusal(
        submit(Some(NODE), version, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsupported_version",
    )
    .await
}

#[tokio::test]
async fn registers_only_for_bound_machine_and_retries_idempotently() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let body = checkout(PROJECT, ROOT);
    let created = serve(
        request(Some(NODE), Body::from(body.to_string())),
        HUB,
        Some(&fixture.pool),
        CAP,
        &[HeaderValue::from_static(NODE)],
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(
        json_body(created).await?,
        json!({"root_path": ROOT, "created": true})
    );
    let repeated = submit(Some(NODE), body, Some(&fixture.pool)).await;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(
        json_body(repeated).await?,
        json!({"root_path": ROOT, "created": false})
    );

    let client = fixture.pool.get().await?;
    let rows = client.query(
        "SELECT machine_id::text, root_path FROM project_checkouts WHERE project_id = $1::text::uuid",
        &[&PROJECT],
    ).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>(0), NODE);
    assert_eq!(rows[0].get::<_, String>(1), ROOT);
    Ok(())
}

#[tokio::test]
async fn maps_project_and_checkout_refusals_to_node_details() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let pool = Some(&fixture.pool);
    refusal(
        submit(Some(NODE), checkout(UNKNOWN_PROJECT, ROOT), pool).await,
        StatusCode::NOT_FOUND,
        "project_not_found",
    )
    .await?;
    refusal(
        submit(Some(NODE), checkout(UNKNOWN_PROJECT, "relative/root"), pool).await,
        StatusCode::NOT_FOUND,
        "project_not_found",
    )
    .await?;
    refusal(
        submit(Some(NODE), checkout(PROJECT, "relative/root"), pool).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_body",
    )
    .await?;
    let created = submit(Some(NODE), checkout(PROJECT, ROOT), pool).await;
    assert_eq!(created.status(), StatusCode::OK);
    refusal(
        submit(Some(NODE), checkout(OTHER_PROJECT, ROOT), pool).await,
        StatusCode::CONFLICT,
        "checkout_root_taken",
    )
    .await?;
    refusal(
        submit(Some(NODE), checkout(PROJECT, OTHER_ROOT), pool).await,
        StatusCode::CONFLICT,
        "checkout_conflict",
    )
    .await?;
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
            &[&OTHER_PROJECT],
        )
        .await?;
    refusal(
        submit(Some(NODE), checkout(OTHER_PROJECT, OTHER_ROOT), pool).await,
        StatusCode::CONFLICT,
        "project_deleted",
    )
    .await?;
    refusal(
        submit(Some(NODE), checkout(OTHER_PROJECT, "relative/root"), pool).await,
        StatusCode::CONFLICT,
        "project_deleted",
    )
    .await
}
