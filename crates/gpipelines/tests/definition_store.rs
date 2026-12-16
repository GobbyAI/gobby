use std::time::Duration;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, ListDefinitions, PipelineStore};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use postgres::fallible_iterator::FallibleIterator;
use serde_json::json;
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x7710_0000_0000_4000_8000_0000_0000_0001);
const OTHER: Uuid = Uuid::from_u128(0x7710_0000_0000_4000_8000_0000_0000_0002);

struct Fixture {
    store: PipelineStore,
    runtime: Runtime,
    client: Client,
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
        let mut client = connect_readwrite_without_grant(database.url())
            .expect("connect to isolated migrated database");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'pipeline project'), ($2, 'other project')",
                &[&PROJECT, &OTHER],
            )
            .expect("seed projects");
        client
            .batch_execute("LISTEN gobby_definition_revisions")
            .expect("listen for definition revisions");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build isolated test pool");
        Some(Self {
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            store: PipelineStore::new(pool),
            client,
            _database: database,
        })
    }

    fn seed(&mut self, name: &str, project: Option<Uuid>, enabled: bool, deleted: bool) -> Uuid {
        self.client
            .query_one(
                "INSERT INTO pipeline_definitions
                    (id, name, project_id, definition_json, source, tags, enabled, deleted_at)
                 VALUES (gen_random_uuid(), $1, $2, jsonb_build_object('name', $1::text),
                         'custom', '[\"synthetic\"]', $3,
                         CASE WHEN $4 THEN statement_timestamp() END)
                 RETURNING id",
                &[&name, &project, &enabled, &deleted],
            )
            .expect("seed definition")
            .get(0)
    }

    fn revision(&mut self) -> i64 {
        self.client
            .query_one(
                "SELECT COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'pipelines'), 0)",
                &[],
            )
            .expect("read committed revision")
            .get(0)
    }

    fn notifications(&mut self) -> Vec<String> {
        self.client
            .notifications()
            .iter()
            .map(|notice| Ok(notice.payload().to_owned()))
            .collect()
            .expect("read definition notifications")
    }
}

fn new_definition(name: &str, project_id: Option<Uuid>) -> CreateDefinition {
    CreateDefinition {
        project_id,
        name: name.into(),
        description: Some("Synthetic definition".into()),
        enabled: false,
        version: "2.1".into(),
        definition_json: json!({"name": "stale-name", "type": "pipeline", "deprecated": true}),
        canvas_json: Some(json!({"nodes": []})),
        source: DefinitionSource::Custom,
        tags: Some(vec!["synthetic".into()]),
    }
}

#[test]
fn create_canonicalizes_payload_and_commits_one_revision() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let before = fixture.revision();
    let mut input = new_definition("canonical", Some(PROJECT));
    let canvas = input.canvas_json.clone();
    let result = fixture.runtime.block_on(fixture.store.create(input));
    assert!(
        result.is_ok(),
        "create should return the committed pipeline row"
    );
    let row = result.unwrap();
    assert_eq!(row.project_id, Some(PROJECT));
    assert_eq!(row.name, "canonical");
    assert_eq!(row.definition_json["name"], "canonical");
    assert_eq!(row.definition_json["deprecated"], true);
    assert_eq!(row.description.as_deref(), Some("Synthetic definition"));
    assert_eq!(row.version, "2.1");
    assert_eq!(row.canvas_json, canvas);
    assert_eq!(row.source, DefinitionSource::Custom);
    assert_eq!(row.tags, Some(vec!["synthetic".into()]));
    assert!(!row.enabled);
    assert!(!row.enabled_pinned);
    assert_eq!(row.created_at, row.updated_at);
    assert!(row.deleted_at.is_none());
    assert_eq!(
        fixture
            .runtime
            .block_on(fixture.store.get(row.id, false))
            .unwrap(),
        row
    );
    assert_eq!(fixture.revision(), before + 1);
    assert_eq!(
        fixture.notifications(),
        vec![format!("pipelines:{}", before + 1)]
    );

    input = new_definition("invalid", Some(PROJECT));
    input.definition_json = json!(["not an object"]);
    let error = fixture
        .runtime
        .block_on(fixture.store.create(input))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Validation);
    assert_eq!(fixture.revision(), before + 1);
    assert!(fixture.notifications().is_empty());
}

