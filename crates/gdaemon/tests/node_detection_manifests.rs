use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{Request, StatusCode, request::Parts};
use axum::response::Response;
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::nodes::detection_manifests::serve;
use serde_json::{Value, json};

use super::fixture_database::ready_database;

const HUB: &str = "10000000-0000-4000-8000-000000000001";
const REMOTE: &str = "10000000-0000-4000-8000-000000000002";
const ETAG_V1: &str = "\"9b1c53ff3f9e283d44d4ecbcbd3847afbf9445f7d92ba85db2bf889b910e3c08\"";
const ETAG_V2: &str = "\"01f1113634435991a203c30710b590c7b2f644196fffc655437b55529a1aeef5\"";

fn api_key(machine_id: &str) -> Admission {
    Admission::Admitted(Caller::ApiKey {
        machine_id: machine_id.into(),
        user_id: "fixture-user".into(),
        key_id: "fixture-key".into(),
    })
}

fn request(admission: Option<Admission>, tag: Option<&str>) -> Parts {
    let mut request = Request::get("/api/nodes/detection-manifests")
        .header("x-gobby-machine-id", REMOTE)
        .header("x-gobby-user-id", "forged-user")
        .header("x-gobby-key-id", "forged-key")
        .header("x-gobby-front-door", "forged-proof");
    if let Some(admission) = admission {
        request = request.extension(admission);
    }
    if let Some(tag) = tag {
        request = request.header(IF_NONE_MATCH, tag);
    }
    request.body(Body::empty()).unwrap().into_parts().0
}

async fn json_body(response: Response) -> Result<Value> {
    let bytes = to_bytes(response.into_body(), 16 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[tokio::test]
async fn requires_bound_api_key_before_database_access() -> Result<()> {
    for admission in [None, Some(Admission::Admitted(Caller::BreakGlass))] {
        let response = serve(request(admission, None), HUB, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(response).await?,
            json!({"detail": "node_identity_required"})
        );
    }
    Ok(())
}

#[tokio::test]
async fn refuses_bound_hub_machine_before_database_access() -> Result<()> {
    let response = serve(request(Some(api_key(HUB)), None), HUB, None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(response).await?,
        json!({"detail": "machine_is_local"})
    );
    Ok(())
}

#[tokio::test]
async fn serves_sorted_manifests_and_revalidates_etag_after_content_changes() -> Result<()> {
    let Some(run) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-detection-manifests".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO detection_manifests (provider_id, version, engine, content, source) \
         VALUES ('mani-z', '1', 1, $1, 'user'), ('mani-a', '1', 1, 'a v1', 'user')",
            &[&"réseau\n"],
        )
        .await?;

    let first = serve(request(Some(api_key(REMOTE)), None), HUB, Some(&pool)).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()[ETAG], ETAG_V1);
    assert_eq!(
        json_body(first).await?,
        json!({"manifests": [
            {"provider_id": "mani-a", "content": "a v1"},
            {"provider_id": "mani-z", "content": "réseau\n"}
        ]})
    );

    let listed = format!("\"different\", {ETAG_V1} , \"another\"");
    let unchanged = serve(
        request(Some(api_key(REMOTE)), Some(&listed)),
        HUB,
        Some(&pool),
    )
    .await;
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(unchanged.headers()[ETAG], ETAG_V1);
    assert!(to_bytes(unchanged.into_body(), 0).await?.is_empty());

    let weak_and_wildcard = format!("W/{ETAG_V1}, *");
    let exact_only = serve(
        request(Some(api_key(REMOTE)), Some(&weak_and_wildcard)),
        HUB,
        Some(&pool),
    )
    .await;
    assert_eq!(exact_only.status(), StatusCode::OK);
    assert_eq!(exact_only.headers()[ETAG], ETAG_V1);

    client
        .execute(
            "UPDATE detection_manifests SET content = $1 WHERE provider_id = 'mani-z'",
            &[&"réseau v2\n"],
        )
        .await?;
    let changed = serve(
        request(Some(api_key(REMOTE)), Some(ETAG_V1)),
        HUB,
        Some(&pool),
    )
    .await;
    assert_eq!(changed.status(), StatusCode::OK);
    assert_eq!(changed.headers()[ETAG], ETAG_V2);
    assert_eq!(
        json_body(changed).await?,
        json!({"manifests": [
            {"provider_id": "mani-a", "content": "a v1"},
            {"provider_id": "mani-z", "content": "réseau v2\n"}
        ]})
    );
    Ok(())
}
