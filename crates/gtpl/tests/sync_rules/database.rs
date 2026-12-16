use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::sync::rules::{
    DispositionReport, RuleFile, RuleScan, migrate_rule_delivery_dispositions, sync_bundled_rules,
    sync_bundled_rules_with_extractor,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use postgres::fallible_iterator::FallibleIterator;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use super::{python_oracle, text};

const RULE_ROOT: &str = "shared/workflows/rules";
const PROJECT_ID: &str = "16d1bebc-13e3-4b41-9b39-8758c38da5b2";
const APPLICATION: &str = "gobby-gdaemon-rule-test";
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const INVALID_WHEN: &str = "sync_rules_invalid_when_siblings_written";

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
        .expect("start an isolated migrated rule database"),
    )
}

struct Fixture<'a> {
    url: &'a str,
    client: Client,
    pool: Pool,
    runtime: Runtime,
}

impl<'a> Fixture<'a> {
    fn new(db: &'a RunDatabase) -> Self {
        let url = db.url();
        let mut client = connect_readwrite_without_grant(url).unwrap();
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'rule fixture project')",
                &[&PROJECT_ID],
            )
            .unwrap();
        client
            .batch_execute("LISTEN gobby_definition_revisions")
            .unwrap();
        let pool = Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: APPLICATION.to_owned(),
                acquire_timeout: ACQUIRE_TIMEOUT,
            },
        )
        .unwrap();
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        Self {
            url,
            client,
            pool,
            runtime,
        }
    }

    fn revision(&mut self) -> i64 {
        self.client
            .query_one(
                "SELECT COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'rules'), 0)",
                &[],
            )
            .unwrap()
            .get(0)
    }

    fn rule_notifications(&mut self) -> Vec<String> {
        self.client
            .notifications()
            .iter()
            .map(|notice| Ok(notice.payload().to_owned()))
            .collect()
            .unwrap()
    }

    fn apply_seed(&mut self, call: &Value) {
        let mut txn = self.client.transaction().unwrap();
        match text(&call["method"]) {
            "create" => {
                let args = &call["kwargs"];
                txn.execute(
                    "INSERT INTO rule_definitions (id, name, definition_json, source, tags)
                     VALUES (gen_random_uuid(), $1, $2::text::jsonb, $3, $4::text::jsonb)",
                    &[
                        &text(&call["args"][0]),
                        &args["definition_json"].to_string(),
                        &text(&args["source"]),
                        &args["tags"].to_string(),
                    ],
                )
                .unwrap();
            }
            "delete" => {
                txn.execute(
                    "UPDATE rule_definitions SET deleted_at = now(), updated_at = now() WHERE name = $1",
                    &[&text(&call["row"])],
                )
                .unwrap();
            }
            "toggle_enabled" => {
                txn.execute(
                    "UPDATE rule_definitions SET enabled = NOT enabled, enabled_pinned = true,
                         updated_at = now() WHERE name = $1",
                    &[&text(&call["row"])],
                )
                .unwrap();
            }
            other => panic!("unhandled rule fixture setup {other}"),
        }
        txn.execute(
            "INSERT INTO definition_revisions (domain, revision) VALUES ('rules', 1)
             ON CONFLICT (domain) DO UPDATE SET revision = definition_revisions.revision + 1",
            &[],
        )
        .unwrap();
        txn.commit().unwrap();
    }

    fn sync(&self, files: &BTreeMap<String, String>, kwargs: &Value) -> Value {
        let tag = kwargs["tag"].as_str().unwrap_or("gobby");
        let project_id = kwargs["project_id"].as_str().map(|_| PROJECT_ID);
        let project_root = kwargs["project_root"].as_str().map(relative_root);
        let roots: Vec<_> = match &kwargs["rules_path"] {
            Value::Array(paths) => paths.iter().map(|path| relative_root(text(path))).collect(),
            Value::String(path) => vec![relative_root(path)],
            _ => vec![Path::new(RULE_ROOT)],
        };
        let files: Vec<_> = roots
            .iter()
            .flat_map(|root| {
                files.iter().filter_map(move |(path, contents)| {
                    let relative_path = Path::new(path).strip_prefix(root).ok()?;
                    Some(RuleFile {
                        relative_path,
                        text: contents,
                        project_id: project_id
                            .filter(|_| project_root.is_none_or(|wanted| wanted == *root)),
                    })
                })
            })
            .collect();
        let report = self.runtime.block_on(sync_bundled_rules(
            &self.pool,
            RuleScan {
                files: &files,
                tag,
                project_id,
                authoritative: tag == "gobby" || kwargs["rules_path"].is_array(),
            },
        ));
        json!({
            "success": report.errors.is_empty(),
            "synced": report.synced,
            "updated": report.updated,
            "skipped": report.skipped,
            "orphaned": report.orphaned,
            "disposition_updated": report.disposition_updated,
            "errors": report.errors,
            "warnings": report.warnings,
        })
    }

    fn disposition(&mut self, patch: &Value) -> Value {
        let report = match patch["mode"].as_str() {
            Some("sql_after_call") => self.concurrent_edit(text(&patch["params"][0])),
            Some("fail_from_call") => self.fail_second_write(text(&patch["error"])),
            None => self
                .runtime
                .block_on(migrate_rule_delivery_dispositions(&self.pool)),
            other => panic!("unhandled sweep fixture patch {other:?}"),
        };
        json!({
            "success": report.errors.is_empty(),
            "updated": report.updated,
            "skipped": report.skipped,
            "errors": report.errors,
        })
    }

    fn fail_second_write(&mut self, message: &str) -> DispositionReport {
        assert_eq!(message, "injected write failure");
        self.client.batch_execute(
            "CREATE FUNCTION test_refuse_second_rule() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF NEW.name = 'synth-once-second' THEN RAISE EXCEPTION 'injected write failure'; END IF;
                    RETURN NEW;
                END $$;
             CREATE TRIGGER test_refuse_second_rule BEFORE UPDATE ON rule_definitions
                 FOR EACH ROW EXECUTE FUNCTION test_refuse_second_rule();",
        ).unwrap();
        let report = self
            .runtime
            .block_on(migrate_rule_delivery_dispositions(&self.pool));
        self.client.batch_execute(
            "DROP TRIGGER test_refuse_second_rule ON rule_definitions; DROP FUNCTION test_refuse_second_rule()",
        ).unwrap();
        report
    }

    fn concurrent_edit(&mut self, target: &str) -> DispositionReport {
        let mut writer = connect_readwrite_without_grant(self.url).unwrap();
        let mut edit = writer.transaction().unwrap();
        edit.execute(
            "UPDATE rule_definitions SET description = 'edited concurrently',
                 updated_at = updated_at + interval '1 second' WHERE name = $1",
            &[&target],
        )
        .unwrap();

        let pool = &self.pool;
        let runtime = &self.runtime;
        thread::scope(|scope| {
            let worker = scope.spawn(|| runtime.block_on(migrate_rule_delivery_dispositions(pool)));
            let until = Instant::now() + ACQUIRE_TIMEOUT;
            let wait_for_lock = || -> Result<bool, postgres::Error> {
                while !worker.is_finished() && Instant::now() < until {
                    let blocked = self
                        .client
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND application_name = $1
                         AND cardinality(pg_blocking_pids(pid)) > 0)",
                            &[&APPLICATION],
                        )?
                        .get(0);
                    if blocked {
                        return Ok(true);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(false)
            };
            let mut wait_for_lock = wait_for_lock;
            let blocked = wait_for_lock();
            // Release the row lock before joining even if the observation fails.
            let committed = edit.commit();
            let report = worker.join();
            committed.expect("commit the concurrent edit");
            assert!(
                blocked.expect("observe the sweep waiting on PostgreSQL"),
                "sweep must recheck a row edited while its lock was pending"
            );
            report.unwrap()
        })
    }

    fn set_regex_cap(&mut self, value: &str) {
        self.client
            .execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&"workflow.definition_regex_max_length", &value],
            )
            .unwrap();
    }

    fn rule_ids(&mut self) -> Vec<(String, String)> {
        self.client
            .query(
                "SELECT name, id::text FROM rule_definitions ORDER BY name, project_id NULLS FIRST",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    fn rows(&mut self) -> Vec<Value> {
        self.client
            .query(
                "SELECT (to_jsonb(r) - 'created_at' - 'updated_at')::text
             FROM rule_definitions AS r ORDER BY name, project_id NULLS FIRST",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| {
                let raw: String = row.get(0);
                let mut value: Value = serde_json::from_str(&raw).unwrap();
                let record = value.as_object_mut().unwrap();
                assert!(record.remove("id").unwrap().is_string());
                if !record["deleted_at"].is_null() {
                    record.insert("deleted_at".to_owned(), json!("<ts>"));
                }
                if !record["project_id"].is_null() {
                    assert_eq!(record["project_id"], PROJECT_ID);
                    record.insert("project_id".to_owned(), json!("<project>"));
                }
                value
            })
            .collect()
    }
}