#[test]
fn create_rejects_live_name_conflict_without_bumping_revision() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed("shared", None, true, false);
    fixture.seed("available", Some(PROJECT), true, true);
    let before = fixture.revision();
    let error = fixture
        .runtime
        .block_on(fixture.store.create(new_definition("shared", None)))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Conflict);
    assert_eq!(fixture.revision(), before);
    assert!(fixture.notifications().is_empty());

    let project_copy = fixture
        .runtime
        .block_on(
            fixture
                .store
                .create(new_definition("shared", Some(PROJECT))),
        )
        .unwrap();
    assert_eq!(project_copy.project_id, Some(PROJECT));
    let replacement = fixture
        .runtime
        .block_on(
            fixture
                .store
                .create(new_definition("available", Some(PROJECT))),
        )
        .unwrap();
    assert!(replacement.deleted_at.is_none());
    assert_eq!(fixture.revision(), before + 2);
}

#[test]
fn name_lookup_prefers_project_and_falls_back_to_global() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let global = fixture.seed("shared", None, true, false);
    let project = fixture.seed("shared", Some(PROJECT), false, false);
    let tombstone = fixture.seed("shared", Some(OTHER), true, true);
    let get_id = |scope, include_deleted| {
        fixture
            .runtime
            .block_on(fixture.store.get_by_name("shared", scope, include_deleted))
            .unwrap()
            .map(|row| row.id)
    };
    assert_eq!(get_id(Some(PROJECT), false), Some(project));
    assert_eq!(get_id(Some(OTHER), false), Some(global));
    assert_eq!(get_id(None, false), Some(global));
    assert_eq!(get_id(Some(OTHER), true), Some(tombstone));
}

#[test]
fn list_and_id_lookup_respect_tombstones_scope_and_filters() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let global = fixture.seed("a-global", None, true, false);
    let project = fixture.seed("b-project", Some(PROJECT), true, false);
    let other = fixture.seed("c-other", Some(OTHER), true, false);
    fixture.seed("d-disabled", Some(PROJECT), false, false);
    let deleted = fixture.seed("e-deleted", Some(PROJECT), true, true);
    fixture
        .client
        .execute(
            "UPDATE pipeline_definitions SET tags = NULL WHERE id = $1",
            &[&project],
        )
        .unwrap();

    let ids = |filters| {
        fixture
            .runtime
            .block_on(fixture.store.list(filters))
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(ListDefinitions {
            project_id: Some(PROJECT),
            enabled: Some(true),
            ..Default::default()
        }),
        vec![global, project]
    );
    assert_eq!(
        ids(ListDefinitions {
            enabled: Some(true),
            tag: Some("synthetic"),
            include_deleted: true,
            ..Default::default()
        }),
        vec![global, other, deleted]
    );
    let error = fixture
        .runtime
        .block_on(fixture.store.get(deleted, false))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Missing);
    let row = fixture
        .runtime
        .block_on(fixture.store.get(deleted, true))
        .unwrap();
    assert!(row.deleted_at.is_some());
}

#[test]
fn create_refuses_regex_over_configured_cap_without_writing() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.client.execute(
        "INSERT INTO config_store (key, value) VALUES ('workflow.definition_regex_max_length', '8')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[],
    ).expect("set the test regex cap");
    let before = fixture.revision();
    let mut input = new_definition("regex-cap", None);
    input.definition_json["match_pattern"] = json!("123456789");
    let error = fixture
        .runtime
        .block_on(fixture.store.create(input))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Validation);
    assert!(
        error
            .message()
            .contains("regex length 9 exceeds configured cap 8")
    );
    assert_eq!(fixture.revision(), before);
    assert!(fixture.notifications().is_empty());
    let count: i64 = fixture
        .client
        .query_one(
            "SELECT count(*) FROM pipeline_definitions WHERE name = 'regex-cap'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 0);
}
