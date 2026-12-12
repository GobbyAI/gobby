use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gobby_assets::BUNDLED;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::sync::detection::{
    DetectionFile, save_user_detection_manifest, sync_bundled_detection_manifests,
};
use gobby_templates::sync::prompts::{PromptFile, sync_bundled_prompts};
use gobby_templates::sync::startup::{StartupFiles, sync_startup_content};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

mod common;

const CATALOG: &str = include_str!("../../../tests/contracts/catalog/catalog_tpl/sync.json");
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
        .expect("start an isolated migrated detection manifest database"),
    )
}

struct Fixture {
    client: Client,
    pool: Pool,
    runtime: Runtime,
}

impl Fixture {
    fn new(database: &RunDatabase) -> Self {
        Self {
            client: connect_readwrite_without_grant(database.url()).unwrap(),
            pool: Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-detection-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap(),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
        }
    }

    fn sync(&self, tree: &Tree) -> Value {
        self.try_sync(tree).unwrap()
    }

    fn try_sync(&self, tree: &Tree) -> Result<Value, String> {
        let files: Vec<_> = tree
            .iter()
            .map(|(path, contents)| DetectionFile {
                relative_path: Path::new(path.strip_prefix("shared/").unwrap()),
                contents: Ok(contents),
            })
            .collect();
        self.sync_files(&files)
    }

    fn sync_files(&self, files: &[DetectionFile<'_>]) -> Result<Value, String> {
        let report = self
            .runtime
            .block_on(sync_bundled_detection_manifests(&self.pool, files))?;
        Ok(json!({
            "synced": report.synced, "updated": report.updated, "skipped": report.skipped,
            "errors": report.errors,
        }))
    }

    fn save_user(&self, contents: &str) -> Result<String, String> {
        self.runtime
            .block_on(save_user_detection_manifest(&self.pool, contents))
    }

    fn rows(&mut self) -> Vec<Value> {
        self.client
            .query(
                "SELECT (to_jsonb(m) - 'created_at' - 'updated_at')::text
                 FROM detection_manifests m ORDER BY provider_id",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| serde_json::from_str(row.get(0)).unwrap())
            .collect()
    }
}

#[test]
fn stale_fence_refuses_detection_publication_and_orphan_cleanup() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let previous = Tree::from([(
        "shared/detection/previous.toml".to_owned(),
        manifest("previous", "1"),
    )]);
    assert_eq!(fixture.sync(&previous)["synced"], 1);
    let before = fixture.rows();
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let result = fixture.try_sync(&Tree::from([(
        "shared/detection/replacement.toml".to_owned(),
        manifest("replacement", "1"),
    )]));

    assert_eq!(
        fixture.rows(),
        before,
        "both writers must refuse a stale epoch"
    );
    assert!(result.is_err(), "the publisher must report fence refusal");
}

#[test]
fn native_startup_distinguishes_missing_and_empty_content_directories() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let previous = Tree::from([(
        "shared/detection/previous.toml".to_owned(),
        manifest("previous", "1"),
    )]);
    assert_eq!(fixture.sync(&previous)["synced"], 1);
    fixture.save_user(&manifest("custom", "1")).unwrap();
    let prompt_source = std::env::temp_dir().join("prompts/startup-probe.md");
    let previous_prompt = PromptFile {
        relative_path: Path::new("prompts/startup-probe.md"),
        source_path: &prompt_source,
        contents: Ok("A synthetic prompt.\n"),
    };
    let report = fixture
        .runtime
        .block_on(sync_bundled_prompts(&fixture.pool, &[previous_prompt]));
    assert_eq!(report.synced, 1, "{:?}", report.errors);
    let prompt_count = |client: &mut Client| -> i64 {
        client
            .query_one("SELECT count(*) FROM prompts WHERE scope = 'bundled'", &[])
            .unwrap()
            .get(0)
    };
    let before = fixture.rows();

    fixture
        .runtime
        .block_on(sync_startup_content(&fixture.pool, StartupFiles::default()));
    assert_eq!(
        fixture.rows(),
        before,
        "missing directory must not prune detection"
    );
    assert_eq!(
        prompt_count(&mut fixture.client),
        1,
        "missing directory must not prune prompts"
    );

    fixture.runtime.block_on(sync_startup_content(
        &fixture.pool,
        StartupFiles {
            detection: Some(&[]),
            prompts: Some(&[]),
            ..StartupFiles::default()
        },
    ));
    let rows = fixture.rows();
    assert_eq!(
        (rows.len(), prompt_count(&mut fixture.client)),
        (1, 0),
        "complete empty scans prune bundled detection and prompt rows"
    );
    assert_eq!(rows[0]["provider_id"], "custom");
}

