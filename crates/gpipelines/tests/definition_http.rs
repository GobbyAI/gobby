use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::http::PipelineDefinitions;
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

const PATH: &str = "/api/pipelines/definitions";
const PROJECT: Uuid = Uuid::from_u128(0x7740_0000_0000_4000_8000_0000_0000_0001);
const OTHER: Uuid = Uuid::from_u128(0x7740_0000_0000_4000_8000_0000_0000_0002);

struct Fixture {
    family: PipelineDefinitions,
    store: Arc<PipelineStore>,
    runtime: Runtime,
    events: Arc<Mutex<Vec<(&'static str, Uuid)>>>,
    _database: RunDatabase,
}

impl Fixture {
    fn new() -> Option<Self> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => {
                eprintln!("skipped: DATABASE_URL is not set");
                return None;
            }
            Err(_) => panic!("invalid test database settings"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("test hub guard accepted the database settings");
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("start isolated migrated database");
        connect_readwrite_without_grant(database.url())
            .expect("connect to isolated migrated database")
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'pipeline project'), ($2, 'other project')",
                &[&PROJECT, &OTHER],
            )
            .expect("seed projects");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build isolated test pool");
        let store = Arc::new(PipelineStore::new(pool));
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let family = PipelineDefinitions::new(
            Arc::clone(&store),
            Arc::new(move |kind, id| recorded.lock().expect("record events").push((kind, id))),
        );
        Some(Self {
            family,
            store,
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            events,
            _database: database,
        })
    }

    fn seed(&self, name: &str, project_id: Option<Uuid>, enabled: bool, tags: &[&str]) -> Uuid {
        self.runtime
            .block_on(self.store.create(CreateDefinition {
                project_id,
                name: name.into(),
                description: Some("Seeded pipeline".into()),
                enabled,
                version: "1.0".into(),
                definition_json: json!({"name": name, "type": "pipeline", "deprecated": true}),
                canvas_json: Some(json!({"nodes": []})),
                source: DefinitionSource::Custom,
                tags: Some(tags.iter().map(|tag| (*tag).into()).collect()),
            }))
            .expect("seed pipeline definition")
            .id
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        admission: Admission,
        body: Value,
    ) -> (StatusCode, Value) {
        let (status, _, body) = self.request_text(method, path, admission, body);
        let body = serde_json::from_str(&body).expect("decode response body as JSON");
        (status, body)
    }

    fn request_text(
        &self,
        method: Method,
        path: &str,
        admission: Admission,
        body: Value,
    ) -> (StatusCode, HeaderMap, String) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .extension(admission)
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .expect("build pipeline definition request");
        let peer = SocketAddr::from(([127, 0, 0, 1], 41000));
        self.runtime.block_on(async {
            let response = self
                .family
                .serve_claim(&(), peer, request)
                .await
                .expect_err("pipeline family handles its route");
            let (parts, body) = response.into_parts();
            let bytes = to_bytes(body, 64 * 1024)
                .await
                .expect("collect response body");
            let body = String::from_utf8(bytes.into()).expect("decode response body as UTF-8");
            (parts.status, parts.headers, body)
        })
    }
}

fn operator() -> Admission {
    Admission::Admitted(Caller::Browser {
        user_id: "synthetic-user".into(),
    })
}

fn confined() -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "synthetic-user".into(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }))
}

fn create_payload(name: &str) -> Value {
    json!({
        "name": name,
        "definition_json": json!({
            "name": "body-name",
            "type": "pipeline",
            "deprecated": true,
            "extension": {"marker": "retained"}
        }).to_string(),
        "canvas_json": json!({"nodes": []}).to_string(),
        "project_id": PROJECT,
        "tags": ["gobby", "user-tag"]
    })
}

fn item(id: Uuid) -> String {
    format!("{PATH}/{id}")
}

