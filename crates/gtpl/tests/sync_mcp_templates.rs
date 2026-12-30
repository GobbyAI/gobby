use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::secrets::SecretStore;
use gobby_templates::sync::mcp_templates::{
    McpTemplateRefreshReport, McpTemplateScan, refresh_template_instances,
    sync_bundled_mcp_templates,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

mod common;

const CATALOG: &str = include_str!("../../../tests/contracts/catalog/catalog_tpl/sync.json");
const TEMPLATE_ROOT: &str = "shared/mcp/templates";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1";

fn isolated_database() -> Option<RunDatabase> {
    let url = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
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
    pool: Arc<Pool>,
    store: SecretStore,
    runtime: Runtime,
    tree: TempDir,
    // The store's disposable key location, never the operator's home.
    _home: TempDir,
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
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-mcp-template-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap(),
        );
        let home = tempfile::tempdir().unwrap();
        Self {
            client,
            store: SecretStore::new(Arc::clone(&pool), home.path().to_path_buf()),
            pool,
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            tree: tempfile::tempdir().unwrap(),
            _home: home,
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

    /// Provisions the store's key material under the fixture's temporary home. The store
    /// refuses to create a key beside existing secret rows, so a test that seeds raw rows
    /// and then expects an encrypted write calls this first.
    fn provision_secret_key(&self) {
        self.runtime
            .block_on(self.store.seal(b"fixture", b"fixture"))
            .expect("provisioning the store's secret key failed");
    }

    fn root_path(&self, path: &str) -> PathBuf {
        self.tree.path().join(path.strip_prefix("<tree>/").unwrap())
    }

    fn seed_template(&mut self, name: &str, owner: &str, enabled: bool, extra: Value) {
        let mut definition = json!({
            "name": name,
            "version": 1,
            "transport": "stdio",
            "command": "synthetic-command",
        });
        definition
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.client
            .execute(
                "INSERT INTO mcp_server_templates
                     (id, name, project_id, owner, enabled, definition, definition_hash)
                 VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5::text::jsonb, $6)",
                &[
                    &name,
                    &GLOBAL_PROJECT_ID,
                    &owner,
                    &enabled,
                    &definition.to_string(),
                    &"synthetic-prior-definition-hash",
                ],
            )
            .unwrap();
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
        let headers = (!seed["headers"].is_null()).then(|| seed["headers"].to_string());
        let values =
            (!seed["template_values"].is_null()).then(|| seed["template_values"].to_string());
        self.client
            .execute(
                "INSERT INTO mcp_servers
                     (id, name, project_id, transport, command, args, env,
                      requires_oauth, connect_timeout, template_id, headers, template_values)
                 VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5::text::jsonb,
                         $6::text::jsonb, NULL, NULL, $7::text::uuid, $8::text::jsonb, $9::text::jsonb)",
                &[
                    &seed["name"].as_str().unwrap(),
                    &scope,
                    &seed["transport"].as_str().unwrap(),
                    &seed["command"].as_str(),
                    &args,
                    &env,
                    &template_id,
                    &headers,
                    &values,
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

    fn refresh_report(&self) -> McpTemplateRefreshReport {
        self.runtime
            .block_on(refresh_template_instances(&self.pool, &self.store))
    }

    fn refresh(&self) -> Value {
        let report = self.refresh_report();
        assert!(report.scan_error.is_none(), "{:?}", report.scan_error);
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
fn mcp_template_refresh_refuses_gobbys_names_and_leaves_the_server_unchanged() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    for (name, extra) in [
        ("synth-key", json!({"env": {"GOBBY_FIXTURE": "plain"}})),
        ("synth-args", json!({"args": ["${DATABASE_URL}"]})),
        ("synth-valid", json!({"args": ["${HOME}"]})),
    ] {
        fixture.seed_template(name, "user", true, extra);
        fixture.seed_server(&json!({
            "name": name, "project_id": "<global>", "transport": "stdio",
            "command": "previous-command", "template_id": format!("<template:{name}>"),
        }));
    }
    let result = fixture.refresh();
    assert_eq!(result["refreshed"], json!(1));
    let errors: BTreeMap<_, _> = result["errors"]
        .as_object()
        .unwrap()
        .values()
        .map(|error| {
            (
                error["name"].as_str().unwrap(),
                error["error"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(errors["synth-args"].starts_with("MCP args may not use DATABASE_URL"));
    assert!(errors["synth-key"].starts_with("MCP env \"GOBBY_FIXTURE\": names"));
    for (name, command) in [
        ("synth-key", "previous-command"),
        ("synth-args", "previous-command"),
        ("synth-valid", "synthetic-command"),
    ] {
        let stored: String = fixture
            .client
            .query_one("SELECT command FROM mcp_servers WHERE name = $1", &[&name])
            .unwrap()
            .get(0);
        assert_eq!(stored, command, "{name}");
    }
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

fn template_yaml(name: &str, version: u32, extra: &str) -> String {
    format!(
        "name: {name}\nversion: {version}\ntransport: stdio\ncommand: synthetic-command\n{extra}"
    )
}

#[test]
fn mcp_template_sync_preserves_inert_definition_metadata() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/fields.yaml"): template_yaml(
            "synth-fields", 1,
            "browser_policy:\n  denied_tools: [synthetic-tool]\nruntime_launch:\n  config_file:\n    argument: --fixture-config\n    content: {label: inert}\n"
        ),
        format!("{TEMPLATE_ROOT}/legacy.yaml"): template_yaml("synth-legacy", 1, ""),
        format!("{TEMPLATE_ROOT}/malformed.yaml"): template_yaml(
            "synth-malformed", 1,
            "runtime_launch:\n  config_file:\n    argument: --fixture-config\n"
        ),
    }));
    let result = fixture.sync(&Value::Null);
    assert_eq!(result["synced"], 3);
    assert_eq!(result["errors"], json!([]));
    let rows = fixture.rows();
    let templates = rows["mcp_server_templates"].as_array().unwrap();
    assert_eq!(templates.len(), 3);
    assert_eq!(templates[0]["name"], "synth-fields");
    let definition = &templates[0]["definition"];
    assert_eq!(
        definition["browser_policy"],
        json!({"denied_tools": ["synthetic-tool"]}),
    );
    assert_eq!(
        definition["runtime_launch"],
        json!({"config_file": {"argument": "--fixture-config", "content": {"label": "inert"}}}),
    );
    assert_eq!(templates[1]["name"], "synth-legacy");
    assert!(templates[1]["definition"].get("browser_policy").is_none());
    assert!(templates[1]["definition"].get("runtime_launch").is_none());
    assert_eq!(templates[2]["name"], "synth-malformed");
    assert_eq!(
        templates[2]["definition"]["runtime_launch"],
        json!({"config_file": {"argument": "--fixture-config"}}),
    );
    assert_eq!(rows["mcp_servers"], json!([]));
}

#[test]
fn stale_fence_refuses_mcp_template_publication_and_orphan_cleanup() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-previous", "gobby", true, json!({}));
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/replacement.yaml"): template_yaml("synth-replacement", 1, ""),
    }));
    let before = fixture.rows();
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&Value::Null);

    assert_eq!(fixture.rows(), before);
    assert!(report["errors"].as_array().unwrap().iter().any(|error| {
        error
            .as_str()
            .unwrap()
            .starts_with("Failed to publish MCP templates:")
    }));
}