#[test]
fn native_startup_keeps_later_publications_after_a_kind_fails() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let prompt = PromptFile {
        relative_path: Path::new("prompts/startup-probe.md"),
        source_path: Path::new("prompts/startup-probe.md"),
        contents: Err("synthetic unreadable prompt"),
    };
    let body = manifest("startprobe", "1");
    let detection = DetectionFile {
        relative_path: Path::new("detection/startprobe.toml"),
        contents: Ok(&body),
    };

    fixture.runtime.block_on(sync_startup_content(
        &fixture.pool,
        StartupFiles {
            prompts: Some(&[prompt]),
            detection: Some(&[detection]),
            ..StartupFiles::default()
        },
    ));

    let rows = fixture.rows();
    assert_eq!(
        rows.len(),
        1,
        "prompt failure must not suppress detection publication"
    );
    assert_eq!(rows[0]["provider_id"], "startprobe");
}

#[test]
fn stale_fence_refuses_user_detection_save() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let before = fixture.rows();
    common::bind_stale_fence(&mut fixture.client, &fixture.pool);

    let result = fixture.save_user(&manifest("replacement", "1"));

    assert_eq!(
        fixture.rows(),
        before,
        "the stale writer must leave rows unchanged"
    );
    assert!(result.is_err(), "the user save must report fence refusal");
}

#[test]
fn detection_publisher_retains_rows_on_read_errors_and_normalizes_bundled_newlines() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let path = "shared/detection/synthetic.toml";
    let content = manifest("synthetic", "1");
    let crlf = content.replace('\n', "\r\n");
    assert_eq!(
        fixture.sync(&Tree::from([(path.to_owned(), crlf.clone())]))["synced"],
        1
    );
    let rows = fixture.rows();
    assert_eq!(rows[0]["content"], content);
    assert_eq!(
        fixture.sync(&Tree::from([(path.to_owned(), content)]))["skipped"],
        1
    );
    for error in [
        "invalid UTF-8 sequence of 1 bytes from index 0",
        "Permission denied",
    ] {
        let report = fixture
            .sync_files(&[DetectionFile {
                relative_path: Path::new("detection/synthetic.toml"),
                contents: Err(error),
            }])
            .unwrap();
        assert_eq!(
            report,
            json!({"synced": 0, "updated": 0, "skipped": 0,
            "errors": [format!("synthetic.toml: {error}")]})
        );
        assert_eq!(fixture.rows(), rows);
    }
    assert_eq!(fixture.save_user(&crlf).unwrap(), "synthetic");
    assert_eq!(fixture.rows()[0]["content"], crlf);
    assert_eq!(fixture.rows()[0]["source"], "user");
}

#[test]
fn detection_scan_rolls_back_all_rows_when_database_rejects_a_version() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let existing = Tree::from([(
        "shared/detection/previous.toml".to_owned(),
        manifest("previous", "1"),
    )]);
    assert_eq!(fixture.sync(&existing)["synced"], 1);
    let before = fixture.rows();
    let result = fixture.try_sync(&Tree::from([
        (
            "shared/detection/first.toml".to_owned(),
            manifest("first", "1"),
        ),
        (
            "shared/detection/last.toml".to_owned(),
            manifest("last", "١"),
        ),
    ]));
    assert!(
        result
            .unwrap_err()
            .contains("detection_manifests_version_check")
    );
    assert_eq!(fixture.rows(), before);
}

#[test]
fn detection_publisher_accepts_python_integer_coercions_without_compiling_patterns() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let mut tree = Tree::new();
    for (provider, engine, priority) in [
        ("synthfloat", "1.0", "5.0"),
        ("synthbool", "true", "true"),
        ("synthstring", "'1'", "'5'"),
        ("synthintegertext", "' 1.00 '", "'1_0'"),
    ] {
        let content = manifest(provider, "1")
            .replace("engine = 1", &format!("engine = {engine}"))
            .replace("priority = 5", &format!("priority = {priority}"))
            .replace("contains = ['ready']", "line_regex = ['(']");
        tree.insert(format!("shared/detection/{provider}.toml"), content);
    }
    assert_eq!(
        fixture.sync(&tree),
        json!({"synced": 4, "updated": 0, "skipped": 0, "errors": []})
    );
    for row in fixture.rows() {
        let provider = row["provider_id"].as_str().unwrap();
        assert_eq!(row["engine"], 1);
        assert_eq!(
            row["content"],
            tree[&format!("shared/detection/{provider}.toml")]
        );
    }
}

