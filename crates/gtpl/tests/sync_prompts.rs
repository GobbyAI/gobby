use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gobby_assets::BUNDLED;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::prompt_loader::{PromptError, list_prompt_names, load_prompt};
use gobby_templates::sync::prompts::{PromptFile, sync_bundled_prompts};
use gobby_templates::sync::startup::sync_no_worker_startup_content;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

mod common;

const CATALOG: &str = include_str!("../../../tests/contracts/catalog/catalog_tpl/sync.json");
const ORACLE: &str = include_str!("fixtures/prompt_oracle.json");
const PROJECT: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a2";
const NOTICE: &str = "synth/notice";
type Tree = BTreeMap<String, String>;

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
        .expect("start an isolated migrated prompt database"),
    )
}

struct Fixture {
    client: Client,
    pool: Pool,
    runtime: Runtime,
    root: TempDir,
}

impl Fixture {
    fn new(db: &RunDatabase) -> Self {
        let mut client = connect_readwrite_without_grant(db.url()).unwrap();
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'prompt fixture project')",
                &[&PROJECT],
            )
            .unwrap();
        let pool = Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-prompt-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        Self {
            client,
            pool,
            runtime,
            root: TempDir::new().unwrap(),
        }
    }

    fn sync(&self, tree: &Tree) -> Value {
        let paths: Vec<_> = tree
            .keys()
            .map(|path| self.root.path().join(path))
            .collect();
        let files: Vec<_> = tree
            .iter()
            .zip(&paths)
            .map(|((path, contents), source_path)| PromptFile {
                relative_path: Path::new(path.strip_prefix("shared/").unwrap()),
                source_path,
                contents: Ok(contents),
            })
            .collect();
        self.sync_files(&files)
    }

    fn sync_files(&self, files: &[PromptFile<'_>]) -> Value {
        let report = self
            .runtime
            .block_on(sync_bundled_prompts(&self.pool, files));
        let errors: Vec<_> = report
            .errors
            .iter()
            .map(|error| self.normalize_path(error))
            .collect();
        json!({"success": true, "synced": report.synced, "updated": report.updated,
            "skipped": report.skipped, "orphaned": report.orphaned, "errors": errors})
    }

    fn normalize_path(&self, value: &str) -> String {
        value
            .replace(self.root.path().to_str().unwrap(), "<tree>")
            .replace('\\', "/")
    }

    fn rows(&mut self) -> Vec<Value> {
        self.client
            .query(
                "SELECT to_jsonb(p)::text FROM prompts p ORDER BY name, scope",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| serde_json::from_str(row.get(0)).unwrap())
            .collect()
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn write_tree(tree: &mut Tree, edits: &Value) {
    for (path, contents) in edits.as_object().unwrap() {
        if contents.is_null() {
            tree.remove(path);
        } else {
            tree.insert(path.clone(), text(contents).to_owned());
        }
    }
}

fn normalize_row(fixture: &Fixture, mut row: Value, index: usize) -> Value {
    let fields = row.as_object_mut().unwrap();
    fields.remove("created_at");
    fields.remove("updated_at");
    row["id"] = format!("<id:{}>", index + 1).into();
    row["source_path"] = fixture.normalize_path(text(&row["source_path"])).into();
    row
}

#[test]
fn prompt_sync_matches_python_catalog() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let catalog: Value = serde_json::from_str(CATALOG).unwrap();
    let cases: Vec<_> = catalog["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| text(&case["id"]).starts_with("sync_prompts_"))
        .collect();
    assert_eq!(cases.len(), 5);
    let mut results = Vec::new();
    for case in cases {
        fixture.client.execute("DELETE FROM prompts", &[]).unwrap();
        let mut tree = Tree::new();
        write_tree(&mut tree, &case["kwargs"]["tree"]);
        let oracle = &case["expect"]["result"];
        for (index, step) in case["kwargs"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            if let Some(files) = step.get("files") {
                write_tree(&mut tree, files);
                continue;
            }
            assert_eq!(step["run"], "prompts");
            let before = fixture.rows();
            let actual = fixture.sync(&tree);
            let expected = &oracle["steps"][index]["result"];
            results.push((text(&case["id"]), index, actual, expected.clone()));
            let after = fixture.rows();
            if expected["skipped"] == 1 && expected["updated"] == 0 && before.len() == 1 {
                assert_eq!(before, after, "unchanged prompt rows and timestamps");
            }
            for old in &before {
                if let Some(new) = after.iter().find(|row| row["name"] == old["name"]) {
                    assert_eq!(old["id"], new["id"], "stable prompt row identity");
                }
            }
        }
        let actual: Vec<_> = fixture
            .rows()
            .into_iter()
            .enumerate()
            .map(|(index, row)| normalize_row(&fixture, row, index))
            .collect();
        let mut expected = oracle["rows"]["prompts"].clone();
        for row in expected.as_array_mut().unwrap() {
            if let Some(encoded) = row["variables"].as_str() {
                row["variables"] = serde_json::from_str(encoded).unwrap();
            }
        }
        results.push((text(&case["id"]), usize::MAX, actual.into(), expected));
    }
    let differences: Vec<_> = results
        .into_iter()
        .filter(|(_, _, actual, expected)| actual != expected)
        .collect();
    assert_eq!(differences, Vec::new(), "Python catalog reports and rows");
}

#[test]
fn prompt_sync_matches_python_frontmatter_and_rendering() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let mut tree = Tree::new();
    write_tree(&mut tree, &oracle["tree"]);
    assert_eq!(fixture.sync(&tree)["synced"], 4);
    let prompt = fixture
        .runtime
        .block_on(load_prompt(&fixture.pool, NOTICE, None))
        .unwrap();
    assert_eq!(prompt.variables.as_ref().unwrap(), &oracle["variables"]);
    assert_eq!(prompt.scope, "bundled");
    assert_eq!(prompt.description, "notice metadata");
    assert_eq!(prompt.version, "2.3");
    assert_eq!(
        fixture.normalize_path(prompt.source_path.as_deref().unwrap()),
        "<tree>/shared/prompts/synth/notice.md"
    );
    let rows = fixture.rows();
    assert_eq!(
        rows.iter().find(|row| row["name"] == NOTICE).unwrap()["id"],
        oracle["id"]
    );
    assert_eq!(
        prompt.render(&Map::new(), true, None),
        Err(PromptError::RendererUnavailable)
    );

    // This callback checks the renderer seam. RULE-1B must replay the recorded
    // Python results with its actual sandbox and filter at activation.
    for (given, output, message) in [
        (Map::new(), "default_render", Value::from("default")),
        (
            oracle["context"].as_object().unwrap().clone(),
            "context_render",
            oracle["context"]["message"].clone(),
        ),
    ] {
        let renderer = |body: &str, values: &Map<String, Value>| {
            assert_eq!(body, "{{ message|untrusted }} / {{ optional is none }}");
            assert_eq!(
                values,
                json!({"message": message, "optional": null})
                    .as_object()
                    .unwrap()
            );
            Ok(text(&oracle[output]).to_owned())
        };
        assert_eq!(
            prompt.render(&given, true, Some(&renderer)).unwrap(),
            text(&oracle[output])
        );
    }
    for (name, context, output) in [
        ("synth/undefined", Map::new(), "undefined"),
        (
            "synth/immutable",
            json!({"items": []}).as_object().unwrap().clone(),
            "immutable",
        ),
    ] {
        let invalid = fixture
            .runtime
            .block_on(load_prompt(&fixture.pool, name, None))
            .unwrap();
        let renderer = |_: &str, _: &Map<String, Value>| Err(text(&oracle[output]).to_owned());
        assert_eq!(
            invalid.render(&context, true, Some(&renderer)),
            Err(PromptError::Rendering(text(&oracle[output]).to_owned()))
        );
    }
}

#[test]
fn prompt_lookup_and_cleanup_match_python_scope_and_validation() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let mut tree = Tree::new();
    write_tree(&mut tree, &oracle["tree"]);
    assert_eq!(fixture.sync(&tree)["synced"], 4);
    fixture
        .client
        .execute(
            "INSERT INTO prompts (id, name, content, scope, project_id)
         VALUES (gen_random_uuid(), $1, 'global', 'global', NULL),
                (gen_random_uuid(), $1, 'project', 'project', $2::text::uuid)",
            &[&NOTICE, &PROJECT],
        )
        .unwrap();
    let resolved = |project| {
        fixture
            .runtime
            .block_on(load_prompt(&fixture.pool, NOTICE, project))
            .unwrap()
    };
    assert_eq!(resolved(None).content, oracle["global_render"]);
    assert_eq!(resolved(Some(PROJECT)).content, oracle["project_render"]);
    fixture
        .client
        .execute(
            "UPDATE prompts SET enabled = false WHERE scope = 'project'",
            &[],
        )
        .unwrap();
    assert_eq!(
        resolved(Some(PROJECT)).content,
        oracle["disabled_project_render"]
    );
    fixture
        .client
        .execute(
            "UPDATE prompts SET enabled = false WHERE scope = 'global'",
            &[],
        )
        .unwrap();
    assert_eq!(resolved(Some(PROJECT)).scope, "bundled");
    let names = fixture
        .runtime
        .block_on(list_prompt_names(&fixture.pool, None, Some("synth%")))
        .unwrap();
    assert_eq!(json!(names), oracle["category"]);
    assert_eq!(
        fixture
            .runtime
            .block_on(load_prompt(&fixture.pool, "synth/missing", None))
            .unwrap_err(),
        PromptError::NotFound("synth/missing".to_owned())
    );
    assert_eq!(oracle["missing"], false);
    tree.remove("shared/prompts/synth/undefined.md");
    tree.insert(
        "shared/prompts/synth/bad.md".to_owned(),
        "---\nrequired_variables: null\n---\ninvalid\n".to_owned(),
    );
    let before = fixture.rows();
    assert_eq!(fixture.sync(&tree), oracle["invalid_source_report"]);
    assert_eq!(
        fixture.rows(),
        before,
        "invalid inventory keeps bundled and custom rows"
    );
    assert_eq!(oracle["invalid_source_kept_orphan"], true);
    tree.remove("shared/prompts/synth/bad.md");
    assert_eq!(fixture.sync(&Tree::new())["orphaned"], 4);
    let rows = fixture.rows();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row["scope"] == "global" || row["scope"] == "project")
    );
}