#[test]
fn stale_fence_refuses_mcp_legacy_adoption_even_without_template_root() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-legacy", "gobby", true, json!({}));
    fixture.seed_server(&json!({
        "name": "synth-legacy", "project_id": "<global>",
        "transport": "stdio", "command": "synthetic-command",
    }));
    let before = fixture.rows();
    assert!(before["mcp_servers"][0]["template_id"].is_null());
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&Value::Null);

    assert_eq!(fixture.rows(), before);
    assert!(report["errors"].as_array().unwrap().iter().any(|error| {
        error
            .as_str()
            .unwrap()
            .starts_with("Failed to scan legacy MCP instances:")
    }));
}

#[test]
fn mcp_template_database_error_preserves_sibling_and_suppresses_pruning() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-previous", "gobby", true, json!({}));
    fixture
        .client
        .batch_execute(
            "ALTER TABLE mcp_server_templates ADD CONSTRAINT synthetic_reject_template
         CHECK (name <> 'synth-rejected')",
        )
        .unwrap();
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/a-rejected.yaml"): template_yaml("synth-rejected", 1, ""),
        format!("{TEMPLATE_ROOT}/b-sibling.yaml"): template_yaml("synth-sibling", 1, ""),
    }));

    let report = fixture.sync(&Value::Null);

    assert_eq!(report["synced"], 1);
    assert_eq!(report["orphaned"], 0);
    assert_eq!(report["errors"].as_array().unwrap().len(), 1);
    let rows = fixture.rows();
    let names: Vec<_> = rows["mcp_server_templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["synth-previous", "synth-sibling"]);
}