fn relative_root(root: &str) -> &Path {
    Path::new(root.strip_prefix("<tree>/").unwrap())
}

fn write_tree(tree: &mut BTreeMap<String, String>, values: &Value) {
    for (path, entry) in values.as_object().unwrap() {
        if let Some(contents) = entry.as_str() {
            tree.insert(path.clone(), contents.to_owned());
        } else {
            assert!(entry.is_null());
            tree.remove(path);
        }
    }
}

fn compare_reports(id: &str, mut actual: Value, mut expected: Value) {
    if actual.get("warnings").is_some() && expected.get("warnings").is_none() {
        expected["warnings"] = json!([]);
    }
    // The source filename, rule, and rejected field are portable diagnostics.
    // The YAML and expression parsers supply their own location/detail suffixes.
    let diagnostic = match id {
        "sync_rules_duplicate_key_file_refused" => Some(("one.yaml", "duplicate")),
        INVALID_WHEN => Some(("synth-bad", "when")),
        _ => None,
    };
    if let Some((origin, reason)) = diagnostic
        && expected["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    {
        for report in [&mut actual, &mut expected] {
            let errors = report["errors"].as_array_mut().unwrap();
            assert_eq!(errors.len(), 1, "{id}: {errors:?}");
            let error = text(&errors[0]);
            assert!(
                error.contains(origin) && error.contains(reason),
                "{id}: {error}"
            );
            errors[0] = json!([origin, reason]);
        }
    }
    assert_eq!(actual, expected, "{id}");
}