#[test]
fn prompt_frontmatter_refuses_ambiguous_keys_and_preserves_body_fallback() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let policy = &oracle["frontmatter_policy"];
    assert_eq!(policy["duplicate"]["metadata"]["description"], "second");
    assert_eq!(
        policy["non_string"]["metadata"]["variables"]["1"],
        "numeric name"
    );
    let path = "shared/prompts/synth/ambiguity.md";
    assert_eq!(
        fixture.sync(&Tree::from([(path.to_owned(), "previous".to_owned())]))["synced"],
        1
    );
    let before = fixture.rows();
    for (name, reason) in [
        ("duplicate", "duplicate mapping key in prompt frontmatter"),
        (
            "non_string",
            "prompt frontmatter mapping keys must be strings",
        ),
    ] {
        let source = text(&policy[name]["source"]).to_owned();
        let ambiguous = Tree::from([("shared/prompts/synth/new.md".to_owned(), source)]);
        let error = format!("Failed to sync prompt '<tree>/shared/prompts/synth/new.md': {reason}");
        assert_eq!(
            fixture.sync(&ambiguous),
            json!({"success": true, "synced": 0, "updated": 0, "skipped": 0, "orphaned": 0, "errors": [error]})
        );
        assert_eq!(
            fixture.rows(),
            before,
            "{name} keeps the previous row intact"
        );
    }
    for name in ["malformed", "unterminated"] {
        let source = text(&policy[name]["source"]).to_owned();
        let malformed = Tree::from([(path.to_owned(), source)]);
        assert_eq!(fixture.sync(&malformed)["updated"], 1);
        assert_eq!(fixture.rows()[0]["content"], policy[name]["body"]);
        assert_eq!(fixture.rows()[0]["description"], "");
    }
}