#[test]
fn detection_publication_matches_python_schema_and_dialect_refusals() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let base = manifest("synthetic", "1");
    let (_, first_rule) = base.split_once("[[rules]]").unwrap();
    for (source, cause) in [
        (
            base.replace("engine = 1", "engine = '1.'"),
            "engine: Input should be a valid integer",
        ),
        (
            base.replace("engine = 1", "engine = '+_1'"),
            "engine: Input should be a valid integer",
        ),
        (
            base.replace("priority = 5", "priority = '1_.0'"),
            "priority: Input should be a valid integer",
        ),
        (
            base.replace("priority = 5", "priority = '1._0'"),
            "priority: Input should be a valid integer",
        ),
        (
            base.replace("priority = 5", "priority = '1.0_0'"),
            "priority: Input should be a valid integer",
        ),
        (
            base.replace("engine = 1", "engine = 0"),
            "greater than or equal to 1",
        ),
        (
            base.replace("engine = 1", "engine = 07:32"),
            "TOML 1.1 time without seconds",
        ),
        (
            base.replace("engine = 1", "engine = 1979-05-27T07:32Z"),
            "TOML 1.1 time without seconds",
        ),
        (
            base.replace("engine = 1", "engine = 1979-05-27T07:32:60Z"),
            "TOML datetime leap second",
        ),
        (
            base.replace("engine = 1", "engine = 0000-01-01"),
            "TOML datetime year zero",
        ),
        (
            base.replace("engine = 1", "engine = 1979-05-27 07:32:00"),
            "expected integer",
        ),
        (
            base.replace("priority = 5", "priority = 10001"),
            "less than or equal to 10000",
        ),
        (
            base.replace("engine = 1", "engine = 1\nextra = true"),
            "extra",
        ),
        (
            base.replace("state = 'idle'", "state = 'blocked'"),
            "blocked rules require a reason",
        ),
        (
            format!("{base}[[rules]]{first_rule}"),
            "manifest rule ids must be unique",
        ),
        (
            base.replace("whole_recent", "bottom_non_empty_lines(201)"),
            "unsupported detection region",
        ),
        (
            base.replace("'ready'", "' '"),
            "match values must be non-empty strings",
        ),
        (
            base.replace("['ready']", r#"["r\x65ady"]"#),
            "TOML 1.1 string escape",
        ),
        (format!("\u{feff}{base}"), "TOML UTF-8 byte order mark"),
    ] {
        let error = fixture.save_user(&source).unwrap_err();
        assert!(error.contains(cause), "{source}\n{error}");
        let candidate = Tree::from([("shared/detection/synthetic.toml".to_owned(), source)]);
        let report = fixture.sync(&candidate);
        assert_eq!(report["synced"], 0);
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        let diagnostic = errors[0].as_str().unwrap();
        assert!(
            diagnostic.starts_with("synthetic.toml: ") && diagnostic.contains(cause),
            "{diagnostic}"
        );
        assert!(fixture.rows().is_empty());
    }
}

fn catalog_case(id: &str) -> Value {
    let catalog: Value = serde_json::from_str(CATALOG).unwrap();
    catalog["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
        .clone()
}

fn manifest(id: &str, version: &str) -> String {
    format!(
        "id = '{id}'\nversion = '{version}'\nengine = 1\n\n[[rules]]\n\
         id = 'synthetic'\nstate = 'idle'\npriority = 5\nregion = 'whole_recent'\n\
         contains = ['ready']\n"
    )
}

#[test]
fn bundled_detection_replays_python_publication_catalog() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let case = catalog_case("sync_detection_manifests_written");
    let mut tree: Tree = serde_json::from_value(case["kwargs"]["tree"].clone()).unwrap();
    let expected = &case["expect"]["result"];
    for (index, step) in case["kwargs"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        if let Some(edits) = step["files"].as_object() {
            for (path, contents) in edits {
                if let Some(contents) = contents.as_str() {
                    tree.insert(path.clone(), contents.to_owned());
                } else {
                    tree.remove(path);
                }
            }
        } else {
            assert_eq!(fixture.sync(&tree), expected["steps"][index]["result"]);
        }
    }
    assert_eq!(
        json!(fixture.rows()),
        expected["rows"]["detection_manifests"]
    );
}

