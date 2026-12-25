use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::sync::variables::{VariableFile, sync_bundled_variables};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use postgres::fallible_iterator::FallibleIterator;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

mod common;

const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1";
const ORACLE: &str = include_str!("fixtures/variable_sync_oracle.json");
const CATALOG: &str = include_str!("../../../tests/contracts/catalog/catalog_tpl/sync.json");

fn isolated_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let identity = schema_identity();
    Some(
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("start an isolated migrated variable database"),
    )
}

struct Fixture {
    client: Client,
    pool: Pool,
    runtime: Runtime,
}

impl Fixture {
    fn new(db: &RunDatabase) -> Self {
        let mut client = connect_readwrite_without_grant(db.url()).unwrap();
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'variable fixture project')",
                &[&PROJECT_ID],
            )
            .unwrap();
        client
            .batch_execute("LISTEN gobby_definition_revisions")
            .unwrap();
        let pool = Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-variable-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        Self {
            client,
            pool,
            runtime,
        }
    }

    fn revision(&mut self) -> i64 {
        self.client
            .query_opt(
                "SELECT revision FROM definition_revisions WHERE domain = 'variables'",
                &[],
            )
            .unwrap()
            .map_or(0, |row| row.get(0))
    }

    fn notifications(&mut self) -> Vec<String> {
        self.client
            .notifications()
            .iter()
            .map(|notice| Ok(notice.payload().to_owned()))
            .collect()
            .unwrap()
    }

    fn seed(&mut self, call: &Value) {
        let mut txn = self.client.transaction().unwrap();
        match text(&call["method"]) {
            "create" => {
                let args = &call["kwargs"];
                let project = args["project_id"].as_str().map(|label| {
                    assert_eq!(label, "<project>");
                    PROJECT_ID
                });
                txn.execute(
                    "INSERT INTO session_variable_defaults (id, project_id, name, default_value, source, tags)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, $4, $5::text::jsonb)",
                    &[&project, &text(&args["name"]), &args["default_value"].to_string(),
                      &text(&args["source"]), &args["tags"].to_string()],
                ).unwrap();
            }
            "toggle_enabled" => {
                assert_eq!(txn.execute(
                    "UPDATE session_variable_defaults SET enabled = NOT enabled, enabled_pinned = true,
                         updated_at = clock_timestamp() WHERE name = $1 AND project_id IS NULL",
                    &[&text(&call["row"])],
                ).unwrap(), 1);
            }
            method => panic!("unhandled variable fixture seed {method}"),
        }
        txn.execute(
            "INSERT INTO definition_revisions (domain, revision) VALUES ('variables', 1)
             ON CONFLICT (domain) DO UPDATE SET revision = definition_revisions.revision + 1",
            &[],
        )
        .unwrap();
        txn.commit().unwrap();
    }

    fn sync(&self, files: &BTreeMap<String, String>) -> Value {
        let inputs: Vec<_> = files
            .iter()
            .map(|(path, contents)| VariableFile {
                relative_path: Path::new(path.strip_prefix("shared/").unwrap()),
                contents: Ok(contents),
            })
            .collect();
        let report = self
            .runtime
            .block_on(sync_bundled_variables(&self.pool, &inputs));
        json!({
            "success": report.errors.is_empty(), "synced": report.synced,
            "updated": report.updated, "skipped": report.skipped,
            "orphaned": report.orphaned, "errors": report.errors,
        })
    }

    fn rows(&mut self) -> Vec<Value> {
        self.client.query(
            "SELECT to_jsonb(row)::text FROM session_variable_defaults row ORDER BY name, project_id",
            &[],
        ).unwrap().into_iter().map(|row| serde_json::from_str(row.get(0)).unwrap()).collect()
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn write_tree(tree: &mut BTreeMap<String, String>, entries: &Value) {
    for (path, contents) in entries.as_object().unwrap() {
        if let Some(contents) = contents.as_str() {
            tree.insert(path.clone(), contents.to_owned());
        } else {
            assert!(contents.is_null());
            tree.remove(path);
        }
    }
}

fn normalize_row(mut row: Value) -> Value {
    let fields = row.as_object_mut().unwrap();
    fields.remove("id");
    fields.remove("created_at");
    fields.remove("updated_at");
    if fields["project_id"] == PROJECT_ID {
        fields.insert("project_id".to_owned(), "<project>".into());
    }
    for key in ["default_value", "tags"] {
        if fields[key].is_object() || fields[key].is_array() {
            *fields.get_mut(key).unwrap() = fields[key].to_string().into();
        }
    }
    row
}

fn replay(fixture: &mut Fixture, case: &Value, oracle: &Value) {
    fixture
        .client
        .batch_execute("DELETE FROM session_variable_defaults")
        .unwrap();
    let id = text(&case["id"]);
    let baseline = fixture.revision();
    let mut previous_revision = baseline;
    let mut previous_rows = fixture.rows();
    let mut tree = BTreeMap::new();
    write_tree(&mut tree, &case["kwargs"]["tree"]);
    let expected = &case["expect"]["result"];
    for (index, step) in case["kwargs"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let ran = step.get("run").is_some();
        if ran {
            let mut report = expected["steps"][index]["result"].clone();
            if id == "sync_variables_invalid_value" {
                let errors = report["errors"].as_array_mut().unwrap();
                assert_eq!(errors.len(), 1);
                assert!(text(&errors[0]).contains("description\n  Input should be a valid string"));
                errors[0] = "Failed to sync variable 'synth_bad' from a.yaml: Invalid variable definition: description: Input should be a valid string".into();
            }
            assert_eq!(fixture.sync(&tree), report, "{id} report at step {index}");
        } else if let Some(files) = step.get("files") {
            write_tree(&mut tree, files);
        } else if let Some(call) = step.get("call") {
            fixture.seed(call);
        } else {
            panic!("unhandled variable fixture step {step}");
        }

        let revision = fixture.revision();
        assert_eq!(
            revision - baseline,
            oracle["revisions"][id][index].as_i64().unwrap(),
            "{id} revision at step {index}"
        );
        let notifications: Vec<_> = if ran {
            ((previous_revision + 1)..=revision)
                .map(|number| format!("variables:{number}"))
                .collect()
        } else {
            Vec::new()
        };
        assert_eq!(
            fixture.notifications(),
            notifications,
            "{id} notifications at step {index}"
        );

        let rows = fixture.rows();
        if revision == previous_revision {
            assert_eq!(rows, previous_rows, "{id} unexpected write at step {index}");
        }
        for before in &previous_rows {
            let after = rows
                .iter()
                .find(|row| {
                    row["name"] == before["name"] && row["project_id"] == before["project_id"]
                })
                .unwrap();
            assert_eq!(
                before["id"], after["id"],
                "{id} row identity at step {index}"
            );
        }
        previous_rows = rows;
        previous_revision = revision;
    }
    let actual: Vec<_> = previous_rows.into_iter().map(normalize_row).collect();
    let expected: Vec<_> = expected["rows"]["session_variable_defaults"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(normalize_row)
        .collect();
    assert_eq!(actual, expected, "{id} final rows");
}

#[test]
fn variable_sync_preserves_types_and_scoped_overrides() {
    let Some(db) = isolated_database() else {
        return;
    };
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let mut fixture = Fixture::new(&db);
    replay(&mut fixture, &oracle["cases"][0], &oracle);

    let stored_types: Vec<(String, Option<String>)> = fixture
        .client
        .query(
            "SELECT name, jsonb_typeof(default_value) FROM session_variable_defaults
             WHERE project_id IS NULL AND deleted_at IS NULL ORDER BY name",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        stored_types,
        [
            ("synth_custom".to_owned(), Some("string".to_owned())),
            ("synth_null".to_owned(), None),
            ("synth_restore".to_owned(), Some("array".to_owned())),
            ("synth_shared".to_owned(), Some("object".to_owned())),
            ("synth_text".to_owned(), Some("string".to_owned())),
        ]
    );
}

#[test]
fn variable_sync_matches_python_catalog() {
    let Some(db) = isolated_database() else {
        return;
    };
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let catalog: Value = serde_json::from_str(CATALOG).unwrap();
    let mut fixture = Fixture::new(&db);
    let cases: Vec<_> = catalog["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| text(&case["id"]).starts_with("sync_variables_"))
        .collect();
    assert_eq!(cases.len(), 4);
    for case in cases {
        replay(&mut fixture, case, &oracle);
    }
}

#[test]
fn bundled_variables_use_python_truthiness_and_preserve_typed_noops() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let path = "shared/workflows/variables/synthetic.yaml".to_owned();
    let first = r#"variables:
  synth_text:
    value: {nested: [true, 9007199254740993]}
    enabled: "false"
  synth_list:
    value: "[1]"
    enabled: []
  synth_zero:
    enabled: 0
"#;
    let files = BTreeMap::from([(path.clone(), first.to_owned())]);
    assert_eq!(fixture.sync(&files)["synced"], 3);
    let rows = fixture.rows();
    assert_eq!(rows[0]["enabled"], false);
    assert_eq!(rows[0]["default_value"], "[1]");
    assert_eq!(rows[1]["enabled"], true);
    assert_eq!(rows[2]["enabled"], false);
    let changed = first
        .replace("[true, 9007199254740993]", "[1, 9007199254740993]")
        .replace("\"[1]\"", "[1]");
    let files = BTreeMap::from([(path.clone(), changed.clone())]);
    assert_eq!(fixture.sync(&files)["skipped"], 3);
    assert_eq!(fixture.rows(), rows);
    let files = BTreeMap::from([(
        path,
        changed.replace("9007199254740993]", "9007199254740992.0]"),
    )]);
    assert_eq!(fixture.sync(&files)["updated"], 1);
    assert_eq!(fixture.revision(), 4);
}

#[test]
fn embedded_variable_publication_is_idempotent() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let report =
        fixture
            .runtime
            .block_on(gobby_templates::sync::variables::sync_embedded_variables(
                &fixture.pool,
            ));
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(report.synced > 0);
    let revision = fixture.revision();
    let rows = fixture.rows();
    let repeated =
        fixture
            .runtime
            .block_on(gobby_templates::sync::variables::sync_embedded_variables(
                &fixture.pool,
            ));
    assert!(repeated.errors.is_empty(), "{repeated:?}");
    assert_eq!(
        (repeated.synced, repeated.updated, repeated.orphaned),
        (0, 0, 0)
    );
    assert_eq!(repeated.skipped, report.synced);
    assert_eq!(fixture.rows(), rows);
    assert_eq!(fixture.revision(), revision);
}

#[test]
fn stale_fence_refuses_variable_publication_and_orphan_cleanup() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let tree = |name| {
        BTreeMap::from([(
            format!("shared/workflows/variables/{name}.yaml"),
            format!("variables: {{{name}: {{value: 1}}}}"),
        )])
    };
    assert_eq!(fixture.sync(&tree("synth_previous"))["synced"], 1);
    let before = (fixture.rows(), fixture.revision());
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&tree("synth_replacement"));

    assert_eq!((fixture.rows(), fixture.revision()), before);
    assert!(!report["errors"].as_array().unwrap().is_empty());
}