#[test]
fn mcp_template_sync_reports_bad_files_without_pruning_or_blocking_adoption() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-absent", "gobby", true, json!({}));
    fixture.seed_template("synth-broken", "gobby", true, json!({}));
    fixture.seed_server(&json!({
        "name": "synth-valid", "project_id": "<global>",
        "transport": "stdio", "command": "synthetic-command",
    }));
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/broken.yaml"): "name: [",
        format!("{TEMPLATE_ROOT}/wrong-shape.yaml"): template_yaml("synth-wrong-shape", 1, "args: [1]\n"),
        format!("{TEMPLATE_ROOT}/valid.yaml"): template_yaml("synth-valid", 1, ""),
    }));
    let before = fixture.rows();
    let result = fixture.sync(&Value::Null);
    let errors = result["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "both malformed files must be reported");
    for filename in ["broken.yaml", "wrong-shape.yaml"] {
        assert!(
            errors
                .iter()
                .any(|error| error.as_str().unwrap().contains(filename)),
            "missing error for {filename}"
        );
    }
    assert_eq!(result["synced"], 1);
    assert_eq!(result["orphaned"], 0);
    assert_eq!(result["orphaned_global"], 0);
    assert_eq!(result["adoption_skipped"], json!({}));
    let rows = fixture.rows();
    assert_eq!(
        rows["mcp_server_templates"][0],
        before["mcp_server_templates"][0]
    );
    assert_eq!(
        rows["mcp_server_templates"][1],
        before["mcp_server_templates"][1]
    );
    assert_eq!(rows["mcp_server_templates"][2]["name"], "synth-valid");
    assert_eq!(
        rows["mcp_servers"][0]["template_id"],
        rows["mcp_server_templates"][2]["id"]
    );
}

#[test]
fn mcp_template_bundled_scan_preserves_same_scope_user_row() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-owner", "user", true, json!({}));
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/owner.yaml"): template_yaml("synth-owner", 2, ""),
    }));
    let before = fixture.rows();
    let result = fixture.sync(&Value::Null);
    assert_eq!(result["skipped"], 1);
    assert_eq!(result["errors"], json!([]));
    assert_eq!(fixture.rows(), before);
}

#[test]
fn mcp_template_user_scan_requires_explicit_override_of_bundled_row() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-conflict", "gobby", true, json!({}));
    let path = format!("{TEMPLATE_ROOT}/conflict.yaml");
    fixture.apply_files(&json!({ path.clone(): template_yaml("synth-conflict", 2, "") }));
    let before = fixture.rows();
    let kwargs = json!({"tag": "user"});
    let denied = fixture.sync(&kwargs);
    let errors = denied["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "collision must be reported");
    assert!(errors[0].as_str().unwrap().contains("synth-conflict"));
    assert_eq!(fixture.rows(), before);

    fixture.apply_files(&json!({ path: template_yaml("synth-conflict", 3, "override: true\n") }));
    let allowed = fixture.sync(&kwargs);
    assert_eq!(allowed["updated"], 1);
    assert_eq!(allowed["errors"], json!([]));
    let rows = fixture.rows();
    let row = &rows["mcp_server_templates"][0];
    assert_eq!(row["owner"], "user");
    assert_eq!(row["definition"]["version"], 3);
    assert_eq!(row["id"], before["mcp_server_templates"][0]["id"]);
}

#[test]
fn mcp_template_sync_keeps_operator_disabled_template_disabled() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-toggle", "gobby", false, json!({}));
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/toggle.yaml"): template_yaml("synth-toggle", 2, "enabled: true\n"),
    }));
    let result = fixture.sync(&Value::Null);
    assert_eq!(result["updated"], 1);
    assert_eq!(result["errors"], json!([]));
    let rows = fixture.rows();
    assert_eq!(rows["mcp_server_templates"][0]["definition"]["version"], 2);
    assert_eq!(rows["mcp_server_templates"][0]["enabled"], false);
}