#[test]
fn prompt_frontmatter_refuses_native_only_yaml_limits() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let previous = "shared/prompts/synth/previous.md";
    assert_eq!(
        fixture.sync(&Tree::from([(previous.to_owned(), "previous".to_owned())]))["synced"],
        1
    );
    let before = fixture.rows();
    let path = "shared/prompts/synth/new.md";
    for (frontmatter, reason) in [
        (
            "version: 18446744073709551616",
            "YAML integer outside native range",
        ),
        ("limit: .inf", "non-finite YAML number"),
        ("limit: .nan", "non-finite YAML number"),
        ("description: ! 5", "unsupported YAML tag !!"),
        ("description: !!null ''", "unsupported YAML null scalar"),
    ] {
        let source = format!("---\n{frontmatter}\n---\nbody");
        let report = fixture.sync(&Tree::from([(path.to_owned(), source)]));
        let error =
            format!("Failed to sync prompt '<tree>/{path}': {reason} in prompt frontmatter");
        assert_eq!(report["errors"], json!([error]), "{frontmatter}");
        assert_eq!(report["synced"], 0, "{frontmatter}");
        assert_eq!(report["orphaned"], 0, "{frontmatter}");
        assert_eq!(fixture.rows(), before, "{frontmatter}");
    }

    let local_tag = "---\ndescription: !local 5\n---\nbody";
    let report = fixture.sync(&Tree::from([(previous.to_owned(), local_tag.to_owned())]));
    assert_eq!(report["errors"], json!([]));
    assert_eq!(report["updated"], 1);
    assert_eq!(fixture.rows()[0]["content"], local_tag);
}

