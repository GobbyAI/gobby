use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::sync::agents::{
    AgentFile, AgentSyncReport, sync_bundled_agents, sync_bundled_agents_with_extractor,
};
use gobby_templates::sync::startup::{StartupFiles, sync_startup_content};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use postgres::fallible_iterator::FallibleIterator;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

mod common;

const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1";
const AGENTS: &str = "agent_definitions";
const STEPS: &str = "agent_step_workflows";
const DOMAINS: [&str; 2] = ["agents", STEPS];
const ORACLE: &str = include_str!("fixtures/agent_sync_oracle.json");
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
        .expect("start an isolated migrated agent database"),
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
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'agent fixture project')",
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
                application_name: "gobby-gdaemon-agent-test".to_owned(),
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

    fn revisions(&mut self) -> [i64; 2] {
        DOMAINS.map(|domain| {
            self.client
                .query_opt(
                    "SELECT revision FROM definition_revisions WHERE domain = $1",
                    &[&domain],
                )
                .unwrap()
                .map_or(0, |row| row.get(0))
        })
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
                let mut body = args["definition_json"].clone();
                body["enabled"] = true.into();
                let project = args["project_id"].as_str().map(|label| {
                    assert_eq!(label, "<project>");
                    PROJECT_ID
                });
                txn.execute(
                    "INSERT INTO agent_definitions (id, project_id, name, definition_json, source, tags)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, $4, $5::text::jsonb)",
                    &[&project, &text(&args["name"]), &body.to_string(), &text(&args["source"]), &args["tags"].to_string()],
                ).unwrap();
            }
            "delete" => {
                assert_eq!(txn.execute(
                    "UPDATE agent_definitions SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
                     WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL",
                    &[&text(&call["row"])],
                ).unwrap(), 1);
            }
            method => panic!("unhandled agent fixture seed {method}"),
        }
        txn.execute(
            "INSERT INTO definition_revisions (domain, revision) VALUES ('agents', 1)
             ON CONFLICT (domain) DO UPDATE SET revision = definition_revisions.revision + 1",
            &[],
        )
        .unwrap();
        txn.commit().unwrap();
    }

    fn sync(&self, files: &BTreeMap<String, String>) -> Value {
        let inputs: Vec<_> = files
            .iter()
            .map(|(path, contents)| AgentFile {
                relative_path: Path::new(path.strip_prefix("shared/").unwrap()),
                contents: Ok(contents),
            })
            .collect();
        let report = self
            .runtime
            .block_on(sync_bundled_agents(&self.pool, &inputs));
        json!({
            "success": report.errors.is_empty(), "synced": report.synced,
            "updated": report.updated, "skipped": report.skipped, "shadowed": report.shadowed,
            "orphaned": report.orphaned, "errors": report.errors,
        })
    }

    fn rows(&mut self) -> Value {
        let parents = self.read_rows(
            "SELECT to_jsonb(a)::text FROM agent_definitions a ORDER BY name, project_id",
        );
        let children = self.read_rows(
            "SELECT to_jsonb(w)::text FROM agent_step_workflows w
             JOIN agent_definitions a ON a.id = w.agent_definition_id ORDER BY a.name, a.project_id",
        );
        json!({ (AGENTS): parents, (STEPS): children })
    }

    fn read_rows(&mut self, sql: &str) -> Vec<Value> {
        self.client
            .query(sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| serde_json::from_str(row.get(0)).unwrap())
            .collect()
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

fn normalize_rows(mut rows: Value, expected: &Value) -> Value {
    let mut labels = BTreeMap::new();
    for table in [AGENTS, STEPS] {
        let actual = rows[table].as_array_mut().unwrap();
        let expected = expected[table].as_array().unwrap();
        assert_eq!(actual.len(), expected.len(), "{table} row count");
        for (row, expected) in actual.iter_mut().zip(expected) {
            labels.insert(text(&row["id"]).to_owned(), expected["id"].clone());
            row["id"] = expected["id"].clone();
            if table == STEPS {
                row["agent_definition_id"] = labels[text(&row["agent_definition_id"])].clone();
            }
            if row["project_id"] == PROJECT_ID {
                row["project_id"] = "<project>".into();
            }
            let fields = row.as_object_mut().unwrap();
            fields.remove("created_at");
            fields.remove("updated_at");
        }
    }
    rows
}

fn decode_oracle_rows(mut rows: Value) -> Value {
    for table in [AGENTS, STEPS] {
        for row in rows[table].as_array_mut().unwrap() {
            for field in ["definition_json", "steps_json", "variables_json", "tags"] {
                if let Some(serialized) = row[field].as_str() {
                    row[field] = serde_json::from_str(serialized).unwrap();
                }
            }
        }
    }
    rows
}

fn assert_identity(before: &Value, after: &Value) {
    let parents = after[AGENTS].as_array().unwrap();
    for old in before[AGENTS].as_array().unwrap() {
        let new = parents
            .iter()
            .find(|row| row["name"] == old["name"] && row["project_id"] == old["project_id"])
            .unwrap();
        assert_eq!(new["id"], old["id"], "parent identity for {}", old["name"]);
    }
    let children = after[STEPS].as_array().unwrap();
    for old in before[STEPS].as_array().unwrap() {
        if let Some(new) = children
            .iter()
            .find(|row| row["agent_definition_id"] == old["agent_definition_id"])
        {
            assert_eq!(
                new["id"], old["id"],
                "child identity for {}",
                old["agent_definition_id"]
            );
        }
    }
}

fn replay(fixture: &mut Fixture, case: &Value, oracle: &Value) {
    fixture
        .client
        .batch_execute("DELETE FROM agent_step_workflows; DELETE FROM agent_definitions")
        .unwrap();
    let id = text(&case["id"]);
    let baseline = fixture.revisions();
    let mut previous_revisions = baseline;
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
            if id == "sync_agents_invalid_body" {
                let errors = report["errors"].as_array_mut().unwrap();
                assert_eq!(errors.len(), 1);
                assert!(text(&errors[0]).starts_with(
                    "Failed to sync agent definition '<tree>/shared/workflows/agents/bad.yaml':"
                ));
                errors[0] = "Failed to sync agent definition 'workflows/agents/bad.yaml': Invalid agent definition: timeout: Input should be a valid number, unable to parse string as a number; workflows: Field required".into();
            }
            assert_eq!(fixture.sync(&tree), report, "{id} report at step {index}");
        } else if let Some(files) = step.get("files") {
            write_tree(&mut tree, files);
        } else if let Some(call) = step.get("call") {
            fixture.seed(call);
        } else {
            panic!("unhandled agent fixture step {step}");
        }

        let revisions = fixture.revisions();
        let mut notifications = fixture.notifications();
        let mut expected_notifications = Vec::new();
        for (position, domain) in DOMAINS.into_iter().enumerate() {
            let wanted = oracle["revisions"][id][index][domain].as_i64().unwrap();
            assert_eq!(
                revisions[position] - baseline[position],
                wanted,
                "{id} {domain} revision at step {index}"
            );
            if ran {
                expected_notifications.extend(
                    ((previous_revisions[position] + 1)..=revisions[position])
                        .map(|revision| format!("{domain}:{revision}")),
                );
            }
        }
        notifications.sort_unstable();
        expected_notifications.sort_unstable();
        assert_eq!(
            notifications, expected_notifications,
            "{id} revision notifications at step {index}"
        );
        let rows = fixture.rows();
        if revisions == previous_revisions {
            assert_eq!(rows, previous_rows, "{id} unexpected write at step {index}");
        }
        assert_identity(&previous_rows, &rows);
        previous_rows = rows;
        previous_revisions = revisions;
    }
    let expected = decode_oracle_rows(expected["rows"].clone());
    assert_eq!(
        normalize_rows(previous_rows, &expected),
        expected,
        "{id} final parent and child rows"
    );
}

