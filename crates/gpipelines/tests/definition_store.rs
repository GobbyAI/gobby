use std::time::Duration;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::store::{
    CreateDefinition, DefinitionPatch, DefinitionSource, ListDefinitions, PipelineStore,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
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
        let url = database_url_for_tests().expect("valid test database settings");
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

    let local_ids = |project_id| {
        fixture
            .runtime
            .block_on(fixture.store.list_local_catalog(project_id))
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(local_ids(None), vec![global]);
    assert_eq!(local_ids(Some(PROJECT)), vec![global, project]);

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

#[test]
fn patch_renames_payload_and_preserves_or_clears_fields() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let original = fixture
        .runtime
        .block_on(
            fixture
                .store
                .create(new_definition("before", Some(PROJECT))),
        )
        .unwrap();
    let before = fixture.revision();
    let result = fixture.runtime.block_on(fixture.store.update(
        original.id,
        DefinitionPatch {
            name: Some("after".into()),
            description: Some(None),
            version: Some("3.0".into()),
            canvas_json: Some(None),
            tags: Some(None),
            ..Default::default()
        },
    ));
    assert!(result.is_ok(), "patch should return the updated row");
    let row = result.unwrap();
    assert_eq!(row.id, original.id);
    assert_eq!(row.name, "after");
    assert_eq!(row.project_id, original.project_id);
    assert_eq!(row.source, original.source);
    assert_eq!(row.enabled, original.enabled);
    assert_eq!(row.enabled_pinned, original.enabled_pinned);
    assert_eq!(row.created_at, original.created_at);
    assert_eq!(row.version, "3.0");
    assert_eq!(row.definition_json["name"], "after");
    assert_eq!(row.definition_json["deprecated"], true);
    assert_eq!(row.description, None);
    assert_eq!(row.canvas_json, None);
    assert_eq!(row.tags, None);

    let unchanged = fixture
        .runtime
        .block_on(fixture.store.update(row.id, DefinitionPatch::default()))
        .unwrap();
    assert_eq!(unchanged, row);
    assert_eq!(fixture.revision(), before + 1);
}

#[test]
fn patch_conflict_and_regex_refusal_leave_the_original_row_and_revision() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("before", Some(PROJECT), true, false);
    fixture.seed("occupied", Some(PROJECT), false, false);
    let original = fixture
        .runtime
        .block_on(fixture.store.get(id, false))
        .unwrap();
    let before = fixture.revision();
    let error = fixture
        .runtime
        .block_on(fixture.store.update(
            id,
            DefinitionPatch {
                name: Some("occupied".into()),
                description: Some(Some("must roll back".into())),
                ..Default::default()
            },
        ))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Conflict);

    fixture.client.execute(
        "INSERT INTO config_store (key, value) VALUES ('workflow.definition_regex_max_length', '8')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[],
    ).expect("set the test regex cap");
    let error = fixture
        .runtime
        .block_on(fixture.store.update(
            id,
            DefinitionPatch {
                definition_json: Some(json!({"name": "different", "match_pattern": "123456789"})),
                ..Default::default()
            },
        ))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Validation);
    assert!(
        error
            .message()
            .contains("regex length 9 exceeds configured cap 8")
    );
    assert_eq!(
        fixture
            .runtime
            .block_on(fixture.store.get(id, false))
            .unwrap(),
        original
    );
    assert_eq!(fixture.revision(), before);
    assert!(fixture.notifications().is_empty());
}