#[test]
fn explicit_prompt_scalar_errors_preserve_previous_inventory() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let previous = "shared/prompts/synth/previous.md";
    assert_eq!(
        fixture.sync(&Tree::from([(previous.to_owned(), "previous".to_owned())]))["synced"],
        1
    );
    let before = fixture.rows();
    let mut malformed = Tree::new();
    let mut errors = Vec::new();
    for (name, metadata, kind) in [
        ("bool", "version: !!bool abc", "boolean"),
        ("bool_legacy", "version: !!bool yes", "boolean"),
        ("float", "version: !!float abc", "float"),
        ("float_legacy", "version: !!float 1:20", "float"),
        ("int", "version: !!int abc", "integer"),
        ("int_empty", "version: !!int ''", "integer"),
        ("int_fraction", "version: !!int 1.5", "integer"),
        ("int_key", "!!int abc: 1", "integer"),
        ("int_legacy", "version: !!int 1:20", "integer"),
        ("int_root", "!!int abc", "integer"),
        ("int_root_location", "!!int 'abc at line 3'", "integer"),
        ("mixed", "version: !!int abc\nb: [", "integer"),
    ] {
        let path = format!("shared/prompts/synth/{name}.md");
        errors.push(format!(
            "Failed to sync prompt '<tree>/{path}': invalid YAML {kind} scalar in prompt frontmatter"
        ));
        malformed.insert(path, format!("---\n{metadata}\n---\nbody"));
    }
    assert_eq!(
        fixture.sync(&malformed),
        json!({"success": true, "synced": 0, "updated": 0, "skipped": 0, "orphaned": 0, "errors": errors})
    );
    assert_eq!(fixture.rows(), before);
}

#[test]
fn explicit_prompt_scalars_keep_supported_conversion() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    for (frontmatter, version) in [
        ("version: !!bool 'TRUE'", "True"),
        ("version: !!int '12'", "12"),
        ("version: !!float '1.5'", "1.5"),
        ("version: !!float 1", "1.0"),
    ] {
        let report = fixture.sync(&Tree::from([(
            "shared/prompts/synth/scalar.md".to_owned(),
            format!("---\n{frontmatter}\n---\nbody"),
        )]));
        assert_eq!(report["errors"], json!([]), "{frontmatter}");
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["version"], version, "{frontmatter}");
        assert_eq!(rows[0]["content"], "body", "{frontmatter}");
    }
}

#[test]
fn no_worker_embedded_prompts_use_daemon_home_provenance() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let home = fixture.root.path().join("daemon home");
    let expected: BTreeMap<_, _> = BUNDLED
        .under("prompts")
        .filter_map(|(key, _)| {
            let name = key.strip_prefix("prompts/")?.strip_suffix(".md")?;
            let path = home.join("embedded").join("shared").join(key);
            Some((name.to_owned(), path))
        })
        .collect();
    assert!(!expected.is_empty());
    let issues = fixture.runtime.block_on(sync_no_worker_startup_content(
        &fixture.pool,
        fixture.pool.capture_fence(),
        &home,
    ));
    let actual: BTreeMap<_, _> = fixture
        .rows()
        .into_iter()
        .filter(|row| row["scope"] == "bundled")
        .map(|row| {
            (
                text(&row["name"]).to_owned(),
                Path::new(text(&row["source_path"])).to_path_buf(),
            )
        })
        .collect();
    assert_eq!(
        actual, expected,
        "embedded prompts publish absolute provenance under the daemon home"
    );
    assert!(
        !home.exists(),
        "embedded provenance requires no on-disk source"
    );
    assert!(!issues.iter().any(|issue| issue.kind == "prompts"));
}