fn expected_rows(case: &Value) -> Vec<Value> {
    case["expect"]["result"]["rows"]["rule_definitions"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(|mut row| {
            let fields = row.as_object_mut().unwrap();
            fields.remove("id").unwrap();
            for name in ["definition_json", "sources", "tags"] {
                if let Some(encoded) = fields[name].as_str() {
                    fields.insert(name.to_owned(), serde_json::from_str(encoded).unwrap());
                }
            }
            row
        })
        .collect()
}

fn cases() -> Vec<Value> {
    let oracle: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/catalog/catalog_tpl/sync.json"
    ))
    .unwrap();
    oracle["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| text(&case["id"]).starts_with("sync_rules_"))
        .cloned()
        .collect()
}

fn replay(fixture: &mut Fixture<'_>, case: &Value) -> Vec<Value> {
    fixture
        .client
        .execute("DELETE FROM rule_definitions", &[])
        .unwrap();
    let baseline = fixture.revision();
    let id = text(&case["id"]);
    let revisions = python_oracle();
    let kwargs = &case["kwargs"];
    let mut tree = BTreeMap::new();
    let mut original_ids = Vec::new();
    let mut previous_revision = baseline;
    write_tree(&mut tree, &kwargs["tree"]);
    for (index, step) in kwargs["steps"].as_array().unwrap().iter().enumerate() {
        let expected = &case["expect"]["result"]["steps"][index];
        if let Some(run) = step["run"].as_str() {
            let actual = match run {
                "rules" => fixture.sync(&tree, &step["kwargs"]),
                "migrate_dispositions" => fixture.disposition(&step["patch"]),
                other => panic!("unhandled rule replay step {other}"),
            };
            compare_reports(id, actual, expected["result"].clone());
        } else if let Some(call) = step.get("call") {
            fixture.apply_seed(call);
        } else if let Some(files) = step.get("files") {
            write_tree(&mut tree, files);
        } else {
            panic!("unhandled rule fixture step {step}");
        }

        let revision = fixture.revision();
        assert_eq!(
            revision - baseline,
            revisions["revisions"][id][index].as_i64().unwrap(),
            "{id} after step {index}",
        );
        let expected_notifications = if step.get("run").is_some() {
            ((previous_revision + 1)..=revision)
                .map(|revision| format!("rules:{revision}"))
                .collect()
        } else {
            Vec::new()
        };
        assert_eq!(
            fixture.rule_notifications(),
            expected_notifications,
            "{id} notifications after step {index}",
        );
        previous_revision = revision;

        if index == 0 {
            original_ids = fixture.rule_ids();
        }
    }
    if id == "sync_rules_soft_deleted_template_row_restored" {
        assert_eq!(fixture.rule_ids(), original_ids, "restore keeps the row ID");
    }
    if id == "sync_rules_soft_deleted_user_row_adopted" {
        assert_ne!(
            fixture.rule_ids(),
            original_ids,
            "adoption replaces the old row ID"
        );
    }
    fixture.rows()
}

