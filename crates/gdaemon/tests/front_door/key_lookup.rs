use std::{sync::Arc, time::Duration};

use axum::body::Body;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::auth::PostgresKeyResolver;
use hyper::{Request, StatusCode};

use super::{TEST_API_KEY, authenticated_front_door, refused_addr, response_json};

#[test]
fn occupied_serve_pool_refuses_keyed_requests_within_cli_deadline() {
    let Some(database) = crate::fixture_database::ready_database() else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("front door runtime");
    runtime.block_on(async {
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-front-door-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("serve pool"),
        );
        // Hold both checkouts to model recovery occupying the serve pool.
        let first = pool.get().await.expect("first serve connection");
        let second = pool.get().await.expect("second serve connection");
        let target = refused_addr().await;
        let resolver = Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)));
        let door = authenticated_front_door(target, resolver);
        let request = Request::post("/api/admin/shutdown")
            .header("authorization", format!("Bearer {TEST_API_KEY}"))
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
        drop((first, second));
    });
}