#[test]
fn user_detection_replays_python_ownership_catalog() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let case = catalog_case("sync_detection_user_manifest_saved");
    let tree: Tree = serde_json::from_value(case["kwargs"]["tree"].clone()).unwrap();
    let expected = &case["expect"]["result"];
    let content = case["kwargs"]["steps"][0]["kwargs"]["content"]
        .as_str()
        .unwrap();
    assert_eq!(
        fixture.save_user(content).unwrap(),
        expected["steps"][0]["result"]
    );
    assert_eq!(fixture.sync(&tree), expected["steps"][1]["result"]);
    let rows = fixture.rows();
    assert_eq!(json!(&rows), expected["rows"]["detection_manifests"]);
    let shadowed = Tree::from([(
        "shared/detection/synthone.toml".to_owned(),
        manifest("synthone", "١"),
    )]);
    assert_eq!(
        fixture.sync(&shadowed),
        json!({
            "synced": 0, "updated": 0, "skipped": 1, "errors": [],
        })
    );
    assert_eq!(fixture.rows(), rows);
    assert_eq!(fixture.sync(&Tree::new())["errors"], json!([]));
    assert_eq!(fixture.rows(), rows);
}

#[test]
fn detection_scan_retains_invalid_present_stems_and_user_rows() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let kept = "shared/detection/kept.toml";
    let stale = "shared/detection/stale.toml";
    let first = Tree::from([
        (kept.to_owned(), manifest("kept", "1")),
        (stale.to_owned(), manifest("stale", "1")),
        (
            "shared/detection/custom.toml".to_owned(),
            manifest("custom", "1"),
        ),
    ]);
    assert_eq!(fixture.sync(&first)["synced"], 3);
    assert_eq!(
        fixture.save_user(&manifest("custom", "2")).unwrap(),
        "custom"
    );
    let before = fixture.rows();
    let next = Tree::from([
        (kept.to_owned(), manifest("other", "2")),
        (
            "shared/detection/nested/stale.toml".to_owned(),
            manifest("stale", "9"),
        ),
        (
            "shared/detection/stale.TOML".to_owned(),
            manifest("stale", "9"),
        ),
    ]);
    assert_eq!(
        fixture.sync(&next),
        json!({"synced": 0, "updated": 0, "skipped": 0, "errors": [
            "kept.toml: manifest id 'other' does not match filename 'kept.toml'"
        ]})
    );
    assert_eq!(fixture.rows(), before[..2]);
}

#[test]
fn detection_validation_refuses_invalid_candidates_in_file_order() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let valid = manifest("good", "1");
    let unsupported = manifest("engine", "1").replace("engine = 1", "engine = 2");
    let no_condition = manifest("rules", "1").replace("contains = ['ready']\n", "");
    let malformed = "id = [";
    let tree = Tree::from([
        (
            "shared/detection/engine.toml".to_owned(),
            unsupported.clone(),
        ),
        ("shared/detection/good.toml".to_owned(), valid.clone()),
        ("shared/detection/rules.toml".to_owned(), no_condition),
        (
            "shared/detection/syntax.toml".to_owned(),
            malformed.to_owned(),
        ),
    ]);
    let report = fixture.sync(&tree);
    assert_eq!(report["synced"], 1);
    assert_eq!(report["updated"], 0);
    assert_eq!(report["skipped"], 0);
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 3);
    for (error, (file, cause)) in errors.iter().zip([
        (
            "engine.toml",
            "manifest engine 2 is newer than supported engine 1",
        ),
        (
            "rules.toml",
            "a match clause requires contains or line_regex",
        ),
        ("syntax.toml", "TOML"),
    ]) {
        let diagnostic = error.as_str().unwrap();
        assert!(diagnostic.starts_with(file), "{diagnostic}");
        assert!(diagnostic.contains(cause), "{diagnostic}");
    }
    assert!(
        fixture
            .save_user(&unsupported)
            .unwrap_err()
            .contains("newer than supported engine")
    );
    assert_eq!(
        fixture.rows(),
        [json!({
            "provider_id": "good", "version": "1", "engine": 1, "content": valid, "source": "bundled",
        })]
    );
}

#[test]
fn authored_detection_manifests_publish_as_bundled() {
    let Some(database) = isolated_database() else {
        return;
    };
    let mut fixture = Fixture::new(&database);
    let tree: Tree = BUNDLED
        .under("detection")
        .filter(|(path, _)| path.ends_with(".toml"))
        .map(|(path, bytes)| {
            (
                format!("shared/{path}"),
                std::str::from_utf8(bytes).unwrap().to_owned(),
            )
        })
        .collect();
    assert!(!tree.is_empty());
    assert_eq!(
        fixture.sync(&tree),
        json!({
            "synced": tree.len(), "updated": 0, "skipped": 0, "errors": [],
        })
    );
    let rows = fixture.rows();
    assert_eq!(rows.len(), tree.len());
    for row in rows {
        let provider = row["provider_id"].as_str().unwrap();
        assert_eq!(
            row["content"],
            tree[&format!("shared/detection/{provider}.toml")]
        );
        assert_eq!(row["source"], "bundled");
    }
}