#[test]
fn variable_scan_errors_preserve_orphans_and_publish_valid_siblings() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let initial = BTreeMap::from([(
        "shared/workflows/variables/old.yaml".to_owned(),
        "variables: {synth_old: {value: 1}}".to_owned(),
    )]);
    assert_eq!(fixture.sync(&initial)["synced"], 1);
    let files = [
        VariableFile {
            relative_path: Path::new("workflows/variables/z.yaml"),
            contents: Err("[Errno 13] Permission denied: 'workflows/variables/z.yaml'"),
        },
        VariableFile {
            relative_path: Path::new("workflows/variables/a.yaml"),
            contents: Ok("variables: {synth_bad: 5, synth_sibling: {value: true}}"),
        },
    ];
    let report = fixture
        .runtime
        .block_on(sync_bundled_variables(&fixture.pool, &files));
    assert_eq!(report.synced, 1);
    assert_eq!(report.orphaned, 0);
    assert_eq!(
        report.errors,
        [
            "Variable 'synth_bad' in a.yaml is not a dict",
            "Failed to parse variable file 'workflows/variables/z.yaml': [Errno 13] Permission denied: 'workflows/variables/z.yaml'",
        ]
    );
    let rows = fixture.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "synth_old");
    assert!(rows[0]["deleted_at"].is_null());
    assert_eq!(rows[1]["name"], "synth_sibling");
    assert_eq!(fixture.revision(), 2);
}

