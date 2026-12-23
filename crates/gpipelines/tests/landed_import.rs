use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_pipelines::import::{ImportKind, ScanState, apply_pipeline_plan, scan_landed};
use gobby_pipelines::store::PipelineStore;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x7750_0000_0000_4000_8000_0000_0000_0008);
const PIPELINE: &str =
    "type: pipeline\nname: removed-pipeline\nsteps:\n  - id: inspect\n    exec: echo sample\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("landed-import-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, relative: &str, body: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn plans_four_kinds_and_keeps_grouped_rules_together() {
    let root = Scratch::new();
    root.write(
        "workflows/agents/one.yml",
        "type: agent\nname: sample-agent\n",
    );
    root.write(
        "workflows/variables/one.yaml",
        "type: variable\nname: label\nvariable: sample-value\n",
    );
    root.write("workflows/pipelines/one.yaml", PIPELINE);
    root.write(
        "workflows/rules/group.yaml",
        "group: sample\nrules:\n  sample-a: {}\n  sample-b: {}\n",
    );

    let plan = scan_landed(&root.0, None);
    assert_eq!(plan.state(), ScanState::Complete);
    assert_eq!(plan.project_id(), None);
    assert!(plan.issues().is_empty());
    let files: Vec<_> = plan
        .files()
        .iter()
        .map(|file| (file.kind, file.names.join(",")))
        .collect();
    assert_eq!(
        files,
        [
            (ImportKind::Rule, "sample-a,sample-b".to_owned()),
            (ImportKind::Agent, "sample-agent".to_owned()),
            (ImportKind::Pipeline, "removed-pipeline".to_owned()),
            (ImportKind::Variable, "sample-value".to_owned()),
        ]
    );
    assert_eq!(plan.files()[0].body["group"], "sample");
}

#[cfg(unix)]
#[test]
fn escaping_files_are_refused_and_cannot_authorize_retirement() {
    let checkout = Scratch::new();
    let outside = Scratch::new();
    checkout.write(".gobby/workflows/pipelines/good.yaml", PIPELINE);
    outside.write("outside.yaml", "type: pipeline\nname: outside-pipeline\n");
    symlink(
        outside.0.join("outside.yaml"),
        checkout.0.join(".gobby/workflows/pipelines/escape.yaml"),
    )
    .unwrap();

    let plan = scan_landed(&checkout.0, Some(PROJECT));
    assert_eq!(plan.state(), ScanState::Incomplete);
    assert_eq!(plan.project_id(), Some(PROJECT));
    assert_eq!(plan.files().len(), 1);
    assert_eq!(plan.files()[0].names, ["removed-pipeline"]);
    assert_eq!(plan.issues().len(), 1);
    assert!(plan.issues()[0].path.ends_with("escape.yaml"));
}

#[test]
fn unavailable_or_unresolved_roots_differ_from_a_complete_empty_scan() {
    let checkout = Scratch::new();
    assert_eq!(
        scan_landed(&checkout.0.join("gone"), Some(PROJECT)).state(),
        ScanState::Unavailable
    );
    assert_eq!(
        scan_landed(&checkout.0, Some(PROJECT)).state(),
        ScanState::Unavailable
    );
    fs::create_dir(checkout.0.join(".gobby")).unwrap();
    let empty = scan_landed(&checkout.0, Some(PROJECT));
    assert_eq!(empty.state(), ScanState::Complete);
    assert!(empty.files().is_empty());
    assert!(empty.issues().is_empty());

    #[cfg(unix)]
    {
        symlink("missing", checkout.0.join(".gobby/workflows")).unwrap();
        let unresolved = scan_landed(&checkout.0, Some(PROJECT));
        assert_eq!(unresolved.state(), ScanState::Incomplete);
        assert!(unresolved.files().is_empty());
        assert_eq!(unresolved.issues().len(), 1);
        assert!(unresolved.issues()[0].path.ends_with("workflows"));
    }
}

fn pipeline_database(
    test: impl FnOnce(&mut postgres::Client, &PipelineStore, &tokio::runtime::Runtime),
) {
    use gobby_core::schema::{SchemaRunner, schema_identity};

    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).unwrap();
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut db = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut db, "public")?.apply()?;
            Ok(())
        },
    )
    .unwrap();
    let mut db = connect_readwrite_without_grant(database.url()).unwrap();
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'Landed import fixture')",
        &[&PROJECT],
    )
    .unwrap();
    let store = PipelineStore::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-landed-import-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    test(&mut db, &store, &runtime);
}