#[test]
fn mcp_template_adoption_rejects_plaintext_secret_param_without_reporting_it() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let plaintext = "synthetic-plaintext-test-value";
    fixture.apply_files(&json!({
        format!("{TEMPLATE_ROOT}/plain.yaml"): template_yaml(
            "synth-plain", 1,
            "params:\n  - {name: token, env: SYNTH_TOKEN, secret: true, required: true}\n",
        ),
        format!("{TEMPLATE_ROOT}/default.yaml"): template_yaml(
            "synth-with-default", 1,
            "params:\n  - {name: token, env: SYNTH_TOKEN, secret: true, required: true, default_secret: synth_default}\n",
        ),
    }));
    for name in ["synth-plain", "synth-with-default"] {
        fixture.seed_server(&json!({
            "name": name, "project_id": "<global>", "transport": "stdio",
            "command": "synthetic-command", "env": {"SYNTH_TOKEN": plaintext},
        }));
    }
    let mut before = fixture.rows();
    let result = fixture.sync(&Value::Null);
    assert_eq!(
        result["adoption_skipped"],
        json!({"synth-plain": "expand", "synth-with-default": "env"})
    );
    assert!(!result.to_string().contains(plaintext));
    let mut rows = fixture.rows();
    // Template publication changes the fixture's display IDs, never the instance IDs.
    for states in [&mut before, &mut rows] {
        for row in states["mcp_servers"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("id");
        }
    }
    assert_eq!(rows["mcp_servers"], before["mcp_servers"]);
}

#[test]
fn mcp_template_refresh_leaves_failed_instance_unchanged_and_refreshes_sibling() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template(
        "synth-invalid",
        "gobby",
        true,
        json!({
            "params": [{"name": "p", "env": "P", "required": true}],
        }),
    );
    fixture.seed_template("synth-valid", "gobby", true, json!({}));
    for name in ["synth-invalid", "synth-valid"] {
        fixture.seed_server(&json!({
            "name": name, "project_id": "<global>", "transport": "stdio",
            "command": "synthetic-prior-command", "template_id": format!("<template:{name}>"),
        }));
    }
    let failure_id: String = fixture
        .client
        .query_one(
            "SELECT id::text FROM mcp_servers WHERE name = 'synth-invalid'",
            &[],
        )
        .unwrap()
        .get(0);
    let before = fixture.rows();
    let result = fixture.refresh();
    let errors = result["errors"].as_object().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[&failure_id]["name"], "synth-invalid");
    assert_eq!(errors[&failure_id]["project_id"], GLOBAL_PROJECT_ID);
    assert!(
        errors[&failure_id]["error"]
            .as_str()
            .unwrap()
            .contains("Missing required parameter 'p'")
    );
    assert_eq!(result["refreshed"], 1);
    let rows = fixture.rows();
    assert_eq!(rows["mcp_servers"][0], before["mcp_servers"][0]);
    assert_eq!(rows["mcp_servers"][1]["command"], "synthetic-command");
}

#[test]
fn mcp_template_refresh_uses_saved_parameter_values() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-values", "gobby", true, json!({
        "params": [{"name": "mode", "env": "MODE", "choices": ["a", "b"], "env_values": {"a": "A1"}}],
    }));
    fixture.seed_server(&json!({
        "name": "synth-values", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-command", "template_id": "<template:synth-values>",
    }));
    let values = json!({"mode": "a"});
    fixture
        .client
        .execute(
            "UPDATE mcp_servers SET template_values = $1::text::jsonb WHERE name = 'synth-values'",
            &[&values.to_string()],
        )
        .unwrap();
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(rows["mcp_servers"][0]["env"], json!({"MODE": "A1"}));
    assert_eq!(rows["mcp_servers"][0]["template_values"], values);
}