const STARTUP_TABLES: &[&str] = &[
    "prompts",
    "pipeline_definitions",
    "session_variable_defaults",
    "detection_manifests",
    "mcp_server_templates",
];

fn registry_rows(client: &mut Client, table: &str) -> Vec<String> {
    client
        .query(
            &format!("SELECT to_jsonb(entry)::text FROM {table} AS entry ORDER BY 1"),
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
fn no_worker_embedded_content_leaves_rows_and_revisions_unchanged_on_repeat() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let home = fixture.root.path().join("daemon home");
    let publish = || {
        fixture.runtime.block_on(sync_no_worker_startup_content(
            &fixture.pool,
            fixture.pool.capture_fence(),
            &home,
        ))
    };
    let issues = publish();
    assert!(issues.is_empty(), "{issues:?}");
    let first: Vec<_> = STARTUP_TABLES
        .iter()
        .map(|table| {
            let rows = registry_rows(&mut fixture.client, table);
            assert!(!rows.is_empty(), "first publication leaves {table} empty");
            rows
        })
        .collect();
    let revisions = registry_rows(&mut fixture.client, "definition_revisions");

    let issues = publish();
    assert!(issues.is_empty(), "{issues:?}");
    for (table, before) in STARTUP_TABLES.iter().zip(first) {
        assert_eq!(registry_rows(&mut fixture.client, table), before, "{table}");
    }
    assert_eq!(
        registry_rows(&mut fixture.client, "definition_revisions"),
        revisions
    );
}

#[test]
fn no_worker_embedded_content_continues_after_a_kind_fails() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    fixture
        .client
        .batch_execute(
            "ALTER TABLE prompts ADD CONSTRAINT reject_bundled_prompt CHECK (scope <> 'bundled')",
        )
        .unwrap();
    let home = fixture.root.path().join("daemon home");
    let issues = fixture.runtime.block_on(sync_no_worker_startup_content(
        &fixture.pool,
        fixture.pool.capture_fence(),
        &home,
    ));
    assert!(
        issues.iter().any(|issue| issue.kind == "prompts"),
        "{issues:?}"
    );
    assert!(
        issues.iter().all(|issue| issue.kind == "prompts"),
        "{issues:?}"
    );
    assert!(registry_rows(&mut fixture.client, "prompts").is_empty());
    for table in &STARTUP_TABLES[1..] {
        assert!(
            !registry_rows(&mut fixture.client, table).is_empty(),
            "{table} must publish after the prompt kind fails"
        );
    }
}

#[test]
fn bundled_prompt_frontmatter_uses_supported_keys() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let tree: Tree = BUNDLED
        .under("prompts")
        .filter(|(path, _)| path.ends_with(".md"))
        .map(|(path, bytes)| {
            (
                format!("shared/{path}"),
                std::str::from_utf8(bytes).unwrap().to_owned(),
            )
        })
        .collect();
    assert!(!tree.is_empty());
    let report = fixture.sync(&tree);
    assert_eq!(report["errors"], json!([]));
    assert_eq!(report["synced"], tree.len());
    for row in fixture.rows() {
        let path = fixture.normalize_path(text(&row["source_path"]));
        let source = &tree[path.strip_prefix("<tree>/").unwrap()];
        let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
        let mut lines = normalized.split_inclusive('\n');
        if lines.next().is_some_and(|line| line.trim() == "---")
            && lines.by_ref().any(|line| line.trim() == "---")
        {
            let body = lines.collect::<String>();
            assert_eq!(row["content"], body.trim(), "{path}");
        }
    }
}