#[test]
fn agent_sync_matches_python_parent_and_step_rows_after_drift() {
    let Some(db) = isolated_database() else {
        return;
    };
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let catalog: Value = serde_json::from_str(CATALOG).unwrap();
    let case = catalog["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "sync_agents_step_workflow_changed")
        .unwrap();
    let mut fixture = Fixture::new(&db);
    replay(&mut fixture, case, &oracle);
    let rows = fixture.rows();
    assert_eq!(
        rows[STEPS][0]["steps_json"][0]["transitions"][0]["when"],
        "variables.get('done')"
    );
}

#[test]
fn agent_sync_matches_python_catalog() {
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
        .filter(|case| {
            text(&case["id"]).starts_with("sync_agents_")
                && case["id"] != "sync_agents_step_workflow_changed"
        })
        .collect();
    assert_eq!(cases.len(), 6);
    for case in cases {
        replay(&mut fixture, case, &oracle);
    }
}

#[test]
fn agent_sync_preserves_scope_shadows_and_manual_deletion() {
    let Some(db) = isolated_database() else {
        return;
    };
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let mut fixture = Fixture::new(&db);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 2);
    for case in cases {
        replay(&mut fixture, case, &oracle);
    }
}

fn synthetic_step_agent(name: &str) -> String {
    format!(
        r#"name: {name}
prompts: {{agent: synthetic prompt}}
workflows: {{rule_selectors: {{}}}}
step_workflow:
  steps:
    - name: begin
      transitions:
        - to: finish
          when: "variables.get('ready')"
    - name: finish
  exit_condition: "current_step == 'finish'"
"#
    )
}

