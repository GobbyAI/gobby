use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_codeindex::CodeIndexFamily;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::falkor_store::IsolatedFalkor;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tower_service::Service;

pub mod projection;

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
        let home = if graph_enabled {
            self.home.path()
        } else {
            self.disabled.path()
        };
        family().router().with_state(self.context(home))
    }

    pub fn projected_checkout(&self, falkor: &IsolatedFalkor) -> String {
        let mut client =
            connect_readwrite_without_grant(self.database().url()).expect("fixture database");
        let checkout = self.home.path().join("checkout");
        let project: String = client.query_one(
            "INSERT INTO code_indexed_projects (id) VALUES (gen_random_uuid()) RETURNING id::text",
            &[],
        ).expect("seed projected project").get(0);
        client
            .execute(
                "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[
                    &HUB,
                    &project,
                    &checkout.to_str().expect("fixture checkout path"),
                ],
            )
            .expect("seed projected project selector");
        let manifest: Value =
            serde_json::from_str(include_str!("../../../../tests/contracts/v3/manifest.json"))
                .expect("REC manifest");
        let files = manifest["startup"]["code_index"]["code_index_project"]["files"]
            .as_object()
            .expect("REC code index checkout files");
        for (path, contents) in files {
            std::fs::write(checkout.join(path), contents.as_str().expect("REC source"))
                .expect("write REC source");
            client.execute(
                "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, 'python', $2)",
                &[&project, &path],
            ).expect("seed projected file");
            client.execute(
                "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $3)",
                &[&HUB, &project, &path],
            ).expect("seed projected file selector");
        }
        for (id, path, name, line) in [
            ("15f89f8e-c2b8-5a2e-92a7-019763efa806", "main.py", "main", 8),
            (
                "167ee82f-f4ad-5eda-9168-c928ec4892a4",
                "main.py",
                "count_words",
                4,
            ),
            (
                "7f3eff5b-d41f-51ce-a84e-8b3bb3a420c6",
                "util.py",
                "tokenize",
                5,
            ),
            (
                "57b2ad1d-6d79-593b-8f09-fa87a01bb9a8",
                "util.py",
                "normalize",
                1,
            ),
        ] {
            client
                .execute(
                    "INSERT INTO code_symbols
                    (id, project_id, file_path, name, qualified_name, kind, language,
                     byte_start, byte_end, line_start, line_end, file_content_hash, content_hash)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $4, 'function', 'python',
                         0, 1, $5, $5, $3, $1)",
                    &[&id, &project, &path, &name, &line],
                )
                .expect("seed recorded path symbol");
        }
        self.publish_falkor(falkor);
        project
    }

    pub fn publish_falkor(&self, falkor: &IsolatedFalkor) {
        let mut client = connect_readwrite_without_grant(self.run.url()).expect("fixture database");
        let service = json!({
            "databases.falkordb.host": falkor.host,
            "databases.falkordb.port": falkor.port,
            "databases.falkordb.password": falkor.password,
        });
        client.execute(
            "UPDATE config_active_state
             SET state = jsonb_set(state, '{active_values}', state->'active_values' || $2::text::jsonb)
             WHERE deployment_token = $1",
            &[&gobby_core::grant::deployment_token(self.home.path()), &service.to_string()],
        ).expect("publish isolated Falkor config");
    }

    pub fn database(&self) -> &RunDatabase {
        &self.run
    }

    fn context(&self, home: &Path) -> FamilyContext {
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
            extensions: Default::default(),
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

pub fn recorded_case(raw: &str) -> (String, StatusCode, Value) {
    let case: Value = serde_json::from_str(raw).expect("recorded graph case");
    let request = &case["request"];
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            request["query"]
                .as_object()
                .expect("recorded query")
                .iter()
                .map(|(key, value)| (key, value.as_str().expect("query string"))),
        )
        .finish();
    let path = request["path"].as_str().expect("recorded path");
    let status = case["response"]["status"]
        .as_u64()
        .expect("recorded status");
    (
        format!("{path}?{query}"),
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("recorded HTTP status"),
        case["response"]["body"].clone(),
    )
}

pub async fn answer(router: &mut Router, uri: &str) -> (StatusCode, Value) {
    answer_request(router, admitted_get(uri)).await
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