#[test]
fn agent_list_matches_wire_shape_and_project_filters() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let global = fixture.seed("a-global", None, true, &[]);
    let local = fixture.seed("b-local", Some(PROJECT), true, &["user-tag"]);
    fixture.seed("c-disabled", Some(PROJECT), false, &[]);
    fixture.seed("d-other", Some(OTHER), true, &[]);
    let removed = fixture.seed("e-removed", Some(PROJECT), true, &[]);
    fixture
        .runtime
        .block_on(fixture.store.delete(removed))
        .unwrap();
    let agent = Admission::Admitted(Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: "synthetic-session".into(),
        project_id: OTHER.to_string(),
        machine_id: "synthetic-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }));
    let path = format!("{PATH}?project_id={PROJECT}&enabled=true");
    let (status, body) = fixture.request(Method::GET, &path, agent.clone(), Value::Null);
    assert_eq!(
        status,
        StatusCode::OK,
        "admitted agent can list definitions"
    );
    assert_eq!(body["status"], "success");
    assert_eq!(body["count"], 2);
    assert_eq!(body["definitions"][0]["id"], global.to_string());
    let row = &body["definitions"][1];
    assert_eq!(row["id"], local.to_string());
    assert_eq!(row["name"], "b-local");
    assert_eq!(row["kind"], "pipeline");
    assert_eq!(row["project_id"], PROJECT.to_string());
    assert_eq!(row["description"], "Seeded pipeline");
    assert_eq!(row["version"], "1.0");
    assert_eq!(row["source"], "custom");
    assert_eq!(row["tags"], json!(["user-tag"]));
    assert_eq!(row["enabled"], true);
    assert!(row.get("enabled_pinned").is_none());
    assert_eq!(row["has_template_update"], false);
    assert_eq!(row["canvas_json"], r#"{"nodes": []}"#);
    assert_eq!(
        serde_json::from_str::<Value>(row["definition_json"].as_str().unwrap()).unwrap()["name"],
        "b-local"
    );
    assert!(row["created_at"].as_str().unwrap().ends_with("+00:00"));
    assert!(row["updated_at"].as_str().unwrap().ends_with("+00:00"));
    assert!(row["deleted_at"].is_null());
    let (_, body) = fixture.request(
        Method::GET,
        &format!("{path}&include_deleted=true"),
        agent,
        Value::Null,
    );
    assert_eq!(body["count"], 3);
    assert_eq!(body["definitions"][2]["id"], removed.to_string());
    assert!(body["definitions"][2]["deleted_at"].is_string());
    let (status, body) = fixture.request(
        Method::GET,
        &format!("{PATH}?enabled=sometimes"),
        operator(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "bool_parsing");
    assert_eq!(body["detail"][0]["loc"], json!(["query", "enabled"]));
}

#[test]
fn confined_browser_reads_local_and_global_rows_only() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let global = fixture.seed("a-global", None, true, &[]);
    let local = fixture.seed("b-local", Some(PROJECT), true, &[]);
    let other = fixture.seed("c-foreign", Some(OTHER), true, &[]);
    let (status, body) = fixture.request(Method::GET, PATH, confined(), Value::Null);
    assert_eq!(
        status,
        StatusCode::OK,
        "confined browser can read its project"
    );
    assert_eq!(body["count"], 2);
    assert_eq!(body["definitions"][0]["id"], global.to_string());
    assert_eq!(body["definitions"][1]["id"], local.to_string());
    for id in [local, global] {
        let (status, body) = fixture.request(Method::GET, &item(id), confined(), Value::Null);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["definition"]["id"], id.to_string());
    }
    let foreign = fixture.request(Method::GET, &item(other), confined(), Value::Null);
    let missing = fixture.request(Method::GET, &item(Uuid::nil()), confined(), Value::Null);
    assert_eq!(foreign.0, StatusCode::NOT_FOUND);
    assert_eq!(foreign, missing);
    let (status, _) = fixture.request(
        Method::GET,
        &format!("{PATH}?project_id={OTHER}"),
        confined(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[test]
fn denied_callers_cannot_write_or_emit_events() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (status, _) = fixture.request(Method::POST, PATH, confined(), create_payload("refused"));
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "confined browser is read-only"
    );
    let (status, _) = fixture.request(Method::GET, PATH, Admission::Unauthenticated, Value::Null);
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = fixture.request(Method::GET, PATH, operator(), Value::Null);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 0);
    assert!(fixture.events.lock().unwrap().is_empty());
}

