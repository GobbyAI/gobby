//! The sweep store's hub adapters against a run database on the isolated test hub: the
//! hub-wide orphan list, the purge that refuses a project that came back alive, the rootless
//! listing targets and the adoption. The SQL itself is pinned in gobby-code's
//! `node::hub::job_maintenance` tests.

use gobby_code::node::hub::job_sync::SyncHub;
use gobby_codeindex::jobs::maintenance_sweep::{HubSweepStore, SweepStore};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OTHER_MACHINE: &str = "0c9e2d41-8a7b-4f3c-b1d2-5e6f7a8b9c02";
const OWNER: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const ORPHAN: &str = "3d2c1b0a-9f8e-4d7c-8b6a-5f4e3d2c1b0a";
const ELSEWHERE: &str = "4e3d2c1b-0a9f-4e8d-9c7b-6a5f4e3d2c1b";
const REGISTERED: &str = "5f4e3d2c-1b0a-4f9e-8d7c-7b6a5f4e3d2c";
const UNKNOWN: &str = "6a5f4e3d-2c1b-4a0f-9e8d-8c7b6a5f4e3d";

struct Hub {
    run: RunDatabase,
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
        let hub = Self { run };
        // ORPHAN: indexed, unselected, unregistered. ELSEWHERE: selected only on another
        // machine. REGISTERED: registered, never selected.
        hub.batch(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'maintenance-sweep-hub@example.invalid', 'fixture', 'fixture');
             INSERT INTO machines (id, owner_user_id)
             VALUES ('{MACHINE}', '{OWNER}'), ('{OTHER_MACHINE}', '{OWNER}');
             INSERT INTO code_indexed_projects (id)
             VALUES ('{ORPHAN}'), ('{ELSEWHERE}'), ('{REGISTERED}');
             INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ('{OTHER_MACHINE}', '{ELSEWHERE}', '/elsewhere');
             INSERT INTO projects (id, name) VALUES ('{REGISTERED}', 'fixture');"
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

    fn indexed(&self) -> Vec<String> {
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .query(
                "SELECT id::text FROM code_indexed_projects ORDER BY id",
                &[],
            )
            .expect("indexed projects")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    fn store(&self) -> HubSweepStore {
        HubSweepStore::new(SyncHub::new(self.run.url(), MACHINE))
    }
}

fn sorted(values: &[&str]) -> Vec<String> {
    let mut values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    values.sort_unstable();
    values
}

#[test]
fn orphans_are_read_hub_wide() {
    let hub = Hub::new();

    assert_eq!(hub.store().orphans().expect("orphans"), [ORPHAN]);
}

#[test]
fn an_orphan_is_purged_and_a_project_alive_elsewhere_is_not() {
    let hub = Hub::new();
    let store = hub.store();

    let purged = store.purge_orphan(ORPHAN).expect("purge");
    let alive = store.purge_orphan(ELSEWHERE).expect("alive");
    let registered = store.purge_orphan(REGISTERED).expect("registered");

    assert!(purged.is_some());
    assert_eq!(alive, None);
    assert_eq!(registered, None);
    assert_eq!(hub.indexed(), sorted(&[ELSEWHERE, REGISTERED]));
}

#[test]
fn rootless_targets_leave_out_the_active_projects() {
    let hub = Hub::new();

    let targets = hub
        .store()
        .graph_listing_targets(&[ELSEWHERE.to_owned()])
        .expect("targets");

    assert_eq!(targets, sorted(&[ORPHAN, REGISTERED]));
}

#[test]
fn an_unknown_canonical_namespace_is_adopted_and_a_known_one_is_not() {
    let hub = Hub::new();

    let adopted = hub
        .store()
        .adopt_graph_projects(&[
            UNKNOWN.to_owned(),
            ORPHAN.to_owned(),
            UNKNOWN.to_uppercase(),
        ])
        .expect("adopt");

    assert_eq!(adopted, [UNKNOWN]);
    assert!(hub.indexed().contains(&UNKNOWN.to_owned()));
}