#[test]
fn mcp_template_refresh_preserves_python_text_of_stored_non_string_parameters() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template(
        "synth-value-coercion",
        "gobby",
        true,
        json!({
            "params": [
                {"name": "count", "env": "COUNT"},
                {"name": "epsilon", "env": "EPSILON"},
                {"name": "options", "env": "OPTIONS"},
            ],
        }),
    );
    fixture.seed_server(&json!({
        "name": "synth-value-coercion", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-command", "template_id": "<template:synth-value-coercion>",
    }));
    fixture.client.execute(
        "UPDATE mcp_servers SET template_values = $1::text::jsonb WHERE name = 'synth-value-coercion'",
        &[&r#"{"count":18446744073709551616,"epsilon":0.0000001,"options":{"long":true,"x":[null,"\u2028"]}}"#],
    ).unwrap();
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(
        rows["mcp_servers"][0]["env"],
        json!({
            "COUNT": "18446744073709551616", "EPSILON": "1e-07",
            "OPTIONS": "{'long': True, 'x': [None, '\\u2028']}",
        })
    );
}

#[test]
fn mcp_template_refresh_matches_python_managed_secret_creation() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let literal = "synthetic-credential-fixture-value";
    fixture.seed_template(
        "synth-a",
        "gobby",
        true,
        json!({
            "env": {"SYNTH_API_KEY": literal},
        }),
    );
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
    }));
    let result = fixture.refresh();
    assert!(!result.to_string().contains(literal));
    assert_eq!(result, json!({"refreshed": 1, "errors": {}}));
    let (slot_name, description) = synthetic_managed_slot();
    let rows = fixture.rows();
    assert_eq!(
        rows["mcp_servers"][0]["env"],
        json!({"SYNTH_API_KEY": format!("$secret:{slot_name}")})
    );
    assert_eq!(rows["mcp_servers"][0]["command"], "synthetic-command");
    let stored_is_opaque: bool = fixture
        .client
        .query_one(
            "SELECT encrypted_value <> $4 AND length(encrypted_value) > 0 FROM secrets
             WHERE name = $1 AND description = $2 AND project_id = $3::text::uuid
             AND category = 'mcp_server'",
            &[&slot_name, &description, &GLOBAL_PROJECT_ID, &literal],
        )
        .unwrap()
        .get(0);
    assert!(stored_is_opaque);
    let round_trip = fixture
        .runtime
        .block_on(fixture.store.secret(&slot_name))
        .unwrap();
    assert!(
        round_trip.as_deref() == Some(literal),
        "the store must return the managed slot's synthetic material"
    );
}

/// Every secret row and key material row, with digests standing in for stored payloads.
fn secret_state(fixture: &mut Fixture) -> Vec<String> {
    fixture
        .client
        .query(
            "SELECT concat_ws(' ', name, project_id::text, category, description, md5(encrypted_value))
             FROM secrets
             UNION ALL SELECT concat_ws(' ', id, md5(wrapped_dek)) FROM secret_key_material
             ORDER BY 1",
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
fn mcp_template_refresh_refuses_stale_authority_without_writes() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let literal = "synthetic-credential-fixture-value";
    let (slot_name, _, _) = seed_managed_slot(&mut fixture);
    fixture.seed_template(
        "synth-a",
        "gobby",
        true,
        json!({"env": {"SYNTH_OTHER_KEY": literal}}),
    );
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
        "env": {"SYNTH_API_KEY": format!("$secret:{slot_name}")},
    }));
    let before = (fixture.rows(), secret_state(&mut fixture));
    fixture.pool.revoke_fence();
    let report = fixture.refresh_report();
    let scan_error = report
        .scan_error
        .expect("a refresh under invalidated authority must refuse");
    assert!(!scan_error.contains(literal));
    assert_eq!(report.refreshed, 0);
    assert!(report.errors.is_empty());
    assert_eq!((fixture.rows(), secret_state(&mut fixture)), before);
}