#[test]
fn create_validates_input_and_emits_only_committed_events() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let create = create_payload("synthetic-create");
    let (status, body) = fixture.request(Method::POST, PATH, operator(), create.clone());
    assert_eq!(status, StatusCode::OK, "valid definition is created");
    let row = &body["definition"];
    let id = Uuid::parse_str(row["id"].as_str().unwrap()).unwrap();
    assert_eq!(body["status"], "success");
    assert_eq!(row["name"], "synthetic-create");
    assert_eq!(row["tags"], json!(["user-tag"]));
    let payload: Value = serde_json::from_str(row["definition_json"].as_str().unwrap()).unwrap();
    assert_eq!(payload["name"], "synthetic-create");
    assert_eq!(payload["extension"]["marker"], "retained");
    assert!(payload.get("priority").is_none());
    let (status, _) = fixture.request(Method::POST, PATH, operator(), create.clone());
    assert_eq!(status, StatusCode::CONFLICT);
    let mut installed = create.clone();
    installed["source"] = json!("installed");
    let (status, body) = fixture.request(Method::POST, PATH, operator(), installed);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "Project installed pipelines are owned by workflow files; use source=custom"
    );
    let mut invalid = create;
    invalid["definition_json"] = json!("[1, 2]");
    let (status, body) = fixture.request(Method::POST, PATH, operator(), invalid);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "Invalid definition_json: definition_json must be a JSON object"
    );
    assert_eq!(*fixture.events.lock().unwrap(), [("pipeline_created", id)]);
}

#[test]
fn update_preserves_ownership_marker_and_nullable_fields() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let owned = fixture.seed("synthetic-owned", Some(PROJECT), true, &["gobby", "old"]);
    let plain = fixture.seed("synthetic-plain", Some(PROJECT), true, &[]);
    let path = item(owned);
    let (status, body) = fixture.request(
        Method::PUT,
        &path,
        operator(),
        json!({"description": null, "canvas_json": null, "tags": ["new"]}),
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "existing definition accepts a partial update"
    );
    let row = &body["definition"];
    assert_eq!(row["tags"], json!(["gobby", "new"]));
    assert!(row["description"].is_null());
    assert!(row["canvas_json"].is_null());
    let (_, body) = fixture.request(Method::PUT, &path, operator(), json!({"tags": null}));
    assert_eq!(body["definition"]["tags"], json!(["gobby"]));
    let (_, body) = fixture.request(
        Method::PUT,
        &item(plain),
        operator(),
        json!({"tags": ["gobby", "new"]}),
    );
    assert_eq!(body["definition"]["tags"], json!(["new"]));
    let (status, body) = fixture.request(Method::PUT, &path, operator(), json!({}));
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "No fields to update");
    assert_eq!(
        *fixture.events.lock().unwrap(),
        [
            ("pipeline_updated", owned),
            ("pipeline_updated", owned),
            ("pipeline_updated", plain)
        ]
    );
}

#[test]
fn toggle_delete_and_restore_preserve_identity_and_event_sequence() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("synthetic-lifecycle", Some(PROJECT), true, &[]);
    let path = item(id);
    let (status, body) = fixture.request(
        Method::PUT,
        &format!("{path}/toggle"),
        operator(),
        Value::Null,
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "toggle returns the updated definition"
    );
    assert_eq!(body["definition"]["enabled"], false);
    let (status, body) = fixture.request(Method::DELETE, &path, operator(), Value::Null);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "success", "deleted": true}));
    let (status, body) = fixture.request(Method::GET, &path, operator(), Value::Null);
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body["detail"],
        format!("Pipeline definition {id} not found")
    );
    let (status, body) = fixture.request(Method::DELETE, &path, operator(), Value::Null);
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "Definition not found");
    let (status, body) = fixture.request(
        Method::POST,
        &format!("{path}/restore"),
        operator(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["definition"]["id"], id.to_string());
    assert_eq!(body["definition"]["enabled"], false);
    assert!(body["definition"]["deleted_at"].is_null());
    assert_eq!(
        *fixture.events.lock().unwrap(),
        [
            ("pipeline_updated", id),
            ("pipeline_deleted", id),
            ("pipeline_updated", id)
        ]
    );
}

