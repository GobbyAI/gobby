//! The edit trigger end to end against a run database on the isolated test hub: a notified
//! file of a registered checkout reaches the hub machine's index after one registered tick.

use std::path::Path;
use std::sync::Arc;

use gobby_code::node::hub::job_trigger::index_files;
use gobby_codeindex::jobs::trigger::{Batch, EditTrigger, RunResult};
use gobby_core::config::IndexingConfig;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OWNER: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const PROJECT: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180716";

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent");
    std::fs::write(path, contents).expect("write file");
}

#[test]
fn a_notified_edit_reaches_the_index() {
    let base = database_url_for_tests().expect("isolated DATABASE_URL");
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
        .expect("guarded test hub");
    let run = start_run_database(&guard).expect("run database");
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    gobby_core::schema::SchemaRunner::new(&mut conn, "public")
        .expect("schema runner")
        .with_catalog_lock_wait(
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect("apply schema");

    let dir = tempfile::tempdir().expect("checkout");
    let root = dir.path().canonicalize().expect("canonical root");
    write(
        &root,
        ".gobby/project.json",
        &format!("{{\"id\": \"{PROJECT}\"}}"),
    );
    write(&root, "src/edited.rs", "pub fn edited() {}\n");
    write(&root, "src/untouched.rs", "pub fn untouched() {}\n");
    let root_text = root.to_str().expect("utf-8 root");
    conn.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{OWNER}', 'job-trigger@example.invalid', 'fixture', 'fixture');
         INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{OWNER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'job-trigger');
         INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ('{MACHINE}', '{PROJECT}', '{root_text}');"
    ))
    .expect("registered checkout");

    let trigger = Arc::new(EditTrigger::new());
    trigger.notify_file_changed(&root, Path::new("src/edited.rs"));
    let url = run.url().to_string();
    let threads = trigger.tick(
        true,
        Arc::new(move |batch: &Batch| -> RunResult {
            index_files(
                &url,
                MACHINE,
                &batch.root,
                &batch.files,
                &IndexingConfig::default(),
            )
        }),
    );
    assert_eq!(threads.len(), 1, "one tick starts the root's batch");
    for thread in threads {
        thread.join().expect("the run's thread ends cleanly");
    }

    let selected: Vec<String> = conn
        .query(
            "SELECT file_path FROM code_indexed_file_states
             WHERE machine_id::text = $1 AND project_id::text = $2
             ORDER BY file_path",
            &[&MACHINE, &PROJECT],
        )
        .expect("file states")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        selected,
        vec!["src/edited.rs".to_string()],
        "the notified file, and only it, is indexed for the hub machine"
    );
}