#[test]
fn mcp_template_refresh_manages_project_scoped_secrets_and_refreshes_sibling() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let literal = "synthetic-credential-fixture-value";
    let (slot_name, description) = managed_slot_in(PROJECT_ID);
    fixture.provision_secret_key();
    fixture
        .client
        .execute(
            "INSERT INTO secrets (id, name, encrypted_value, category, description, project_id)
             VALUES (gen_random_uuid(), $1, 'opaque-fixture', 'mcp_server', $2, $3::text::uuid)",
            &[&slot_name, &description, &PROJECT_ID],
        )
        .unwrap();
    fixture.seed_template("synth-a", "gobby", true, json!({}));
    fixture.seed_template(
        "synth-b",
        "gobby",
        true,
        json!({"env": {"SYNTH_API_KEY": literal}}),
    );
    fixture.seed_template("synth-c", "gobby", true, json!({}));
    for (name, scope, env) in [
        (
            "synth-a",
            "<project>",
            json!({"SYNTH_API_KEY": format!("$secret:{slot_name}")}),
        ),
        ("synth-b", "<project>", json!({})),
        ("synth-c", "<global>", json!({})),
    ] {
        fixture.seed_server(&json!({
            "name": name, "project_id": scope, "transport": "stdio",
            "command": "synthetic-prior-command", "env": env,
        }));
    }
    // Project instances of the global templates: the seed helper resolves only same-scope ones.
    fixture
        .client
        .execute(
            "UPDATE mcp_servers s SET template_id = t.id FROM mcp_server_templates t
             WHERE t.name = s.name",
            &[],
        )
        .unwrap();
    let result = fixture.refresh();
    assert!(!result.to_string().contains(literal));
    assert_eq!(result, json!({"refreshed": 3, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(rows["mcp_servers"][0]["env"], json!({}));
    let reference = rows["mcp_servers"][1]["env"]["SYNTH_API_KEY"]
        .as_str()
        .unwrap()
        .to_owned();
    let created = reference
        .strip_prefix("$secret:")
        .filter(|slot| slot.starts_with("mcp_synth_b_env_synth_api_key_"))
        .expect("a managed reference");
    for row in rows["mcp_servers"].as_array().unwrap() {
        assert_eq!(row["command"], "synthetic-command");
    }
    // Each managed write lands in the instance's own project scope and none in the global one.
    let scopes: Vec<(String, String)> = fixture
        .client
        .query(
            "SELECT name, project_id::text FROM secrets WHERE name IN ($1, $2) ORDER BY name",
            &[&slot_name, &created],
        )
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(scopes, [(created.to_owned(), PROJECT_ID.to_owned())]);
}

/// A secret row under the synthetic global creation slot's name that another owner marked.
fn seed_foreign_slot(fixture: &mut Fixture) -> String {
    let (slot_name, _) = synthetic_managed_slot();
    fixture.provision_secret_key();
    fixture
        .client
        .execute(
            "INSERT INTO secrets (id, name, encrypted_value, category, description, project_id)
             VALUES (gen_random_uuid(), $1, 'opaque-foreign-fixture', 'general',
                     'synthetic foreign owner', $2::text::uuid)",
            &[&slot_name, &GLOBAL_PROJECT_ID],
        )
        .unwrap();
    slot_name
}

#[test]
fn mcp_template_refresh_refuses_a_foreign_slot_without_writes() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let literal = "synthetic-credential-fixture-value";
    seed_foreign_slot(&mut fixture);
    fixture.seed_template(
        "synth-a",
        "gobby",
        true,
        json!({"env": {"SYNTH_API_KEY": literal}}),
    );
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
    }));
    let before = (fixture.rows(), secret_state(&mut fixture));
    let result = fixture.refresh();
    assert!(!result.to_string().contains(literal));
    assert_eq!(result["refreshed"], 0);
    let errors = result["errors"].as_object().unwrap();
    assert_eq!(errors.len(), 1);
    let error = errors.values().next().unwrap();
    assert_eq!(error["name"], "synth-a");
    assert_eq!(
        error["error"],
        "MCP template refresh found another owner's managed secret slot for env"
    );
    assert_eq!((fixture.rows(), secret_state(&mut fixture)), before);
}

#[test]
fn mcp_template_refresh_keeps_a_foreign_slot_it_no_longer_references() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let slot_name = seed_foreign_slot(&mut fixture);
    fixture.seed_template("synth-a", "gobby", true, json!({}));
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
        "env": {"SYNTH_API_KEY": format!("$secret:{slot_name}")},
    }));
    let secrets = secret_state(&mut fixture);
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    assert_eq!(fixture.rows()["mcp_servers"][0]["env"], json!({}));
    assert_eq!(secret_state(&mut fixture), secrets);
}

