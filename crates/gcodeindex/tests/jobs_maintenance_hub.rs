//! The maintenance store's hub adapters against a run database on the isolated test hub:
//! `~` root expansion, the registry read, the reconcile through the projection clear, and the
//! purge, each bound to this machine's rows.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_code::node::hub::job_sync::SyncHub;
use gobby_codeindex::jobs::maintenance::{HubMaintenanceStore, MaintenanceStore, ProjectionClear};
use gobby_codeindex::jobs::sync::IndexedProject;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OTHER_MACHINE: &str = "0c9e2d41-8a7b-4f3c-b1d2-5e6f7a8b9c02";
const OWNER: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const PROJECT: &str = "3d2c1b0a-9f8e-4d7c-8b6a-5f4e3d2c1b0a";
const SECRET: &str = "postgresql://gobby:hunter2@127.0.0.1:1/gobby";

struct Hub {
    run: RunDatabase,
    clears: Arc<Mutex<Vec<String>>>,
}

impl Hub {
    fn new() -> Self {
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
        let hub = Self {
            run,
            clears: Arc::default(),
        };
        hub.batch(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'maintenance-hub@example.invalid', 'fixture', 'fixture');
             INSERT INTO machines (id, owner_user_id)
             VALUES ('{MACHINE}', '{OWNER}'), ('{OTHER_MACHINE}', '{OWNER}');
             INSERT INTO code_indexed_projects (id) VALUES ('{PROJECT}');"
        ));
        hub
    }

    /// Runs fixture SQL built only from this file's constants.
    fn batch(&self, sql: &str) {
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .batch_execute(sql)
            .expect("fixture sql");
    }

    /// Text columns of `sql`'s rows, one string per row, columns joined by `|`.
    fn rows(&self, sql: &str) -> Vec<String> {
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .query(sql, &[])
            .expect("fixture query")
            .iter()
            .map(|row| {
                (0..row.len())
                    .map(|column| row.get::<_, String>(column))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    fn register(&self) {
        self.batch(&format!(
            "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture')"
        ));
    }

    fn select(&self, machine: &str, root: &str) {
        self.batch(&format!(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ('{machine}', '{PROJECT}', '{root}')"
        ));
    }

    fn selectors(&self) -> Vec<String> {
        self.rows(&format!(
            "SELECT machine_id::text FROM code_indexed_project_states
             WHERE project_id = '{PROJECT}' ORDER BY machine_id"
        ))
    }

    /// `store|last_error` of each pending cleanup row for the project.
    fn cleanup_rows(&self) -> Vec<String> {
        self.rows(&format!(
            "SELECT store, last_error FROM code_index_projection_cleanup_pending
             WHERE project_id = '{PROJECT}' ORDER BY store"
        ))
    }

    /// A store whose clear records each project id and fails with `failure` when given.
    fn store(&self, home: Option<&Path>, failure: Option<&'static str>) -> HubMaintenanceStore {
        let clears = Arc::clone(&self.clears);
        let clear: ProjectionClear = Arc::new(move |project_id: &str| {
            clears.lock().unwrap().push(project_id.to_owned());
            failure.map_or(Ok(()), |error| Err(error.to_owned()))
        });
        HubMaintenanceStore::new(
            SyncHub::new(self.run.url(), MACHINE),
            home.map(Path::to_path_buf),
            clear,
        )
    }

    fn clears(&self) -> Vec<String> {
        self.clears.lock().unwrap().clone()
    }
}

#[test]
fn list_projects_reads_this_machines_selectors_and_expands_a_home_root() {
    let hub = Hub::new();
    hub.select(MACHINE, "~/src/app");
    hub.select(OTHER_MACHINE, "/elsewhere");

    let projects = hub
        .store(Some(Path::new("/home/me")), None)
        .list_projects()
        .expect("projects");

    assert_eq!(
        projects,
        [IndexedProject {
            id: PROJECT.to_owned(),
            root: Some(PathBuf::from("/home/me/src/app")),
        }]
    );
}

#[test]
fn registry_state_reads_the_registry_row() {
    let hub = Hub::new();
    let store = hub.store(None, None);
    assert_eq!(
        store.registry_state(PROJECT).expect("absent"),
        (false, false)
    );

    hub.register();

    assert_eq!(store.registry_state(PROJECT).expect("live"), (true, false));
}

#[test]
fn reconcile_clears_the_project_then_drops_only_this_machines_selector() {
    let hub = Hub::new();
    hub.register();
    hub.select(MACHINE, "/gone");
    hub.select(OTHER_MACHINE, "/elsewhere");

    let outcome = hub
        .store(None, None)
        .reconcile_stale_selector(PROJECT, "missing_root")
        .expect("reconcile");

    assert_eq!(outcome, ReconcileOutcome::Reconciled);
    assert_eq!(hub.clears(), [PROJECT]);
    assert_eq!(hub.selectors(), [OTHER_MACHINE]);
}

#[test]
fn a_failed_clear_keeps_the_selector_and_stores_no_error_text() {
    let hub = Hub::new();
    hub.register();
    hub.select(MACHINE, "/gone");

    let outcome = hub
        .store(None, Some(SECRET))
        .reconcile_stale_selector(PROJECT, "identity_mismatch")
        .expect("reconcile");

    assert_eq!(outcome, ReconcileOutcome::Failed);
    assert_eq!(hub.clears(), [PROJECT]);
    assert_eq!(hub.selectors(), [MACHINE]);
    assert_eq!(hub.cleanup_rows(), ["graph|reconcile:identity_mismatch"]);
}

#[test]
fn purge_drops_only_this_machines_selector() {
    let hub = Hub::new();
    hub.register();
    hub.select(MACHINE, "/gone");
    hub.select(OTHER_MACHINE, "/elsewhere");

    hub.store(None, None)
        .purge_missing_project(PROJECT)
        .expect("purge");

    assert_eq!(hub.selectors(), [OTHER_MACHINE]);
    assert!(hub.clears().is_empty());
}