#[test]
fn variable_restore_collision_reports_python_conflict_and_preserves_rows() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let path = "shared/workflows/variables/fixture.yaml".to_owned();
    let name = "synth_'quoted\\path";
    let initial = BTreeMap::from([(
        path.clone(),
        json!({ "variables": { (name): { "value": 1 }, "synth_other": { "value": 4 } } })
            .to_string(),
    )]);
    assert_eq!(fixture.sync(&initial)["synced"], 2);
    let without_collision = BTreeMap::from([(
        path.clone(),
        "variables: {synth_other: {value: 4}}".to_owned(),
    )]);
    assert_eq!(fixture.sync(&without_collision)["orphaned"], 1);
    fixture.seed(&json!({ "method": "create", "kwargs": {
        "name": name, "source": "custom", "default_value": 2, "tags": [],
    }}));
    let before = fixture.rows();
    let revision = fixture.revision();
    assert_eq!(
        fixture.notifications(),
        ["variables:1", "variables:2", "variables:3"]
    );

    let candidate = BTreeMap::from([(
        path,
        json!({ "variables": { (name): { "value": 3 } } }).to_string(),
    )]);
    assert_eq!(
        fixture.sync(&candidate),
        json!({
            "success": false, "synced": 0, "updated": 0, "skipped": 0, "orphaned": 0,
            "errors": [r#"Failed to sync variable 'synth_'quoted\path' from fixture.yaml: Session variable default "synth_'quoted\\path" already exists in global"#],
        })
    );
    assert_eq!(fixture.rows(), before);
    assert_eq!(fixture.revision(), revision);
    assert!(fixture.notifications().is_empty());
}

