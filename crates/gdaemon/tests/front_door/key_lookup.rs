use std::{sync::Arc, time::Duration};

use axum::body::Body;
use gobby_core::api_key_format;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::auth::{KeyResolver, PostgresKeyResolver};
use hyper::{Request, StatusCode};

use super::{TEST_API_KEY, authenticated_front_door, refused_addr, response_json};

fn seed_key(client: &mut postgres::Client) -> String {
    client
        .query_one(
            "WITH fixture_user AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'lookup@example.test', 'Fixture', 'fixture')
                RETURNING id
             ), fixture_machine AS (
                INSERT INTO machines (id, hostname, owner_user_id)
                SELECT gen_random_uuid(), 'lookup-fixture', id FROM fixture_user
                RETURNING id, owner_user_id
             )
             INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
             SELECT gen_random_uuid(), owner_user_id, id, $1, $2, 'lookup fixture'
             FROM fixture_machine RETURNING id::text",
            &[
                &api_key_format::hash(TEST_API_KEY),
                &api_key_format::hint(TEST_API_KEY),
            ],
        )
        .expect("seed operator key")
        .get(0)
}

fn was_touched(client: &mut postgres::Client, id: &str) -> bool {
    client
        .query_one(
            "SELECT last_used_at IS NOT NULL FROM api_keys WHERE id = $1::text::uuid",
            &[&id],
        )
        .expect("key usage row")
        .get(0)
}

fn serve_pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-front-door-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("serve pool"),
    )
}

#[test]
fn occupied_serve_pool_refuses_keyed_requests_within_cli_deadline() {
    let Some(database) = crate::fixture_database::ready_database() else {
        return;
    };
    let mut admin = connect_readwrite_without_grant(database.url()).expect("fixture admin");
    let key_id = seed_key(&mut admin);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("front door runtime");
    runtime.block_on(async {
        let pool = serve_pool(database.url());
        // Hold both checkouts to model recovery occupying the serve pool.
        let first = pool.get().await.expect("first serve connection");
        let second = pool.get().await.expect("second serve connection");
        let target = refused_addr().await;
        let resolver = Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)));
        let door = authenticated_front_door(target, resolver);
        for key in [TEST_API_KEY, &api_key_format::encode(&[19; 32])] {
            let request = Request::post("/api/admin/shutdown")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .expect("request");
            let response = tokio::time::timeout(
                Duration::from_secs(3),
                door.handle(request, "127.0.0.1:1234".parse().expect("peer"), false),
            )
            .await
            .expect("keyed shutdown must answer within the CLI deadline");
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response_json(response).await["code"],
                "key_resolver_unavailable"
            );
        }
        drop((first, second));
    });
    assert!(
        !was_touched(&mut admin, &key_id),
        "timed-out lookup writes no usage"
    );
}

#[test]
fn usage_row_lock_does_not_delay_login_and_committed_revocation_wins() {
    let Some(database) = crate::fixture_database::ready_database() else {
        return;
    };
    let mut admin = connect_readwrite_without_grant(database.url()).expect("fixture admin");
    let key_id = seed_key(&mut admin);
    let mut revocation = admin.transaction().expect("begin revocation");
    revocation
        .execute(
            "UPDATE api_keys SET revoked_at = CURRENT_TIMESTAMP WHERE id = $1::text::uuid",
            &[&key_id],
        )
        .expect("hold the revocation row until commit");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("front door runtime");
    let pool = serve_pool(database.url());
    let resolver = PostgresKeyResolver::new(Arc::clone(&pool));
    let hash = api_key_format::hash(TEST_API_KEY);
    let current = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), resolver.resolve(&hash))
            .await
            .expect("login does not wait on the usage update")
            .expect("read live key")
    });
    assert_eq!(
        current.expect("revocation has not committed").key_id,
        key_id
    );
    revocation.commit().expect("commit revocation");

    runtime.block_on(async {
        assert!(
            resolver
                .resolve(&hash)
                .await
                .expect("read revoked key")
                .is_none()
        );
        // Acquiring both connections also waits for an in-flight metadata transaction.
        let _first = pool.get().await.expect("first checkout after revocation");
        let _second = pool.get().await.expect("second checkout after revocation");
    });
    drop(runtime);
    assert!(
        !was_touched(&mut admin, &key_id),
        "a revoked key gets no usage write"
    );
}