#[test]
fn toggle_pins_enabled_and_sync_preserves_the_pin() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("toggle", None, false, false);
    let before = fixture.revision();
    let result = fixture.runtime.block_on(fixture.store.toggle_enabled(id));
    assert!(result.is_ok(), "toggle should return the updated row");
    let toggled = result.unwrap();
    assert!(toggled.enabled);
    assert!(toggled.enabled_pinned);
    assert_eq!(fixture.revision(), before + 1);

    let pinned = fixture
        .runtime
        .block_on(fixture.store.update_from_sync(
            id,
            DefinitionPatch {
                enabled: Some(false),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(pinned, toggled);
    assert_eq!(fixture.revision(), before + 1);

    let updated = fixture
        .runtime
        .block_on(fixture.store.update_from_sync(
            id,
            DefinitionPatch {
                enabled: Some(false),
                definition_json: Some(
                    json!({"type": "pipeline", "name": "untrusted", "deprecated": true}),
                ),
                ..Default::default()
            },
        ))
        .unwrap();
    assert!(updated.enabled);
    assert!(updated.enabled_pinned);
    assert_eq!(updated.definition_json["name"], "toggle");
    assert_eq!(updated.definition_json["deprecated"], true);
    assert_eq!(fixture.revision(), before + 2);
    assert_eq!(
        fixture.notifications(),
        [
            format!("pipelines:{}", before + 1),
            format!("pipelines:{}", before + 2)
        ]
    );
}

#[test]
fn explicit_enabled_update_pins_even_when_the_value_matches() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("manual", None, true, false);
    let before = fixture.revision();
    let manual = fixture
        .runtime
        .block_on(fixture.store.update(
            id,
            DefinitionPatch {
                enabled: Some(true),
                ..Default::default()
            },
        ))
        .unwrap();
    assert!(
        manual.enabled_pinned,
        "an explicit enabled update must pin the value"
    );
    assert!(manual.enabled);
    assert_eq!(fixture.revision(), before + 1);

    let synced = fixture
        .runtime
        .block_on(fixture.store.update_from_sync(
            id,
            DefinitionPatch {
                enabled: Some(false),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(synced, manual);
    assert_eq!(fixture.revision(), before + 1);
}

#[test]
fn delete_is_idempotent_and_restore_rolls_back_on_live_conflict() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("restore", Some(PROJECT), true, false);
    let before = fixture.revision();
    assert!(fixture.runtime.block_on(fixture.store.delete(id)).unwrap());
    let tombstone = fixture
        .runtime
        .block_on(fixture.store.get(id, true))
        .unwrap();
    assert_eq!(tombstone.deleted_at, Some(tombstone.updated_at));
    assert!(!fixture.runtime.block_on(fixture.store.delete(id)).unwrap());
    assert_eq!(fixture.revision(), before + 1);

    let conflicting = fixture.seed("restore", Some(PROJECT), false, false);
    let error = fixture
        .runtime
        .block_on(fixture.store.restore(id))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Conflict);
    assert_eq!(
        fixture
            .runtime
            .block_on(fixture.store.get(id, true))
            .unwrap(),
        tombstone
    );
    assert_eq!(fixture.revision(), before + 1);

    assert!(
        fixture
            .runtime
            .block_on(fixture.store.delete(conflicting))
            .unwrap()
    );
    let restored = fixture.runtime.block_on(fixture.store.restore(id)).unwrap();
    assert_eq!(restored.id, id);
    assert!(restored.deleted_at.is_none());
    assert_eq!(fixture.revision(), before + 3);
    let error = fixture
        .runtime
        .block_on(fixture.store.restore(id))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Missing);
    assert_eq!(fixture.revision(), before + 3);
}

#[test]
fn move_switches_scope_and_source_and_rolls_back_on_conflict() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed("move", None, true, false);
    fixture.seed("move", Some(OTHER), false, false);
    let before = fixture.revision();
    let result = fixture
        .runtime
        .block_on(fixture.store.move_to_project(id, PROJECT));
    assert!(result.is_ok(), "move should return the scoped row");
    let local = result.unwrap();
    assert_eq!(local.id, id);
    assert_eq!(local.project_id, Some(PROJECT));
    assert_eq!(local.source, DefinitionSource::Project);
    assert_eq!(fixture.revision(), before + 1);

    let error = fixture
        .runtime
        .block_on(fixture.store.move_to_project(id, OTHER))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Conflict);
    assert_eq!(
        fixture
            .runtime
            .block_on(fixture.store.get(id, false))
            .unwrap(),
        local
    );
    assert_eq!(fixture.revision(), before + 1);

    let global = fixture
        .runtime
        .block_on(fixture.store.move_to_global(id))
        .unwrap();
    assert_eq!(global.id, id);
    assert_eq!(global.project_id, None);
    assert_eq!(global.source, DefinitionSource::Installed);
    assert_eq!(global.definition_json, local.definition_json);
    assert_eq!(fixture.revision(), before + 2);
}

#[test]
fn duplicate_copies_metadata_under_a_new_custom_identity() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let mut input = new_definition("original", Some(PROJECT));
    input.source = DefinitionSource::Project;
    let original = fixture
        .runtime
        .block_on(fixture.store.create(input))
        .unwrap();
    fixture
        .client
        .execute(
            "UPDATE pipeline_definitions SET enabled_pinned = true WHERE id = $1",
            &[&original.id],
        )
        .expect("seed an enabled pin on the source");
    let before = fixture.revision();
    let result = fixture
        .runtime
        .block_on(fixture.store.duplicate(original.id, "copy".into()));
    assert!(result.is_ok(), "duplicate should create a custom row");
    let copy = result.unwrap();
    assert_ne!(copy.id, original.id);
    assert_eq!(copy.project_id, original.project_id);
    assert_eq!(copy.source, DefinitionSource::Custom);
    assert_eq!(copy.name, "copy");
    let mut expected = original.definition_json;
    expected["name"] = json!("copy");
    assert_eq!(copy.definition_json, expected);
    assert_eq!(copy.description, original.description);
    assert_eq!(copy.version, original.version);
    assert_eq!(copy.canvas_json, original.canvas_json);
    assert_eq!(copy.tags, original.tags);
    assert_eq!(copy.enabled, original.enabled);
    assert!(!copy.enabled_pinned);
    let error = fixture
        .runtime
        .block_on(fixture.store.duplicate(original.id, "copy".into()))
        .unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Conflict);
    assert_eq!(fixture.revision(), before + 1);
}
