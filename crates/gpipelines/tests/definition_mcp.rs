use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::mcp::PipelineDefinitionTools;
use gobby_pipelines::model::parse_yaml;
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

const SERVER: &str = "gobby-workflows";
const PROJECT: Uuid = Uuid::from_u128(0x7750_0000_0000_4000_8000_0000_0000_0001);

struct Fixture {
    registry: ToolRegistry,
    store: Arc<PipelineStore>,
    runtime: Runtime,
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
                "INSERT INTO projects (id, name) VALUES ($1, 'MCP pipeline project')",
                &[&PROJECT],
            )
            .expect("seed project");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-mcp-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build test pool");
        let store = Arc::new(PipelineStore::new(pool));
        let registry = ToolRegistry::new(vec![Box::new(PipelineDefinitionTools::new(Arc::clone(
            &store,
        )))])
        .expect("register dormant definition tools");
        Some(Self {
            registry,
            store,
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            _database: database,
        })
    }

    fn seed(&self, name: &str, project_id: Option<Uuid>, tags: &[&str], description: &str) -> Uuid {
        self.runtime
            .block_on(self.store.create(CreateDefinition {
                project_id,
                name: name.into(),
                description: Some(description.into()),
                enabled: true,
                version: "1.0".into(),
                definition_json: json!({
                    "name": name,
                    "type": "pipeline",
                    "description": description,
                    "tags": tags,
                    "steps": [{"id": "echo", "exec": "echo ok"}],
                }),
                canvas_json: None,
                source: DefinitionSource::Custom,
                tags: Some(tags.iter().map(|tag| (*tag).into()).collect()),
            }))
            .expect("seed pipeline definition")
            .id
    }

    fn call(&self, name: &str, arguments: Value) -> Value {
        let context = ToolContext {
            project_id: Some(PROJECT.to_string()),
            caller: Some(ToolCaller::ApiKey {
                user_id: "synthetic-operator".into(),
            }),
            ..ToolContext::default()
        };
        self.runtime
            .block_on(self.registry.call(SERVER, name, context, arguments))
            .expect("call definition tool through the isolated registry")
    }
}

#[test]
fn discovery_exposes_only_the_six_definition_tools() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    assert_eq!(fixture.registry.tools(SERVER).count(), 6);
    for name in ["list_pipelines", "get_pipeline", "export_pipeline"] {
        assert!(fixture.registry.tool(SERVER, name).unwrap().read_only());
    }
    for name in ["create_pipeline", "update_pipeline", "delete_pipeline"] {
        assert!(!fixture.registry.tool(SERVER, name).unwrap().read_only());
    }
    let create = fixture.registry.tool(SERVER, "create_pipeline").unwrap();
    assert_eq!(create.input_schema()["required"], json!(["yaml_content"]));
    let get = fixture.registry.tool(SERVER, "get_pipeline").unwrap();
    assert_eq!(get.input_schema()["required"], json!(["name"]));
}

#[test]
fn reads_use_project_discovery_and_loader_resolution() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.seed("scope-read", None, &["batch"], "global");
    fixture.seed("scope-read", Some(PROJECT), &["batch"], "local");
    fixture.seed("other-read", Some(PROJECT), &["manual"], "other");
    let list = fixture.call("list_pipelines", json!({"tag": "batch"}));
    assert_eq!(list["success"], true);
    assert_eq!(list["count"], 1);
    assert_eq!(list["pipelines"][0]["name"], "scope-read");
    assert_eq!(list["pipelines"][0]["description"], "local");
    assert_eq!(list["pipelines"][0]["is_project"], true);
    assert_eq!(list["pipelines"][0]["step_count"], 1);

    let get = fixture.call("get_pipeline", json!({"name": "scope-read"}));
    assert_eq!(get["description"], "local");
    assert_eq!(
        get["steps"],
        json!([{"id": "echo", "exec": "echo ok", "prompt": null, "mcp": null}])
    );
    assert_eq!(
        fixture.call("get_pipeline", json!({"name": "absent-read"})),
        json!({"success": false, "error": "Pipeline 'absent-read' not found"})
    );
}

