use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::sync::mcp_templates::{
    McpTemplateScan, refresh_template_instances, sync_bundled_mcp_templates,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

const CATALOG: &str = include_str!("../../../tests/contracts/catalog/catalog_tpl/sync.json");
const TEMPLATE_ROOT: &str = "shared/mcp/templates";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1";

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
        .expect("start an isolated migrated MCP template database"),
    )
}

struct Fixture {
    client: Client,
    pool: Pool,
    runtime: Runtime,
    tree: TempDir,
}

impl Fixture {
    fn new(database: &RunDatabase) -> Self {
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'MCP template fixture project')",
                &[&PROJECT_ID],
            )
            .unwrap();
        Self {
            client,
            pool: Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-mcp-template-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap(),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            tree: tempfile::tempdir().unwrap(),
        }
    }

    fn apply_files(&self, files: &Value) {
        for (relative, contents) in files.as_object().unwrap() {
            let path = self.tree.path().join(relative);
            if contents.is_null() {
                fs::remove_file(path).unwrap();
            } else {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents.as_str().unwrap()).unwrap();
            }
        }
    }

    fn root_path(&self, path: &str) -> PathBuf {
        self.tree.path().join(path.strip_prefix("<tree>/").unwrap())
    }

    fn seed_server(&mut self, seed: &Value) {
        let scope = match seed["project_id"].as_str().unwrap() {
            "<project>" => PROJECT_ID,
            "<global>" | GLOBAL_PROJECT_ID => GLOBAL_PROJECT_ID,
            scope => panic!("unknown fixture project {scope}"),
        };
        let template_id = seed["template_id"].as_str().map(|label| {
            let name = label
                .strip_prefix("<template:")
                .and_then(|name| name.strip_suffix('>'))
                .unwrap();
            self.client
                .query_one(
                    "SELECT id::text FROM mcp_server_templates
                     WHERE name = $1 AND project_id = $2::text::uuid",
                    &[&name, &scope],
                )
                .unwrap()
                .get::<_, String>(0)
        });
        let args = (!seed["args"].is_null()).then(|| seed["args"].to_string());
        let env = (!seed["env"].is_null()).then(|| seed["env"].to_string());
        self.client
            .execute(
                "INSERT INTO mcp_servers
                     (id, name, project_id, transport, command, args, env,
                      requires_oauth, connect_timeout, template_id)
                 VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5::text::jsonb,
                         $6::text::jsonb, NULL, NULL, $7::text::uuid)",
                &[
                    &seed["name"].as_str().unwrap(),
                    &scope,
                    &seed["transport"].as_str().unwrap(),
                    &seed["command"].as_str(),
                    &args,
                    &env,
                    &template_id,
                ],
            )
            .unwrap();
    }

    fn sync(&self, kwargs: &Value) -> Value {
        let roots = match &kwargs["templates_path"] {
            Value::Array(paths) => paths
                .iter()
                .map(|path| self.root_path(path.as_str().unwrap()))
                .collect(),
            Value::String(path) => vec![self.root_path(path)],
            Value::Null => vec![self.tree.path().join(TEMPLATE_ROOT)],
            paths => panic!("unexpected template roots {paths}"),
        };
        let project_root = kwargs["project_root"]
            .as_str()
            .map(|path| self.root_path(path));
        let project_id = kwargs["project_id"].as_str().map(|label| {
            assert_eq!(label, "<project>");
            PROJECT_ID
        });
        let report = self.runtime.block_on(sync_bundled_mcp_templates(
            &self.pool,
            McpTemplateScan {
                roots: &roots,
                tag: kwargs["tag"].as_str().unwrap_or("gobby"),
                project_id,
                project_root: project_root.as_deref(),
            },
        ));
        json!({
            "synced": report.synced,
            "updated": report.updated,
            "skipped": report.skipped,
            "orphaned": report.orphaned,
            "orphaned_global": report.orphaned_global,
            "errors": report.errors,
            "adoption_skipped": report.adoption_skipped,
        })
    }

    fn refresh(&self) -> Value {
        let report = self
            .runtime
            .block_on(refresh_template_instances(&self.pool));
        let errors: Map<String, Value> = report
            .errors
            .into_iter()
            .map(|(id, error)| {
                (
                    id,
                    json!({"name": error.name, "project_id": error.project_id, "error": error.error}),
                )
            })
            .collect();
        json!({"refreshed": report.refreshed, "errors": errors})
    }

    fn rows(&mut self) -> Value {
        let mut ids = BTreeMap::new();
        let mut tables = Map::new();
        for (table, query) in [
            (
                "mcp_server_templates",
                "SELECT (to_jsonb(t) - 'created_at' - 'updated_at')::text
                 FROM mcp_server_templates t ORDER BY name, project_id",
            ),
            (
                "mcp_servers",
                "SELECT (to_jsonb(s) - 'created_at' - 'updated_at')::text
                 FROM mcp_servers s ORDER BY name, project_id",
            ),
        ] {
            let rows = self
                .client
                .query(query, &[])
                .unwrap()
                .iter()
                .map(|row| {
                    let raw: String = row.get(0);
                    let mut value: Value = serde_json::from_str(&raw).unwrap();
                    let label = format!("<id:{}>", ids.len() + 1);
                    ids.insert(value["id"].as_str().unwrap().to_owned(), label.clone());
                    value["id"] = json!(label);
                    value["project_id"] = match value["project_id"].as_str().unwrap() {
                        GLOBAL_PROJECT_ID => json!("<global>"),
                        PROJECT_ID => json!("<project>"),
                        scope => panic!("unexpected stored project {scope}"),
                    };
                    if let Some(path) = value["source_path"].as_str() {
                        let relative = Path::new(path).strip_prefix(self.tree.path()).unwrap();
                        value["source_path"] = json!(format!("<tree>/{}", relative.display()));
                    }
                    if let Some(template_id) = value["template_id"].as_str() {
                        value["template_id"] = json!(ids[template_id]);
                    }
                    value
                })
                .collect();
            tables.insert(table.to_owned(), Value::Array(rows));
        }
        Value::Object(tables)
    }
}