#[test]
fn agent_sync_passes_parent_and_child_text_to_the_injected_extractor() {
    static SEEN_SOURCES: AtomicU8 = AtomicU8::new(0);
    const PARENT: u8 = 1;
    const CHILD: u8 = 2;
    let Some(db) = isolated_database() else {
        return;
    };
    let fixture = Fixture::new(&db);
    let source = synthetic_step_agent("synth-extractor");
    let files = [AgentFile {
        relative_path: Path::new("workflows/agents/synth-extractor.yaml"),
        contents: Ok(&source),
    }];
    let report = fixture.runtime.block_on(sync_bundled_agents_with_extractor(
        &fixture.pool,
        &files,
        |text| {
            match text {
                "synthetic prompt" => SEEN_SOURCES.fetch_or(PARENT, Ordering::Relaxed),
                "variables.get('ready')" => SEEN_SOURCES.fetch_or(CHILD, Ordering::Relaxed),
                _ => return Vec::new(),
            };
            Vec::new()
        },
    ));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.synced, 1);
    assert_eq!(
        SEEN_SOURCES.load(Ordering::Relaxed),
        PARENT | CHILD,
        "publication should supply both parent and child text to the injected extractor"
    );
}

fn assert_sync_name_guard(update: bool) -> Option<AgentSyncReport> {
    let db = isolated_database()?;
    let mut fixture = Fixture::new(&db);
    let name = "synthetic-tpl-ag-sync-name-guard";
    let path = format!("workflows/agents/{name}.yaml");
    if update {
        let initial = BTreeMap::from([(
            format!("shared/{path}"),
            format!(
                "name: {name}\nprompts: {{agent: initial prompt}}\nworkflows: {{rule_selectors: {{}}}}\n"
            ),
        )]);
        assert_eq!(fixture.sync(&initial)["synced"], 1, "seed the bundled row");
    }
    let before = fixture.revisions();
    let key = format!("agent_definitions:name:{name}");
    let report = {
        let mut holder = fixture.client.transaction().expect("begin guard holder");
        holder
            .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
            .expect("hold the Python definition-name guard");

        let contents = format!(
            "name: {name}\nprompts: {{agent: changed prompt}}\nworkflows: {{rule_selectors: {{}}}}\n"
        );
        let inputs = [AgentFile {
            relative_path: Path::new(&path),
            contents: Ok(&contents),
        }];
        let sync = sync_bundled_agents(&fixture.pool, &inputs);
        tokio::pin!(sync);
        let early = fixture.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let waiting = async {
                    let mut poll = tokio::time::interval(Duration::from_millis(20));
                    loop {
                        poll.tick().await;
                        let waiting: bool = fixture
                            .pool
                            .transaction(None, async |txn| {
                                let row = txn
                                    .query_one(
                                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
                           AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint
                           AND database = (SELECT oid FROM pg_database
                                            WHERE datname = current_database()))",
                                        &[&key],
                                    )
                                    .await?;
                                Ok::<_, gobby_core::postgres_pool::TransactionError>(row.get(0))
                            })
                            .await
                            .expect("read pg_locks");
                        if waiting {
                            break;
                        }
                    }
                };
                tokio::select! {
                    result = &mut sync => Some(result),
                    () = waiting => None,
                }
            })
            .await
        });
        holder.commit().expect("release the name guard");
        let operation = if update { "update" } else { "insert" };
        let early = early.expect("sync answers or waits for the name guard");
        if let Some(report) = &early {
            assert!(report.errors.is_empty(), "sync setup: {:?}", report.errors);
            assert_eq!(
                if update {
                    report.updated
                } else {
                    report.synced
                },
                1
            );
        }
        assert!(
            early.is_none(),
            "sync {operation} returned before the name guard was released"
        );
        fixture.runtime.block_on(sync)
    };
    assert!(report.errors.is_empty(), "sync: {:?}", report.errors);
    assert_eq!(fixture.revisions(), [before[0] + 1, before[1]]);
    Some(report)
}