#[test]
fn rule_sync_matches_python_digest_and_atomic_disposition_sweep() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let oracle: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/catalog/catalog_tpl/dryrun.json"
    ))
    .unwrap();
    let case = oracle["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "dryrun_rule_sync_placeholder_resolved")
        .unwrap();
    let tree = BTreeMap::from([(
        format!("{RULE_ROOT}/group/rule.yaml"),
        text(&case["kwargs"]["text"]).to_owned(),
    )]);
    let baseline = fixture.revision();
    let report = fixture.sync(&tree, &Value::Null);
    let expected_sync = &case["expect"]["result"]["sync"];
    for field in ["synced", "skipped", "errors", "warnings"] {
        assert_eq!(report[field], expected_sync[field], "{field}");
    }
    let rows = fixture.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["definition_json"],
        expected_sync["created"][0]["definition_json"]
    );
    let revision = fixture.revision();
    assert_eq!(revision - baseline, 1);
    assert_eq!(fixture.rule_notifications(), [format!("rules:{revision}")]);
    let recorded = cases();
    for id in [
        "sync_rules_delivery_disposition_migrated",
        "sync_rules_ambiguous_row_rolls_back",
        "sync_rules_partial_write_fails_rolls_back",
        "sync_rules_concurrent_edit_rolls_back",
    ] {
        let case = recorded.iter().find(|case| case["id"] == id).unwrap();
        assert_eq!(replay(&mut fixture, case), expected_rows(case), "{id}");
    }
}

#[test]
fn rule_sync_matches_python_publication_and_ownership() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    for case in cases().iter().filter(|case| {
        // RULE-1H owns the expression grammar check and this case's native red.
        case["id"] != INVALID_WHEN
            && case["kwargs"]["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|step| step["run"] != "migrate_dispositions")
    }) {
        assert_eq!(
            replay(&mut fixture, case),
            expected_rows(case),
            "{}",
            case["id"]
        );
    }
}

fn replay_case(id: &str) -> Option<(Vec<Value>, Vec<Value>)> {
    let db = isolated_database()?;
    let mut fixture = Fixture::new(&db);
    let recorded = cases();
    let case = recorded.iter().find(|case| case["id"] == id).unwrap();
    Some((replay(&mut fixture, case), expected_rows(case)))
}