#[test]
fn mcp_template_refresh_matches_python_managed_secret_cleanup() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let (slot_name, _, secret_id) = seed_managed_slot(&mut fixture);
    fixture.seed_template("synth-a", "gobby", true, json!({}));
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
        "env": {"SYNTH_API_KEY": format!("$secret:{slot_name}")},
    }));
    let result = fixture.refresh();
    assert!(!result.to_string().contains(slot_name.as_str()));
    assert_eq!(result, json!({"refreshed": 1, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(rows["mcp_servers"][0]["env"], json!({}));
    assert_eq!(rows["mcp_servers"][0]["command"], "synthetic-command");
    let remaining = fixture
        .client
        .query_opt(
            "SELECT id FROM secrets WHERE id = $1::text::uuid",
            &[&secret_id],
        )
        .unwrap();
    assert!(remaining.is_none());
}

fn synthetic_managed_slot() -> (String, String) {
    managed_slot_in(GLOBAL_PROJECT_ID)
}

fn managed_slot_in(scope: &str) -> (String, String) {
    // Recreate the isolated Python probe's synthetic slot from public fixture fields.
    let identity = ["database", scope, "synth-a", "env", "synth_api_key"].join("\0");
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(identity.as_bytes()) {
        write!(digest, "{byte:02x}").unwrap();
    }
    let slot_name = format!("mcp_synth_a_env_synth_api_key_{}", &digest[..16]);
    let description = format!("Gobby-managed MCP secret:{digest}");
    (slot_name, description)
}

fn seed_managed_slot(fixture: &mut Fixture) -> (String, String, String) {
    let (slot_name, description) = synthetic_managed_slot();
    let secret_id: String = fixture
        .client
        .query_one(
            "INSERT INTO secrets (id, name, encrypted_value, category, description, project_id)
         VALUES (gen_random_uuid(), $1, 'opaque-fixture', 'mcp_server', $2, $3::text::uuid)
         RETURNING id::text",
            &[&slot_name, &description, &GLOBAL_PROJECT_ID],
        )
        .unwrap()
        .get(0);
    (slot_name, description, secret_id)
}

#[test]
fn mcp_template_refresh_keeps_managed_slot_used_only_in_another_project() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let (slot_name, description, secret_id) = seed_managed_slot(&mut fixture);
    fixture.seed_template("synth-a", "gobby", true, json!({}));
    fixture.seed_server(&json!({
        "name": "synth-a", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-a>",
        "env": {"SYNTH_API_KEY": format!("$secret:{slot_name}")},
    }));
    fixture.seed_server(&json!({
        "name": "synth-other-project", "project_id": "<project>", "transport": "stdio",
        "command": "synthetic-command",
        "headers": {"X-Synth": format!("scheme $secret:{}", slot_name.to_ascii_uppercase())},
    }));
    let before = fixture.rows();
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(rows["mcp_servers"][0]["env"], json!({}));
    assert_eq!(rows["mcp_servers"][0]["command"], "synthetic-command");
    assert_eq!(rows["mcp_servers"][1], before["mcp_servers"][1]);
    let current_secret_id: String = fixture
        .client
        .query_one(
            "SELECT id::text FROM secrets WHERE name = $1 AND description = $2
         AND project_id = $3::text::uuid AND category = 'mcp_server'",
            &[&slot_name, &description, &GLOBAL_PROJECT_ID],
        )
        .unwrap()
        .get(0);
    assert_eq!(current_secret_id, secret_id);
}

#[test]
fn mcp_template_refresh_protects_changed_credential_headers_and_refreshes_sibling() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let bearer = ["Bearer", "synthetic-form-only"].join(" ");
    let keyed = "synthetic-header-test-value";
    for (name, key, literal) in [
        ("synth-form", "X-Synth", bearer.as_str()),
        ("synth-key", "Authorization", keyed),
        ("synth-unchanged", "Authorization", keyed),
    ] {
        fixture.seed_template(name, "gobby", true, json!({"headers": {key: literal}}));
        let headers = if name == "synth-unchanged" {
            json!({key: literal})
        } else {
            json!({})
        };
        fixture.seed_server(&json!({
            "name": name, "project_id": "<global>", "transport": "stdio",
            "command": "synthetic-prior-command", "template_id": format!("<template:{name}>"),
            "args": [], "env": {}, "headers": headers,
        }));
    }
    // Python's `\s` also matches U+001F, so this form is a credential there too.
    let separated = ["Bearer", "synthetic-form-only"].join("\u{1f}");
    fixture
        .client
        .execute(
            "UPDATE mcp_server_templates
             SET definition = jsonb_set(definition, '{headers,X-Synth-Sep}', to_jsonb($1::text))
             WHERE name = 'synth-form'",
            &[&separated],
        )
        .unwrap();
    let result = fixture.refresh();
    for literal in [bearer.as_str(), keyed, separated.as_str()] {
        assert!(!result.to_string().contains(literal));
    }
    assert_eq!(result, json!({"refreshed": 3, "errors": {}}));
    let rows = fixture.rows();
    for (index, key, prefix) in [
        (0, "X-Synth", "$secret:mcp_synth_form_headers_x_synth_"),
        (
            0,
            "X-Synth-Sep",
            "$secret:mcp_synth_form_headers_x_synth_sep_",
        ),
        (
            1,
            "Authorization",
            "$secret:mcp_synth_key_headers_authorization_",
        ),
    ] {
        assert!(
            rows["mcp_servers"][index]["headers"][key]
                .as_str()
                .unwrap()
                .starts_with(prefix)
        );
    }
    assert_eq!(
        rows["mcp_servers"][2]["headers"],
        json!({"Authorization": keyed})
    );
    for row in rows["mcp_servers"].as_array().unwrap() {
        assert_eq!(row["command"], "synthetic-command");
    }
}

