use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_codeindex::CodeIndexFamily;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tower_service::Service;

pub const PROJECT: &str = "1135b833-e617-5e4c-b41d-f1198e9046e9";
pub const HUB: &str = "3b1bec02-2656-4b18-8c7f-054e6ab5faaa";
pub const FOREIGN: &str = "8dc9096c-9402-4039-9b2b-37462dcb8144";
pub const FOREIGN_PROJECT: &str = "6f1c2d3e-4b5a-4c6d-8e7f-90a1b2c3d4e5";

pub struct Fixture {
    run: RunDatabase,
    home: tempfile::TempDir,
    disabled: tempfile::TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let url = database_url_for_tests().expect("isolated DATABASE_URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("guarded test hub");
        let run = start_run_database(&guard).expect("run database");
        let mut client = connect_readwrite_without_grant(run.url()).expect("fixture database");
        gobby_core::schema::SchemaRunner::new(&mut client, "public")
            .expect("schema runner")
            .with_catalog_lock_wait(
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()
            .expect("apply schema");
        let home = tempfile::tempdir().expect("fixture home");
        let disabled = tempfile::tempdir().expect("disabled fixture home");
        for (home, graph_enabled) in [(home.path(), true), (disabled.path(), false)] {
            std::fs::write(home.join("machine_id"), HUB).expect("fixture machine ID");
            std::fs::write(
                home.join("bootstrap.yaml"),
                format!("database_url: {}\n", run.url()),
            )
            .expect("fixture bootstrap");
            let state = json!({
                "desired_values": {}, "active_values": {"code_index.graph_enabled": graph_enabled},
                "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
                "desired_bindings": {}, "active_bindings": {}
            });
            client
                .execute(
                    "INSERT INTO config_active_state (deployment_token, revision, state)
                 VALUES ($1, 1, $2::text::jsonb)",
                    &[
                        &gobby_core::grant::deployment_token(home),
                        &state.to_string(),
                    ],
                )
                .expect("publish fixture config");
        }
        client
            .execute(
                "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid), ($2::text::uuid)",
                &[&PROJECT, &FOREIGN_PROJECT],
            )
            .expect("seed indexed projects");
        let checkout = home.path().join("checkout");
        std::fs::create_dir_all(checkout.join("src/pkg")).expect("fixture checkout");
        std::fs::write(checkout.join("src/pkg/main.py"), "def main(): pass\n")
            .expect("fixture source");
        for (machine, project) in [(HUB, PROJECT), (FOREIGN, FOREIGN_PROJECT)] {
            client.execute(
                "WITH owner AS (
                     INSERT INTO users (id, email, name, password_hash)
                     VALUES (gen_random_uuid(), $1::text || '@example.invalid', 'Fixture user', 'unused')
                     RETURNING id
                 )
                 INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, $1::text, id FROM owner",
                &[&machine],
            ).expect("seed fixture machine");
            client
                .execute(
                    "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                    &[
                        &machine,
                        &project,
                        &checkout.to_str().expect("checkout path"),
                    ],
                )
                .expect("seed machine project selector");
        }
        Self {
            run,
            home,
            disabled,
        }
    }

    pub fn router(&self, graph_enabled: bool) -> Router {
        family()
            .router()
            .with_state(self.context(self.home(graph_enabled), Extensions::new()))
    }

    pub fn home(&self, graph_enabled: bool) -> &Path {
        if graph_enabled {
            self.home.path()
        } else {
            self.disabled.path()
        }
    }

    pub fn database(&self) -> &RunDatabase {
        &self.run
    }

    pub fn context(&self, home: &Path, extensions: Extensions) -> FamilyContext {
        let base = FamilyContext::unconfigured();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let pool = Pool::build(
            self.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-code-index-graph-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        FamilyContext::new(ContextParts {
            publisher: base.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: home.to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        })
    }
}

pub fn family() -> CodeIndexFamily<FamilyContext> {
    CodeIndexFamily::new(|context| context)
}

pub fn admitted_get(uri: &str) -> Request<Body> {
    Request::get(uri)
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "fixture-operator".into(),
            machine_id: HUB.into(),
            key_id: "fixture-key".into(),
        }))
        .body(Body::empty())
        .expect("fixture request")
}

pub async fn answer_request(router: &mut Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.call(request).await.expect("route response");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture Tokio runtime")
}