#[test]
fn agent_sync_insert_waits_for_the_python_name_guard() {
    if let Some(report) = assert_sync_name_guard(false) {
        assert_eq!(report.synced, 1);
    }
}

#[test]
fn agent_sync_update_waits_for_the_python_name_guard() {
    if let Some(report) = assert_sync_name_guard(true) {
        assert_eq!(report.updated, 1);
    }
}

#[test]
fn stale_fence_refuses_agent_parent_child_publication_and_orphan_cleanup() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let tree = |name| {
        BTreeMap::from([(
            format!("shared/workflows/agents/{name}.yaml"),
            synthetic_step_agent(name),
        )])
    };
    let seeded = fixture.sync(&tree("synth-previous"));
    assert_eq!(seeded["synced"], 1, "agent seed failed: {seeded}");
    let before = (fixture.rows(), fixture.revisions());
    assert_eq!(before.0[STEPS].as_array().unwrap().len(), 1);
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&tree("synth-replacement"));

    assert_eq!((fixture.rows(), fixture.revisions()), before);
    assert!(!report["errors"].as_array().unwrap().is_empty());
}

#[test]
fn native_startup_leaves_agent_publication_and_retirement_dormant() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let previous = BTreeMap::from([(
        "shared/workflows/agents/synth-previous.yaml".to_owned(),
        synthetic_step_agent("synth-previous"),
    )]);
    let seeded = fixture.sync(&previous);
    assert_eq!(seeded["synced"], 1, "agent seed failed: {seeded}");
    let initial = (fixture.rows(), fixture.revisions());
    let replacement = synthetic_step_agent("synth-new");
    let new_agents = [AgentFile {
        relative_path: Path::new("workflows/agents/synth-new.yaml"),
        contents: Ok(&replacement),
    }];

    for agents in [None, Some(&[][..]), Some(new_agents.as_slice())] {
        fixture.runtime.block_on(sync_startup_content(
            &fixture.pool,
            StartupFiles {
                agents,
                ..StartupFiles::default()
            },
        ));
        assert_eq!((fixture.rows(), fixture.revisions()), initial);
    }
}