#[test]
fn create_and_export_publish_the_expected_payloads() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let arguments = json!({
        "project_id": PROJECT,
        "yaml_content": "name: transfer-mcp\ntype: pipeline\nsteps:\n  - id: echo\n    exec: echo ok\n",
    });
    let created = fixture.call("create_pipeline", arguments.clone());
    assert_eq!(created["success"], true);
    assert_eq!(created["definition"]["name"], "transfer-mcp");
    assert_eq!(created["definition"]["project_id"], PROJECT.to_string());
    assert_eq!(created["definition"]["tags"], json!(["user"]));
    let id = &created["definition"]["id"];
    let duplicate = fixture.call("create_pipeline", arguments);
    assert_eq!(duplicate["success"], false);
    assert!(
        duplicate["error"]
            .as_str()
            .unwrap()
            .contains(id.as_str().unwrap())
    );

    let exported = fixture.call("export_pipeline", json!({"definition_id": id}));
    assert_eq!(exported["success"], true);
    assert_eq!(exported["name"], "transfer-mcp");
    let body = parse_yaml(exported["yaml_content"].as_str().unwrap()).unwrap();
    assert_eq!(body["name"], "transfer-mcp");
    assert_eq!(body["steps"][0]["exec"], "echo ok");
}

#[test]
fn update_prefers_id_and_explicit_fields() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("update-target", None, &["gobby"], "prior");
    let updated = fixture.call(
        "update_pipeline",
        json!({
            "name": "unused-selector",
            "definition_id": id,
            "description": "explicit",
            "tags": ["checked"],
            "yaml_content": "name: ignored-name\ntype: pipeline\ndescription: from YAML\nversion: '2.0'\nsteps:\n  - id: updated\n    exec: echo updated\n",
        }),
    );
    assert_eq!(updated["success"], true);
    assert_eq!(updated["definition"]["name"], "update-target");
    assert_eq!(updated["definition"]["description"], "explicit");
    assert_eq!(updated["definition"]["version"], "2.0");
    assert_eq!(updated["definition"]["tags"], json!(["checked", "gobby"]));
    assert_eq!(
        fixture.call("update_pipeline", json!({"definition_id": id})),
        json!({"success": false, "error": "No fields to update"})
    );
}

#[test]
fn delete_requires_a_selector_and_protects_bundled_rows() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    assert_eq!(
        fixture.call("delete_pipeline", json!({})),
        json!({"success": false, "error": "Either 'name' or 'definition_id' is required"})
    );
    let custom = fixture.seed("delete-custom", None, &["user"], "custom");
    assert_eq!(
        fixture.call("delete_pipeline", json!({"definition_id": custom})),
        json!({"success": true, "deleted": {"id": custom, "name": "delete-custom"}})
    );
    let id = fixture.seed("delete-target", None, &["gobby"], "bundled");
    let protected = fixture.call("delete_pipeline", json!({"name": "delete-target"}));
    assert_eq!(protected["success"], false);
    assert!(
        protected["error"]
            .as_str()
            .unwrap()
            .contains("Use force=True")
    );
    let unauthenticated = fixture
        .runtime
        .block_on(fixture.registry.call(
            SERVER,
            "delete_pipeline",
            ToolContext::default(),
            json!({"definition_id": id, "force": true}),
        ))
        .expect("verify missing caller refusal through the registry");
    assert_eq!(
        unauthenticated,
        json!({"success": false, "error": "Pipeline definition tools require a verified caller"})
    );
    assert_eq!(
        fixture.call(
            "delete_pipeline",
            json!({"definition_id": id, "force": true})
        ),
        json!({"success": true, "deleted": {"id": id, "name": "delete-target"}})
    );
    assert_eq!(
        fixture.call("export_pipeline", json!({"name": "delete-target"})),
        json!({"success": false, "error": "Pipeline 'delete-target' not found"})
    );
}