#[test]
fn stale_fence_refuses_rule_publication_and_orphan_cleanup() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let tree = |name| {
        BTreeMap::from([(
            format!("{RULE_ROOT}/{name}.yaml"),
            format!(
                "rules:\n  {name}:\n    event: before_tool\n    effect: {{type: set_variable, variable: v, value: true}}\n"
            ),
        )])
    };
    assert_eq!(
        fixture.sync(&tree("synth-previous"), &Value::Null)["synced"],
        1
    );
    let before = (fixture.rows(), fixture.revision());
    crate::common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&tree("synth-replacement"), &Value::Null);

    assert_eq!((fixture.rows(), fixture.revision()), before);
    assert!(!report["errors"].as_array().unwrap().is_empty());
}

#[test]
fn rule_sync_checks_integer_range_at_publication() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let source = "rules:\n  synth-wide-priority:\n    event: turn_start\n    priority: 1099511627776\n    effect: {type: inject_context, template: synthetic}\n  synth-valid-priority:\n    event: turn_start\n    priority: '1_000'\n    effect: {type: inject_context, template: synthetic}\n";
    let files = BTreeMap::from([(format!("{RULE_ROOT}/priority.yaml"), source.to_owned())]);
    let report = fixture.sync(&files, &Value::Null);
    assert_eq!(report["synced"], 1);
    assert_eq!(
        report["errors"],
        json!([
            "Failed to sync rule 'synth-wide-priority' from priority.yaml: integer out of range"
        ])
    );
    let rows = fixture.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "synth-valid-priority");
    assert_eq!(rows[0]["priority"], 1000);
}

#[test]
fn rule_sync_passes_body_text_to_the_injected_extractor() {
    static SAW_RULE_TEXT: AtomicBool = AtomicBool::new(false);
    let Some(db) = isolated_database() else {
        return;
    };
    let fixture = Fixture::new(&db);
    let files = [RuleFile {
        relative_path: Path::new("extractor.yaml"),
        text: "rules:\n  synth-extractor:\n    event: before_tool\n    effect: {type: block, reason: synthetic extractor input}\n",
        project_id: None,
    }];
    let report = fixture.runtime.block_on(sync_bundled_rules_with_extractor(
        &fixture.pool,
        RuleScan {
            files: &files,
            tag: "gobby",
            project_id: None,
            authoritative: true,
        },
        |text| {
            if text == "synthetic extractor input" {
                SAW_RULE_TEXT.store(true, Ordering::Relaxed);
            }
            Vec::new()
        },
    ));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.synced, 1);
    assert!(
        SAW_RULE_TEXT.load(Ordering::Relaxed),
        "publication should pass the normalized rule body to the injected extractor"
    );
}

#[test]
fn rule_sync_enforces_the_configured_regex_code_point_cap() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let path = format!("{RULE_ROOT}/lengths.yaml");
    let seed = "rules:\n  synth-stale:\n    event: before_tool\n    effect: {type: block, reason: stale}\n  synth-update:\n    event: before_tool\n    effect: {type: block, reason: original}\n";
    assert_eq!(
        fixture.sync(
            &BTreeMap::from([(path.clone(), seed.to_owned())]),
            &Value::Null
        )["synced"],
        2
    );
    let before = fixture.rows();
    fixture.set_regex_cap("8");
    let source = format!(
        "rules:\n  synth-at-cap:\n    event: before_tool\n    effect: {{type: block, reason: exact, command_pattern: '{}'}}\n  synth-over-cap:\n    event: before_tool\n    effect: {{type: block, reason: new, command_pattern: '{}'}}\n  synth-update:\n    event: before_tool\n    effect: {{type: block, reason: changed, command_pattern: '{}'}}\n",
        "é".repeat(8),
        "é".repeat(9),
        "é".repeat(9)
    );
    let report = fixture.sync(&BTreeMap::from([(path, source)]), &Value::Null);
    assert_eq!(
        report["errors"],
        json!([
            "Failed to sync rule 'synth-over-cap' from lengths.yaml: Definition 'synth-over-cap' field 'effects[0].command_pattern': regex length 9 exceeds configured cap 8",
            "Failed to sync rule 'synth-update' from lengths.yaml: Definition 'synth-update' field 'effects[0].command_pattern': regex length 9 exceeds configured cap 8"
        ])
    );
    assert_eq!(report["synced"], 1);
    assert_eq!(report["updated"], 0);
    assert_eq!(report["orphaned"], 0);
    let rows = fixture.rows();
    assert_eq!(rows[0]["name"], "synth-at-cap");
    assert_eq!(rows[1..], before);
}