#[test]
fn exported_definition_round_trips_through_yaml_import() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let import = format!("{PATH}/import");
    let yaml = "name: synthetic-round-trip\ntype: pipeline\ndeprecated: true\nversion: '1.2'\nextension:\n  retained: true\n";
    let (status, body) = fixture.request(
        Method::POST,
        &import,
        operator(),
        json!({"yaml_content": yaml, "project_id": PROJECT}),
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "import accepts a valid pipeline mapping"
    );
    let first = &body["definition"];
    let id = Uuid::parse_str(first["id"].as_str().unwrap()).unwrap();
    assert_eq!(first["source"], "custom");
    assert_eq!(first["version"], "1.2");
    assert_eq!(first["project_id"], PROJECT.to_string());
    let (status, headers, yaml) = fixture.request_text(
        Method::GET,
        &format!("{}/export", item(id)),
        operator(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[CONTENT_TYPE], "application/x-yaml");
    assert_eq!(
        headers[CONTENT_DISPOSITION],
        "attachment; filename=\"synthetic-round-trip.yaml\""
    );
    let (status, body) = fixture.request(
        Method::POST,
        &import,
        operator(),
        json!({"yaml_content": yaml, "project_id": OTHER}),
    );
    assert_eq!(status, StatusCode::OK);
    let second = &body["definition"];
    let second_id = Uuid::parse_str(second["id"].as_str().unwrap()).unwrap();
    assert_ne!(second_id, id);
    assert_eq!(second["project_id"], OTHER.to_string());
    assert_eq!(second["definition_json"], first["definition_json"]);
    assert_eq!(
        *fixture.events.lock().unwrap(),
        [("pipeline_created", id), ("pipeline_created", second_id)]
    );
}

#[test]
fn import_refuses_wrong_type_and_duplicate_mapping_keys() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let path = format!("{PATH}/import");
    let (status, body) = fixture.request(
        Method::POST,
        &path,
        operator(),
        json!({"yaml_content": "name: synthetic-wrong-kind\ntype: other\n"}),
    );
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "import refuses a non-pipeline kind"
    );
    assert_eq!(body["detail"], "YAML must have 'type: pipeline'");
    let (status, body) = fixture.request(
        Method::POST,
        &path,
        operator(),
        json!({"yaml_content": "name: synthetic-duplicate-key\ntype: pipeline\ndeprecated: true\nextension:\n  sample: one\n  sample: two\n"}),
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("duplicate")
    );
    let (_, body) = fixture.request(Method::GET, PATH, operator(), Value::Null);
    assert_eq!(body["count"], 0);
    assert!(fixture.events.lock().unwrap().is_empty());
}

#[test]
fn template_catalog_returns_pipeline_presets() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (status, body) = fixture.request(
        Method::GET,
        &format!("{PATH}/templates"),
        confined(),
        Value::Null,
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "template catalog is available to the confined reader"
    );
    assert_eq!(body["status"], "success");
    assert_eq!(body["count"], 2);
    let templates = body["templates"].as_array().unwrap();
    for (index, template) in templates.iter().enumerate() {
        assert_eq!(template["kind"], "pipeline");
        assert!(template["id"].is_string());
        assert!(template["name"].is_string());
        let payload: Value =
            serde_json::from_str(template["definition_json"].as_str().unwrap()).unwrap();
        assert_eq!(payload["type"], "pipeline");
        assert_eq!(payload["name"], "");
        assert_eq!(payload["steps"].as_array().unwrap().len(), [1, 4][index]);
    }
}