#[test]
fn agent_sync_preserves_the_custom_tombstone_selected_for_restore() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let name = "synth-tombstone";
    let tree = BTreeMap::from([(
        format!("shared/workflows/agents/{name}.yaml"),
        format!(
            "name: {name}\ndescription: bundled\nprompts: {{agent: synthetic prompt}}\nworkflows: {{rule_selectors: {{}}}}\n"
        ),
    )]);
    assert_eq!(fixture.sync(&tree)["synced"], 1);
    assert_eq!(fixture.sync(&BTreeMap::new())["orphaned"], 1);
    fixture.seed(&json!({
        "method": "create",
        "kwargs": {
            "name": name, "source": "custom", "tags": [],
            "definition_json": {"name": name, "description": "custom body", "workflows": {}}
        }
    }));
    fixture.seed(&json!({"method": "delete", "row": name}));
    let rows = fixture.rows();
    let revisions = fixture.revisions();
    fixture.notifications();
    let report = fixture.sync(&tree);
    let error = "Bundled agent 'synth-tombstone' is shadowed by an unmanaged soft-deleted row (source=custom, project_id=None, tags=[]); bundled template changes will not sync. Rename or delete the row to restore sync management.";
    assert_eq!(
        report,
        json!({"success": false, "synced": 0, "updated": 0, "skipped": 1, "shadowed": 1,
            "orphaned": 0, "errors": [error]})
    );
    assert_eq!(fixture.rows(), rows);
    assert_eq!(fixture.revisions(), revisions);
    assert!(fixture.notifications().is_empty());
}

#[test]
fn agent_sync_checks_retired_terminal_backend_before_parent_drift() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let name = "synth-legacy";
    let path = format!("shared/workflows/agents/{name}.yaml");
    let body = format!(
        "name: {name}\nprompts: {{agent: synthetic prompt}}\nworkflows: {{rule_selectors: {{}}}}\n"
    );
    let tree = BTreeMap::from([(path, body.clone())]);
    let mut observations = Vec::new();
    for state in ["live", "deleted", "swept"] {
        fixture
            .client
            .execute("DELETE FROM agent_definitions", &[])
            .unwrap();
        let initial = BTreeMap::from([
            (format!("shared/workflows/agents/{name}.yaml"), body.clone()),
            (
                "shared/workflows/agents/other.yaml".to_owned(),
                body.replace(name, "synth-other"),
            ),
        ]);
        assert_eq!(fixture.sync(&initial)["synced"], 2);
        if state == "deleted" {
            fixture.seed(&json!({"method": "delete", "row": name}));
        } else if state == "swept" {
            let remaining = BTreeMap::from([(
                "shared/workflows/agents/other.yaml".to_owned(),
                body.replace(name, "synth-other"),
            )]);
            assert_eq!(fixture.sync(&remaining)["orphaned"], 1);
        }
        assert_eq!(fixture.client.execute(
            "UPDATE agent_definitions SET definition_json = definition_json || '{\"terminal_backend\":null}'::jsonb
             WHERE name = $1",
            &[&name],
        ).unwrap(), 1);
        let before = fixture.rows();
        let revisions = fixture.revisions();
        fixture.notifications();
        let report = fixture.sync(&tree);
        let after = fixture.rows();
        if state == "swept" {
            assert_eq!(report["updated"], 1);
            assert_eq!(report["orphaned"], 1);
            assert_eq!(after[AGENTS][0]["id"], before[AGENTS][0]["id"]);
            assert!(after[AGENTS][0]["deleted_at"].is_null());
            assert!(
                after[AGENTS][0]["definition_json"]
                    .get("terminal_backend")
                    .is_none()
            );
        } else {
            observations.push((
                state,
                report,
                after == before,
                fixture.revisions() == revisions,
                fixture.notifications().is_empty(),
            ));
        }
    }
    let error = "Failed to sync agent definition 'workflows/agents/synth-legacy.yaml': terminal_backend is not accepted: terminal backends are not selectable; remove it from the agent definition";
    let refused = json!({"success": false, "synced": 0, "updated": 0, "skipped": 0,
        "shadowed": 0, "orphaned": 0, "errors": [error]});
    assert_eq!(
        observations,
        [
            ("live", refused.clone(), true, true, true),
            ("deleted", refused, true, true, true),
        ]
    );
}