#[test]
fn rule_sync_enforces_the_regex_cap_in_nested_fields_and_lists() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    fixture.set_regex_cap("8");
    let source = r"rules:
  synth-negated-pattern:
    event: before_tool
    effect: {type: block, reason: denied, command_not_pattern: xxxxxxxxx}
  synth-second-effect:
    event: before_tool
    effects:
      - {type: set_variable, variable: v, value: 1}
      - {type: block, reason: denied, command_pattern: xxxxxxxxx}
  synth-tool-argument:
    event: before_tool
    effect:
      type: mcp_call
      server: fixture-server
      tool: fixture-tool
      arguments: {pattern: xxxxxxxxx}
  synth-variable-list:
    event: before_tool
    effect:
      type: set_variable
      variable: v
      value: {my_regex: [ok, xxxxxxxxx]}
  synth-variable-regex:
    event: before_tool
    effect:
      type: set_variable
      variable: v
      value: {regex: xxxxxxxxx}
";
    let fields = [
        ("synth-negated-pattern", "effects[0].command_not_pattern"),
        ("synth-second-effect", "effects[1].command_pattern"),
        ("synth-tool-argument", "effects[0].arguments.pattern"),
        ("synth-variable-list", "effects[0].value.my_regex[1]"),
        ("synth-variable-regex", "effects[0].value.regex"),
    ];
    let errors = fields.map(|(name, field)| {
        format!(
            "Failed to sync rule '{name}' from forms.yaml: Definition '{name}' field '{field}': regex length 9 exceeds configured cap 8"
        )
    });
    let files = BTreeMap::from([(format!("{RULE_ROOT}/forms.yaml"), source.to_owned())]);
    assert_eq!(fixture.sync(&files, &Value::Null)["errors"], json!(errors));
    assert!(fixture.rows().is_empty());
}

#[test]
fn rule_sync_reads_the_cap_only_for_rules_with_pattern_strings() {
    const INVALID_INTEGER: &str =
        "Invalid value for workflow.definition_regex_max_length: expected a positive integer";
    const CAP_EIGHT: &str = "Definition 'synth-pattern' field 'effects[0].command_pattern': regex length 9 exceeds configured cap 8";
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let too_many_digits = "1".repeat(4301);
    let quoted_too_many_digits = format!("\"{too_many_digits}\"");
    let cases = [
        ("zero", "0", INVALID_INTEGER),
        ("fractional", "8.5", INVALID_INTEGER),
        ("large-float", "9223372036854775808.0", INVALID_INTEGER),
        ("wrong-type", "\"abc\"", INVALID_INTEGER),
        (
            "broken-json",
            "[",
            "Invalid value for workflow.definition_regex_max_length: invalid JSON value",
        ),
        (
            "oversized-json-integer",
            too_many_digits.as_str(),
            "Invalid value for workflow.definition_regex_max_length: invalid JSON value",
        ),
        (
            "oversized-string",
            quoted_too_many_digits.as_str(),
            INVALID_INTEGER,
        ),
        ("int-string", "\"8\"", CAP_EIGHT),
        ("integral-float", "8.0", CAP_EIGHT),
        (
            "boolean",
            "true",
            "Definition 'synth-pattern' field 'effects[0].command_pattern': regex length 9 exceeds configured cap 1",
        ),
    ];
    for (description, cap, diagnostic) in cases {
        fixture.set_regex_cap(cap);
        let source = format!(
            "rules:\n  synth-pattern:\n    event: before_tool\n    effect: {{type: block, reason: r, command_pattern: xxxxxxxxx}}\n  synth-plain:\n    description: {description}\n    event: before_tool\n    effect: {{type: block, reason: r}}\n"
        );
        let report = fixture.sync(
            &BTreeMap::from([(format!("{RULE_ROOT}/config.yaml"), source)]),
            &Value::Null,
        );
        assert_eq!(
            report["errors"],
            json!([format!(
                "Failed to sync rule 'synth-pattern' from config.yaml: {diagnostic}"
            )]),
            "cap {cap:?}"
        );
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1, "cap {cap:?}");
        assert_eq!(rows[0]["name"], "synth-plain");
        assert_eq!(rows[0]["description"], description);
    }

    let widest_integer = "1".repeat(4300);
    let quoted_widest_integer = format!("\"{widest_integer}\"");
    let wide_caps = [&widest_integer, &quoted_widest_integer];
    for (index, cap) in wide_caps.into_iter().enumerate() {
        fixture.set_regex_cap(cap);
        let source = format!(
            "rules:\n  synth-wide-{index}:\n    event: before_tool\n    effect: {{type: block, reason: r, command_pattern: xxxxxxxxx}}\n"
        );
        let report = fixture.sync(
            &BTreeMap::from([(format!("{RULE_ROOT}/wide.yaml"), source)]),
            &Value::Null,
        );
        assert_eq!(report["errors"], json!([]), "cap {cap:?}");
        assert_eq!(report["synced"], 1, "cap {cap:?}");
    }
}