#[test]
fn template_drift_can_be_restored_without_changing_row_metadata() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let name = "synthetic-template-drift";
    let id = fixture.seed(name, Some(PROJECT), false, &["user-tag"]);
    let template = json!({
        "name": name,
        "type": "pipeline",
        "deprecated": true,
        "version": "2.4",
    });
    fixture.family = fixture
        .family
        .with_templates([(name.into(), template.clone())]);
    let (status, body) = fixture.request(Method::GET, PATH, operator(), Value::Null);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["definitions"][0]["has_template_update"], true,
        "a matching template differs"
    );
    let target = format!("{}/restore-from-template", item(id));
    let (status, body) = fixture.request(Method::POST, &target, operator(), Value::Null);
    assert_eq!(status, StatusCode::OK);
    let row = &body["definition"];
    let payload: Value = serde_json::from_str(row["definition_json"].as_str().unwrap()).unwrap();
    assert_eq!(payload, template);
    assert_eq!(row["version"], "1.0");
    assert_eq!(row["enabled"], false);
    assert_eq!(row["tags"], json!(["user-tag"]));
    assert_eq!(row["project_id"], PROJECT.to_string());
    let (_, body) = fixture.request(Method::GET, PATH, operator(), Value::Null);
    assert_eq!(body["definitions"][0]["has_template_update"], false);
    let (status, body) = fixture.request(Method::POST, &target, operator(), Value::Null);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "Definition already matches template");
    assert_eq!(*fixture.events.lock().unwrap(), [("pipeline_updated", id)]);
}

#[test]
fn duplicate_and_scope_moves_preserve_identity_and_conflict_rules() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let original = fixture.seed("synthetic-copy-source", None, false, &["user-tag"]);
    let duplicate = format!("{}/duplicate", item(original));
    let body = json!({"new_name": "synthetic-copy"});
    let (status, result) = fixture.request(Method::POST, &duplicate, operator(), body.clone());
    assert_eq!(status, StatusCode::OK, "duplicate creates a custom row");
    let row = &result["definition"];
    let copy = Uuid::parse_str(row["id"].as_str().unwrap()).unwrap();
    assert_ne!(copy, original);
    assert_eq!(row["name"], "synthetic-copy");
    assert_eq!(row["source"], "custom");
    assert_eq!(row["enabled"], false);
    assert_eq!(row["tags"], json!(["user-tag"]));
    let (status, _) = fixture.request(Method::POST, &duplicate, operator(), body);
    assert_eq!(status, StatusCode::CONFLICT);
    let path = item(copy);
    let (status, body) = fixture.request(
        Method::POST,
        &format!("{path}/move-to-project"),
        operator(),
        json!({"project_id": PROJECT}),
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["definition"]["id"], copy.to_string());
    assert_eq!(body["definition"]["source"], "project");
    assert_eq!(body["definition"]["project_id"], PROJECT.to_string());
    let (status, body) = fixture.request(
        Method::POST,
        &format!("{path}/move-to-global"),
        operator(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["definition"]["id"], copy.to_string());
    assert_eq!(body["definition"]["source"], "installed");
    assert!(body["definition"]["project_id"].is_null());
    let (status, _) = fixture.request(
        Method::POST,
        &format!("{}/move-to-global", item(Uuid::nil())),
        operator(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        *fixture.events.lock().unwrap(),
        [
            ("pipeline_created", copy),
            ("pipeline_updated", copy),
            ("pipeline_updated", copy)
        ]
    );
}

#[test]
fn confined_browser_export_masks_foreign_definitions_and_refuses_actions() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let foreign = fixture.seed("synthetic-foreign-export", Some(OTHER), true, &[]);
    let path = format!("{}/export", item(foreign));
    let response = fixture.request(Method::GET, &path, confined(), Value::Null);
    assert_eq!(
        response.0,
        StatusCode::NOT_FOUND,
        "foreign export is masked"
    );
    let missing = fixture.request(
        Method::GET,
        &format!("{}/export", item(Uuid::nil())),
        confined(),
        Value::Null,
    );
    assert_eq!(response, missing);
    let local = fixture.seed("synthetic-local-export", Some(PROJECT), true, &[]);
    let (status, headers, _) = fixture.request_text(
        Method::GET,
        &format!("{}/export", item(local)),
        confined(),
        Value::Null,
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[CONTENT_TYPE], "application/x-yaml");
    let (status, _) = fixture.request(
        Method::POST,
        &format!("{}/duplicate", item(local)),
        confined(),
        json!({"new_name": "synthetic-refused-copy"}),
    );
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(fixture.events.lock().unwrap().is_empty());
}