#[test]
fn mcp_template_refresh_expands_conditional_arguments_and_reports_parameter_failures() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let template = json!({
        "args": ["base"],
        "params": [
            {"name": "mode", "env": "MODE", "choices": ["local", "remote"]},
            {"name": "region", "arg_flag": "--region"},
        ],
        "require_one_of": [["mode", "region"]],
        "require_when": [{"param": "mode", "equals": "remote", "requires": ["region"]}],
    });
    for (name, values) in [
        ("synth-choices", json!({"mode": "unknown"})),
        ("synth-one-of", json!({})),
        ("synth-success", json!({"mode": "remote", "region": "west"})),
        ("synth-when", json!({"mode": "remote"})),
    ] {
        fixture.seed_template(name, "gobby", true, template.clone());
        fixture.seed_server(&json!({
            "name": name, "project_id": "<global>", "transport": "stdio",
            "command": "synthetic-prior-command", "template_id": format!("<template:{name}>"),
            "template_values": values,
        }));
    }
    let before = fixture.rows();
    let result = fixture.refresh();
    assert_eq!(result["refreshed"], 1);
    let errors = result["errors"].as_object().unwrap();
    assert_eq!(errors.len(), 3);
    for (name, diagnosis) in [
        (
            "synth-choices",
            "Parameter 'mode' must be one of: local, remote",
        ),
        ("synth-one-of", "One of mode, region is required"),
        ("synth-when", "Parameter 'region' is required when mode"),
    ] {
        assert!(
            errors.values().any(|error| error["name"] == name
                && error["error"].as_str().unwrap().contains(diagnosis))
        );
    }
    let rows = fixture.rows();
    for index in [0, 1, 3] {
        assert_eq!(rows["mcp_servers"][index], before["mcp_servers"][index]);
    }
    assert_eq!(
        rows["mcp_servers"][2]["args"],
        json!(["base", "--region", "west"])
    );
    assert_eq!(rows["mcp_servers"][2]["env"], json!({"MODE": "remote"}));
}

#[test]
fn mcp_template_refresh_retains_required_and_omits_optional_missing_references() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    fixture.seed_template("synth-missing", "gobby", true, json!({
        "params": [
            {"name": "required_ref", "env": "REQUIRED_REF", "secret": true, "required": true, "default_secret": "SYNTH_REQUIRED"},
            {"name": "optional_ref", "arg_flag": "--optional-ref", "secret": true, "default_secret": "SYNTH_OPTIONAL"},
        ],
    }));
    fixture.seed_server(&json!({
        "name": "synth-missing", "project_id": "<global>", "transport": "stdio",
        "command": "synthetic-prior-command", "template_id": "<template:synth-missing>",
    }));
    assert_eq!(fixture.refresh(), json!({"refreshed": 1, "errors": {}}));
    let rows = fixture.rows();
    assert_eq!(
        rows["mcp_servers"][0]["env"],
        json!({"REQUIRED_REF": "$secret:synth_required"})
    );
    assert_eq!(rows["mcp_servers"][0]["args"], json!([]));
}