#[test]
fn rule_sync_reports_the_first_over_cap_field_in_file_order() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    fixture.set_regex_cap("8");
    let source = r"rules:
  synth-first:
    event: before_tool
    effect: {type: set_variable, variable: v, value: {z_regex: xxxxxxxxx, a_regex: xxxxxxxxxx}}
  synth-literal:
    event: before_tool
    effect: {type: set_variable, variable: v, value: {pattern: {regex: xxxxxxxxx}}}
";
    let report = fixture.sync(
        &BTreeMap::from([(format!("{RULE_ROOT}/order.yaml"), source.to_owned())]),
        &Value::Null,
    );
    assert_eq!(
        report["errors"],
        json!([
            "Failed to sync rule 'synth-first' from order.yaml: Definition 'synth-first' field 'effects[0].value.z_regex': regex length 9 exceeds configured cap 8"
        ])
    );
    assert_eq!(report["synced"], 1);
    assert_eq!(fixture.rows()[0]["name"], "synth-literal");
}

#[test]
fn rule_sync_applies_the_regex_cap_at_the_body_write_boundary() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let path = format!("{RULE_ROOT}/write-boundary.yaml");
    let managed = "rules:\n  synth-managed:\n    description: initial\n    event: before_tool\n    effect: {type: block, reason: r, command_pattern: xxxxxxxxx}\n";
    let tombstone = "  synth-tombstone:\n    event: before_tool\n    effect: {type: block, reason: r, command_pattern: xxxxxxxxx}\n";
    let sync = |fixture: &Fixture<'_>, source: String| {
        fixture.sync(&BTreeMap::from([(path.clone(), source)]), &Value::Null)
    };
    assert_eq!(sync(&fixture, format!("{managed}{tombstone}"))["synced"], 2);
    fixture
        .client
        .execute(
            "UPDATE rule_definitions SET source = 'custom', tags = '[]'::jsonb,
                 deleted_at = clock_timestamp() WHERE name = 'synth-tombstone'",
            &[],
        )
        .unwrap();
    fixture.set_regex_cap("8");
    let unchanged = sync(&fixture, managed.to_owned());
    assert_eq!(unchanged["errors"], json!([]));
    assert_eq!(unchanged["skipped"], 1);
    let managed = managed.replace("initial", "refreshed");
    let metadata = sync(&fixture, managed.clone());
    assert_eq!(metadata["errors"], json!([]));
    assert_eq!(metadata["updated"], 1);
    let before = fixture.rows();
    assert_eq!(before[0]["description"], "refreshed");
    let revision = fixture.revision();
    let source = format!("{managed}{tombstone}");
    let refused = sync(&fixture, source.clone());
    assert_eq!(
        refused["errors"],
        json!([
            "Failed to sync rule 'synth-tombstone' from write-boundary.yaml: Definition 'synth-tombstone' field 'effects[0].command_pattern': regex length 9 exceeds configured cap 8"
        ])
    );
    assert_eq!(fixture.rows(), before);
    assert_eq!(fixture.revision(), revision);

    fixture.set_regex_cap("9");
    let adopted = sync(&fixture, source);
    assert_eq!(adopted["errors"], json!([]));
    assert_eq!(adopted["synced"], 1);
    let after = fixture.rows();
    assert_eq!(after.len(), 2);
    assert_eq!(after[1]["source"], "installed");
    assert!(after[1]["deleted_at"].is_null());
}