#[test]
fn variable_sync_keeps_large_float_idempotent() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let files = BTreeMap::from([(
        "shared/workflows/variables/fixture.yaml".to_owned(),
        "variables: {synth_large: {value: 1.0e+300}}".to_owned(),
    )]);
    assert_eq!(fixture.sync(&files)["synced"], 1);
    let before = fixture.rows();
    assert_eq!(before[0]["default_value"].as_f64(), Some(1.0e+300));
    assert_eq!(fixture.revision(), 1);
    assert_eq!(fixture.notifications(), ["variables:1"]);
    for _ in 0..2 {
        assert_eq!(
            fixture.sync(&files),
            json!({
                "success": true, "synced": 0, "updated": 0, "skipped": 1, "orphaned": 0,
                "errors": [],
            })
        );
        assert_eq!(fixture.rows(), before);
        assert_eq!(fixture.revision(), 1);
        assert!(fixture.notifications().is_empty());
    }
}

/// Bundled defaults may name an edit ledger: the sync loads them, though no one may author them.
#[test]
fn variable_sync_loads_defaults_for_the_edit_ledgers() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let mut names = [
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
        "task_live_edit_starts",
        "task_edited_file_times",
        "task_edited_file_checkouts_history",
        "task_edited_file_checkouts_history_started_at",
        "session_edited_files",
        "task_edited_files",
    ];
    names.sort_unstable();
    let contents = names.iter().fold("variables:\n".to_owned(), |yaml, name| {
        yaml + &format!("  {name}:\n    value: {{}}\n")
    });
    let files = BTreeMap::from([(
        "shared/workflows/variables/fixture.yaml".to_owned(),
        contents,
    )]);
    assert_eq!(
        fixture.sync(&files),
        json!({
            "success": true, "synced": 8, "updated": 0, "skipped": 0, "orphaned": 0,
            "errors": [],
        })
    );
    let rows = fixture.rows();
    let mut loaded: Vec<_> = rows
        .iter()
        .map(|row| (text(&row["name"]), &row["default_value"], &row["enabled"]))
        .collect();
    // The database's collation orders these names differently.
    loaded.sort_unstable_by_key(|(name, ..)| *name);
    let (empty, enabled) = (json!({}), json!(true));
    let expected: Vec<_> = names.iter().map(|name| (*name, &empty, &enabled)).collect();
    assert_eq!(loaded, expected);
}