fn catalog_case(id: &str) -> Value {
    let catalog: Value = serde_json::from_str(CATALOG).unwrap();
    catalog["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing MCP catalog case {id}"))
        .clone()
}

fn expected_rows(case: &Value) -> Value {
    let mut tables = case["expect"]["result"]["rows"]
        .as_object()
        .unwrap()
        .clone();
    for rows in tables.values_mut() {
        for row in rows.as_array_mut().unwrap() {
            for field in ["definition", "args", "env", "headers", "template_values"] {
                if let Some(raw) = row[field].as_str() {
                    row[field] = serde_json::from_str(raw).unwrap();
                }
            }
        }
    }
    Value::Object(tables)
}

fn replay(case_id: &str) -> Option<(Value, Value)> {
    let database = isolated_database()?;
    let mut fixture = Fixture::new(&database);
    let case = catalog_case(case_id);
    fixture.apply_files(&case["kwargs"]["tree"]);
    let steps = case["kwargs"]["steps"].as_array().unwrap();
    let expected = case["expect"]["result"]["steps"].as_array().unwrap();
    let rows = expected_rows(&case);
    assert_eq!(steps.len(), expected.len(), "{case_id}");
    for (index, (step, expected)) in steps.iter().zip(expected).enumerate() {
        let actual = if let Some(run) = step["run"].as_str() {
            match run {
                "mcp_templates" => json!({"result": fixture.sync(&step["kwargs"])}),
                "refresh_instances" => {
                    let before = fixture.rows();
                    assert_eq!(before["mcp_server_templates"], rows["mcp_server_templates"]);
                    assert!(before["mcp_servers"][0]["runtime_hook"].is_null());
                    json!({"result": fixture.refresh()})
                }
                run => panic!("unexpected MCP catalog operation {run}"),
            }
        } else if let Some(files) = step.get("files") {
            fixture.apply_files(files);
            json!("files")
        } else {
            let call = &step["call"];
            assert_eq!(call["registry"], "mcp");
            assert_eq!(call["method"], "upsert");
            fixture.seed_server(&call["kwargs"]);
            json!("call")
        };
        assert_eq!(&actual, expected, "{case_id} step {index}");
    }
    Some((fixture.rows(), rows))
}