#[test]
fn rule_sync_uses_the_default_regex_code_point_cap() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let source = format!(
        "rules:\n  synth-at-cap:\n    event: before_tool\n    effect: {{type: block, reason: exact, command_pattern: '{}'}}\n  synth-over-cap:\n    event: before_tool\n    effect: {{type: block, reason: over, command_pattern: '{}'}}\n",
        "é".repeat(2048),
        "é".repeat(2049)
    );
    let files = BTreeMap::from([(format!("{RULE_ROOT}/lengths.yaml"), source)]);
    let report = fixture.sync(&files, &Value::Null);
    assert_eq!(
        report["errors"],
        json!([
            "Failed to sync rule 'synth-over-cap' from lengths.yaml: Definition 'synth-over-cap' field 'effects[0].command_pattern': regex length 2049 exceeds configured cap 2048"
        ])
    );
    assert_eq!(report["synced"], 1);
    let rows = fixture.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "synth-at-cap");
}

#[test]
fn sweep_matches_python_rewrite_and_identical_rerun() {
    if let Some((actual, expected)) = replay_case("sync_rules_delivery_disposition_migrated") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn sweep_preserves_unrelated_legacy_payload_values() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let body = r#"{"event":"turn_start","when":"not variables.get('synth_wide')","effects":[
        {"type":"inject_context","template":"synthetic"},
        {"type":"set_variable","variable":"synth_wide","value":{
            "wide":184467440737095516160, "$serde_json::private::Number":"1.5"
        }}
    ]}"#;
    fixture
        .client
        .execute(
            "INSERT INTO rule_definitions (id, name, definition_json)
         VALUES (gen_random_uuid(), 'synth-wide', $1::text::jsonb)",
            &[&body],
        )
        .unwrap();
    let report = fixture.disposition(&Value::Null);
    assert_eq!(
        report,
        json!({"success":true,"updated":1,"skipped":0,"errors":[]})
    );
    let row = fixture
        .client
        .query_one(
            "SELECT definition_json #>> '{effects,1,value,wide}',
                definition_json #>> '{effects,1,value,$serde_json::private::Number}',
                definition_json #>> '{effects,1,delivery}'
         FROM rule_definitions WHERE name = 'synth-wide'",
            &[],
        )
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "184467440737095516160");
    assert_eq!(row.get::<_, &str>(1), "1.5");
    assert_eq!(row.get::<_, &str>(2), "on_receipt");
}

#[test]
fn sweep_matches_python_refusal_of_ambiguous_rows() {
    if let Some((actual, expected)) = replay_case("sync_rules_ambiguous_row_rolls_back") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn sweep_matches_python_rollback_after_a_write_failure() {
    if let Some((actual, expected)) = replay_case("sync_rules_partial_write_fails_rolls_back") {
        assert_eq!(actual, expected);
    }
}

#[test]
fn sweep_matches_python_rollback_after_a_concurrent_edit() {
    if let Some((actual, expected)) = replay_case("sync_rules_concurrent_edit_rolls_back") {
        assert_eq!(actual, expected);
    }
}