#[test]
fn pipeline_persistence_refuses_invalid_replacement_and_retires_only_owned_rows() {
    pipeline_database(|db, store, runtime| {
        db.execute("INSERT INTO pipeline_definitions (id, name, project_id, definition_json, source) VALUES (gen_random_uuid(), 'custom-pipeline', $1, '{}', 'custom'), (gen_random_uuid(), 'global-pipeline', NULL, '{}', 'installed')", &[&PROJECT]).unwrap();
        let checkout = Scratch::new();
        let file = ".gobby/workflows/pipelines/definition.yml";
        checkout.write(file, PIPELINE);
        let apply = |path: &Path| {
            let plan = scan_landed(path, Some(PROJECT));
            runtime.block_on(apply_pipeline_plan(store, &plan)).unwrap()
        };

        let first = apply(&checkout.0);
        assert_eq!(first.upserted, 1);
        let select = "SELECT id, definition_json, deleted_at IS NULL FROM pipeline_definitions WHERE name = 'removed-pipeline' AND project_id = $1";
        let before = db.query_one(select, &[&PROJECT]).unwrap();
        checkout.write(
            file,
            "type: pipeline\nname: removed-pipeline\nsteps: invalid\n",
        );
        let refused = apply(&checkout.0);
        assert_eq!(
            (refused.upserted, refused.retired, refused.issues.len()),
            (0, 0, 1)
        );
        let after = db.query_one(select, &[&PROJECT]).unwrap();
        assert_eq!(before.get::<_, Uuid>(0), after.get::<_, Uuid>(0));
        assert_eq!(
            before.get::<_, serde_json::Value>(1),
            after.get::<_, serde_json::Value>(1)
        );
        assert!(after.get::<_, bool>(2));

        assert_eq!(apply(&checkout.0.join("gone")).retired, 0);
        fs::remove_file(checkout.0.join(file)).unwrap();
        assert_eq!(apply(&checkout.0).retired, 1);
        assert!(!db.query_one(select, &[&PROJECT]).unwrap().get::<_, bool>(2));
        let untouched: i64 = db.query_one("SELECT count(*) FROM pipeline_definitions WHERE name IN ('custom-pipeline', 'global-pipeline') AND deleted_at IS NULL", &[]).unwrap().get(0);
        assert_eq!(untouched, 2);
    });
}

#[cfg(unix)]
#[test]
fn a_yaml_link_to_a_file_inside_the_checkout_is_imported() {
    let checkout = Scratch::new();
    checkout.write("definition.data", PIPELINE);
    let directory = checkout.0.join(".gobby/workflows/pipelines");
    fs::create_dir_all(&directory).unwrap();
    symlink("../../../definition.data", directory.join("inside.yml")).unwrap();

    let plan = scan_landed(&checkout.0, Some(PROJECT));
    assert_eq!(plan.state(), ScanState::Complete);
    assert!(plan.issues().is_empty());
    assert_eq!(plan.files().len(), 1);
    assert_eq!(plan.files()[0].names, ["removed-pipeline"]);
}

#[cfg(windows)]
#[test]
fn windows_confined_import_refuses_reparse_subtree() {
    let checkout = Scratch::new();
    let outside = Scratch::new();
    checkout.write(".gobby/workflows/pipelines/inside.yml", PIPELINE);
    outside.write(
        "outside.yml",
        &PIPELINE.replace("removed-pipeline", "outside-pipeline"),
    );
    let ordinary = scan_landed(&checkout.0, Some(PROJECT));
    assert_eq!(ordinary.state(), ScanState::Complete);
    assert_eq!(ordinary.files().len(), 1);
    assert_eq!(ordinary.files()[0].names, ["removed-pipeline"]);

    pipeline_database(|db, store, runtime| {
        let initial = runtime
            .block_on(apply_pipeline_plan(store, &ordinary))
            .unwrap();
        assert_eq!((initial.upserted, initial.retired), (1, 0));
        let live_pipeline = "SELECT id FROM pipeline_definitions
            WHERE project_id = $1 AND name = 'removed-pipeline' AND deleted_at IS NULL";
        let original: Uuid = db.query_one(live_pipeline, &[&PROJECT]).unwrap().get(0);

        let junction = checkout.0.join(".gobby/workflows/pipelines");
        fs::remove_dir_all(&junction).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside.0)
            .status()
            .expect("run junction fixture command");
        assert!(status.success(), "create junction fixture");
        let guarded = scan_landed(&checkout.0, Some(PROJECT));
        let refused = runtime.block_on(apply_pipeline_plan(store, &guarded));
        fs::remove_dir(junction).unwrap();
        assert_eq!(guarded.state(), ScanState::Incomplete);
        assert!(guarded.files().is_empty());
        assert_eq!(guarded.issues().len(), 1);
        assert!(guarded.issues()[0].path.ends_with("pipelines"));
        let refused = refused.unwrap();
        assert_eq!((refused.upserted, refused.retired), (0, 0));
        let retained: Uuid = db.query_one(live_pipeline, &[&PROJECT]).unwrap().get(0);
        assert_eq!(retained, original);
    });
}