#[test]
fn mcp_template_sync_matches_python_legacy_adoption() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_adopt_exact_legacy_rows") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_sync_leaves_project_legacy_instances_unattached() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_project_row_not_adopted") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_sync_matches_python_global_and_project_rows() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_global_and_project_override_guard")
    {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_sync_matches_python_pruning_a_removed_candidate() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_removed_file_pruned") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_sync_prunes_after_an_authoritative_empty_scan() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_last_file_gone_pruned") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_sync_preserves_rows_when_the_root_is_missing() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_missing_root_no_prune") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_refresh_updates_only_the_stored_instance_configuration() {
    if let Some((actual, expected)) = replay("sync_mcp_templates_instance_hook_retrofitted") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn mcp_template_refresh_preserves_instance_owned_metadata() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let case = catalog_case("sync_mcp_templates_instance_hook_retrofitted");
    let mut expected = expected_rows(&case);
    let template = &expected["mcp_server_templates"][0];
    let name = template["name"].as_str().unwrap();
    let source_path = fixture.root_path(template["source_path"].as_str().unwrap());
    fixture
        .client
        .execute(
            "INSERT INTO mcp_server_templates
                 (id, name, project_id, owner, source_path, definition, definition_hash)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'gobby', $3, $4::text::jsonb, $5)",
            &[
                &name,
                &GLOBAL_PROJECT_ID,
                &source_path.to_str().unwrap(),
                &template["definition"].to_string(),
                &template["definition_hash"].as_str().unwrap(),
            ],
        )
        .unwrap();
    let seed = case["kwargs"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|step| step.get("call"))
        .unwrap();
    fixture.seed_server(&seed["kwargs"]);
    fixture
        .client
        .execute(
            "UPDATE mcp_servers SET enabled = false, description = 'operator description'
             WHERE name = $1 AND project_id = $2::text::uuid",
            &[&name, &GLOBAL_PROJECT_ID],
        )
        .unwrap();
    let before = fixture.rows();
    assert!(before["mcp_servers"][0]["runtime_hook"].is_null());
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    expected["mcp_servers"][0]["enabled"] = json!(false);
    expected["mcp_servers"][0]["description"] = json!("operator description");
    assert_eq!(fixture.rows(), expected);
}

#[test]
fn mcp_template_adoption_preserves_synthetic_references_without_values() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let template = |name: &str| {
        format!(
            "name: {name}\ndescription: Synthetic reference fixture\nversion: 1\nenabled: true\ntransport: stdio\ncommand: synthetic-command\nparams:\n  - name: token\n    env: SYNTH_TOKEN\n    required: true\n    secret: true\n    default_secret: synth_template_token\n"
        )
    };
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/exact.yaml"): template("synth-ref-exact"),
        format!("{TEMPLATE_ROOT}/drift.yaml"): template("synth-ref-drift"),
    }));
    let exact = "$secret:synth_template_token";
    let drift = "$secret:synth_other_token";
    for (name, reference) in [("synth-ref-exact", exact), ("synth-ref-drift", drift)] {
        fixture.seed_server(&json!({
            "name": name,
            "project_id": "<global>",
            "transport": "stdio",
            "command": "synthetic-command",
            "env": {"SYNTH_TOKEN": reference},
        }));
    }
    let result = fixture.sync(&Value::Null);
    assert_eq!(result["synced"], 2);
    assert_eq!(result["errors"], json!([]));
    assert_eq!(
        result["adoption_skipped"],
        json!({"synth-ref-drift": "env"})
    );
    let state = fixture.rows();
    let rows = state["mcp_servers"].as_array().unwrap();
    assert_eq!(rows[0]["env"], json!({"SYNTH_TOKEN": drift}));
    assert!(rows[0]["template_id"].is_null());
    assert_eq!(rows[1]["env"], json!({"SYNTH_TOKEN": exact}));
    assert_eq!(rows[1]["template_values"], json!({"token": exact}));
    assert_eq!(
        rows[1]["template_id"],
        state["mcp_server_templates"][1]["id"]
    );
}