#[test]
fn prompt_sync_keeps_python_defaults_and_id_collision_behavior() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let oracle: Value = serde_json::from_str(ORACLE).unwrap();
    let occupied = text(&oracle["id"]);
    fixture
        .client
        .execute(
            "INSERT INTO prompts (id, name, content, scope)
         VALUES ($1::text::uuid, 'synth/occupied', 'custom', 'global')",
            &[&occupied],
        )
        .unwrap();
    let tree = Tree::from([(
        "shared/prompts/synth/notice.md".to_owned(),
        "--- \r\nversion: null\r\nvariables: {bare: 5}\r\nrequired_variables: [needed]\r\n --- \r\n  line\r\nsecond  \r\n".to_owned(),
    )]);
    assert_eq!(fixture.sync(&tree)["synced"], 1);
    let prompt = fixture
        .runtime
        .block_on(load_prompt(&fixture.pool, NOTICE, None))
        .unwrap();
    assert_eq!(prompt.version, "None");
    assert_eq!(prompt.content, "line\nsecond");
    let renderer =
        |_: &str, context: &Map<String, Value>| Ok(Value::Object(context.clone()).to_string());
    let rendered = prompt.render(&Map::new(), true, Some(&renderer)).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"bare": 5, "needed": null})
    );
    let rows = fixture.rows();
    let bundled = rows.iter().find(|row| row["scope"] == "bundled").unwrap();
    assert_ne!(bundled["id"], occupied);
    assert_eq!(text(&bundled["id"]).as_bytes().get(14), Some(&b'4'));
    assert!(
        rows.iter()
            .any(|row| row["id"] == occupied && row["content"] == "custom")
    );
    assert_eq!(fixture.sync(&tree)["skipped"], 1);
    assert_eq!(fixture.rows(), rows);
}

#[test]
fn stale_fence_refuses_prompt_publication_and_orphan_cleanup() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let previous = Tree::from([(
        "shared/prompts/synth/previous.md".to_owned(),
        "previous".to_owned(),
    )]);
    assert_eq!(fixture.sync(&previous)["synced"], 1);
    let before = fixture.rows();
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let report = fixture.sync(&Tree::from([(
        "shared/prompts/synth/replacement.md".to_owned(),
        "replacement".to_owned(),
    )]));

    assert_eq!(fixture.rows(), before);
    assert!(!report["errors"].as_array().unwrap().is_empty());
}

#[test]
fn unreadable_prompt_preserves_previous_inventory() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let previous = Tree::from([(
        "shared/prompts/synth/previous.md".to_owned(),
        "previous".to_owned(),
    )]);
    assert_eq!(fixture.sync(&previous)["synced"], 1);
    let rows = fixture.rows();
    let path = fixture
        .root
        .path()
        .join("shared/prompts/synth/unreadable.md");
    let report = fixture.sync_files(&[PromptFile {
        relative_path: Path::new("prompts/synth/unreadable.md"),
        source_path: &path,
        contents: Err("Permission denied"),
    }]);
    assert_eq!(
        report,
        json!({"success": true, "synced": 0, "updated": 0, "skipped": 0, "orphaned": 0,
            "errors": ["Failed to sync prompt '<tree>/shared/prompts/synth/unreadable.md': Permission denied"]})
    );
    assert_eq!(fixture.rows(), rows);
}

#[test]
fn prompt_descriptions_keep_python_database_coercions() {
    let Some(db) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&db);
    let file = |name, description| {
        Tree::from([(
            format!("shared/prompts/synth/{name}.md"),
            format!("---\ndescription: {description}\n---\nbody"),
        )])
    };
    assert_eq!(fixture.sync(&file("coercion", "1.0"))["synced"], 1);
    assert_eq!(fixture.rows()[0]["description"], "1");
    assert_eq!(
        fixture.sync(&file("coercion", "[true, null, false]"))["updated"],
        1
    );
    assert_eq!(fixture.rows()[0]["description"], "{t,NULL,f}");
    assert_eq!(fixture.sync(&file("coercion", "null"))["updated"], 1);
    let before = fixture.rows();
    assert_eq!(before[0]["description"], "{t,NULL,f}");
    let mixed = fixture.sync(&file("coercion", "[1, text]"));
    assert_eq!(
        mixed["errors"],
        json!([
            "Failed to sync prompt '<tree>/shared/prompts/synth/coercion.md': cannot dump lists of mixed types; got: int, str"
        ])
    );
    let missing = fixture.sync(&file("new", "null"));
    assert_eq!(
        missing["errors"],
        json!([
            "Failed to sync prompt '<tree>/shared/prompts/synth/new.md': null value in column \"description\" of relation \"prompts\" violates not-null constraint"
        ])
    );
    assert_eq!(fixture.rows(), before);
}
