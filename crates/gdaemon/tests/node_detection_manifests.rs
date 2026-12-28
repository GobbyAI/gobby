use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::header::{COOKIE, ETAG, IF_NONE_MATCH};
use axum::http::{Request, StatusCode, request::Parts};
use axum::response::Response;
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{AuthState, PostgresKeyResolver};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::nodes::detection_manifests::serve;
use gobby_daemon::nodes::{HubNodes, NativeRoutes};
use serde_json::{Value, json};

use super::common::{
    channel::{KEY, channel_database},
    refused_addr,
};
use super::fixture_database::ready_database;

const HUB: &str = "10000000-0000-4000-8000-000000000001";
const REMOTE: &str = "10000000-0000-4000-8000-000000000002";
const ETAG_V1: &str = "\"9b1c53ff3f9e283d44d4ecbcbd3847afbf9445f7d92ba85db2bf889b910e3c08\"";
const ETAG_V2: &str = "\"01f1113634435991a203c30710b590c7b2f644196fffc655437b55529a1aeef5\"";

#[tokio::test]
async fn nodehub_wave4_claims_native_routes_without_flipping_the_default() -> Result<()> {
    channel_database(async |db| {
        let operator_cookie = "fixture-operator-session";
        db.admin
            .batch_execute(&format!(
                "CREATE TABLE {schema}.detection_manifests (provider_id text PRIMARY KEY, content text NOT NULL); \
                 GRANT SELECT ON {schema}.detection_manifests TO gobby_daemon_runtime; \
                 INSERT INTO {schema}.detection_manifests VALUES ('fixture', 'manifest content'); \
                 CREATE TABLE {schema}.auth_sessions (token_hash text PRIMARY KEY, user_id uuid NOT NULL, expires_at timestamptz NOT NULL); \
                 GRANT SELECT ON {schema}.auth_sessions TO gobby_daemon_runtime",
                schema = db.schema,
            ))
            .await?;
        db.admin
            .execute(
                &format!(
                    "INSERT INTO {schema}.auth_sessions (token_hash, user_id, expires_at) \
                     SELECT $1, user_id, CURRENT_TIMESTAMP + INTERVAL '1 hour' FROM {schema}.api_keys WHERE id = $2",
                    schema = db.schema,
                ),
                &[&token_hash(operator_cookie), &db.key_id],
            )
            .await?;
        let pool = db.pool()?;
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), HUB)?;
        let mut state = FrontDoorState::new(
            refused_addr().await,
            BackendState::Down,
            Arc::new(AuthState::new(
                "test-secret".into(),
                Some(Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)))),
                Default::default(),
            )?),
        )
        .with_credential_home(home.path().to_owned())
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))));
        state.native = NativeRoutes::Hub(Arc::new(HubNodes {
            db: pool,
            registry: Default::default(),
            timing: Default::default(),
        }));
        let default_table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
        let selected = BTreeMap::from([("nodehub".to_owned(), RouteBackend::Native)]);
        let native_table = RouteTable::new(FAMILIES, &selected, &state);
        let proxy_door = FrontDoor::new(state.clone(), default_table);
        let native_door = FrontDoor::new(state, native_table);
        let peer = "127.0.0.1:1234".parse()?;
        let cases = [
            ("GET", "/api/nodes/detection-manifests"),
            ("POST", "/api/nodes/checkouts"),
            ("POST", "/api/nodes/runs/code-index-warning"),
        ];

        let mut admitted = Vec::new();
        let mut refused = Vec::new();
        for (method, path) in cases {
            let keyed = || {
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {KEY}"))
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
            };
            let proxy = proxy_door.handle(keyed()?, peer, false).await;
            assert_eq!(proxy.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            admitted.push(native_door.handle(keyed()?, peer, false).await);

            let anonymous = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())?;
            let anonymous = native_door.handle(anonymous, peer, false).await;
            assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(json_body(anonymous).await?["code"], "missing_auth", "{path}");

            let operator = Request::builder()
                .method(method)
                .uri(path)
                .header(COOKIE, format!("gobby_session={operator_cookie}"))
                .body(Body::empty())?;
            refused.push(native_door.handle(operator, peer, false).await);
        }
        assert_eq!(
            admitted.iter().map(Response::status).collect::<Vec<_>>(),
            [
                StatusCode::OK,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
            ]
        );
        let mut admitted = admitted.into_iter();
        let manifests = admitted.next().expect("detection manifest response");
        assert!(manifests.headers().contains_key(ETAG));
        assert_eq!(
            json_body(manifests).await?,
            json!({"manifests": [{"provider_id": "fixture", "content": "manifest content"}]})
        );
        for response in admitted {
            assert_eq!(json_body(response).await?["detail"], "invalid_body");
        }
        for response in refused {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(
                json_body(response).await?["detail"],
                "node_identity_required"
            );
        }

        let verified_machine = db.machine.to_string();
        let version = gobby_daemon::node_commands::CONTRACT_VERSION;
        let checkout = json!({"v": version, "project_id": "not-a-uuid", "root_path": "/fixture"});
        let mut checkout_with_machine = checkout.clone();
        checkout_with_machine["machine_id"] = json!(verified_machine);
        for (machine_header, payload, status, detail) in [
            (None, &checkout, StatusCode::NOT_FOUND, "project_not_found"),
            (Some(HUB), &checkout, StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"),
            (Some(verified_machine.as_str()), &checkout, StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"),
            (None, &checkout_with_machine, StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/api/nodes/checkouts")
                .header("authorization", format!("Bearer {KEY}"))
                .header("content-type", "application/json");
            if let Some(machine_header) = machine_header {
                request = request.header("x-gobby-machine-id", machine_header);
            }
            let response = native_door
                .handle(request.body(Body::from(payload.to_string()))?, peer, false)
                .await;
            assert_eq!(response.status(), status);
            assert_eq!(json_body(response).await?["detail"], detail);
        }
        Ok(())
    })
    .await
}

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
