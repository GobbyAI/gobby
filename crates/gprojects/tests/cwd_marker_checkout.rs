//! Checkout registration compatibility, through the domain service only.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project_fence::ProjectWriteFence;
use gobby_core::route_family::BoxFut;
use gobby_projects::projects::cwd_marker_checkout::{
    BlockReason, CheckoutInsert, CheckoutRegistrationError as Error, CwdMarkerCheckout,
    RegistrationContext, RegistrationEffects, RegistrationProject, RegistrationStore,
    register_cwd_marker_checkout,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{MACHINE, PROJECT, database};

const OTHER_MACHINE: &str = "98240000-0000-4000-8000-000000000001";
const NEW_PROJECT: &str = "98240000-0000-4000-8000-000000000002";
const ISOLATION_TEXT: &str = "project repo_path cannot be changed from an isolated agent session or to an isolation path (registered or under the worktrees/clones roots)";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    warnings: Mutex<Vec<String>>,
    links: Mutex<Vec<(PathBuf, String)>>,
    marker_after_registration: Mutex<Option<Value>>,
}

impl Fixture {
    fn new(id: &str, name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("checkout");
        let home = base.join("home");
        fs::create_dir_all(root.join(".gobby")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            root.join(".gobby/project.json"),
            json!({"id": id, "name": name, "retained": true}).to_string(),
        )
        .unwrap();
        Self {
            _temp: temp,
            root,
            home,
            warnings: Mutex::new(Vec::new()),
            links: Mutex::new(Vec::new()),
            marker_after_registration: Mutex::new(None),
        }
    }

    fn context(&self, machine: Option<Uuid>) -> RegistrationContext<'_> {
        RegistrationContext {
            local_machine_id: machine,
            local_session_id: None,
            gobby_home: &self.home,
        }
    }

    fn request<'a>(&'a self, id: &'a str, name: Option<&'a str>) -> CwdMarkerCheckout<'a> {
        CwdMarkerCheckout {
            machine_id: MACHINE.parse().unwrap(),
            project_id: id,
            project_path: self.root.to_str().unwrap(),
            name,
        }
    }

    fn marker(&self) -> Vec<u8> {
        fs::read(self.root.join(".gobby/project.json")).unwrap()
    }

    fn no_file_effects(&self, before: &[u8]) {
        assert_eq!(self.marker(), before);
        assert!(self.links.lock().unwrap().is_empty());
    }
}

impl RegistrationEffects for Fixture {
    fn link_cargo_target(&self, root: &Path, id: &str) {
        self.links
            .lock()
            .unwrap()
            .push((root.to_owned(), id.to_owned()));
        if let Some(marker) = self.marker_after_registration.lock().unwrap().take() {
            fs::write(root.join(".gobby/project.json"), marker.to_string()).unwrap();
        }
    }

    fn warn(&self, message: &str) {
        self.warnings.lock().unwrap().push(message.to_owned());
    }
}

/// Controlled repository results for domain branches that need a second
/// observation or a storage failure. No network, live hook or concurrent writer.
struct Store {
    projects: Mutex<VecDeque<Option<RegistrationProject>>>,
    block: Mutex<VecDeque<Option<BlockReason>>>,
    insert: CheckoutInsert,
    writes: Mutex<Vec<String>>,
}

impl Store {
    fn existing() -> Self {
        Self {
            projects: Mutex::new(VecDeque::from([Some(RegistrationProject {
                name: "Fixture".into(),
                deleted: false,
            })])),
            block: Mutex::new(VecDeque::new()),
            insert: CheckoutInsert::Registered,
            writes: Mutex::new(Vec::new()),
        }
    }
}

impl RegistrationStore for Store {
    fn project(&self, _id: Uuid) -> BoxFut<'_, Result<Option<RegistrationProject>, Error>> {
        Box::pin(async {
            let mut rows = self.projects.lock().unwrap();
            Ok(if rows.len() > 1 {
                rows.pop_front().flatten()
            } else {
                rows.front().cloned().flatten()
            })
        })
    }

    fn ensure_project<'a>(&'a self, id: Uuid, name: &'a str) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            self.writes
                .lock()
                .unwrap()
                .push(format!("ensure:{id}:{name}"));
            Ok(())
        })
    }

    fn block_reason<'a>(
        &'a self,
        _context: &'a RegistrationContext<'a>,
        _machine: Uuid,
        _path: &'a Path,
    ) -> BoxFut<'a, Result<Option<BlockReason>, Error>> {
        Box::pin(async { Ok(self.block.lock().unwrap().pop_front().flatten()) })
    }

    fn register<'a>(
        &'a self,
        machine: Uuid,
        id: Uuid,
        root: &'a Path,
    ) -> BoxFut<'a, Result<CheckoutInsert, Error>> {
        Box::pin(async move {
            self.writes
                .lock()
                .unwrap()
                .push(format!("register:{machine}:{id}:{}", root.display()));
            Ok(self.insert.clone())
        })
    }
}

fn machine() -> Option<Uuid> {
    Some(MACHINE.parse().unwrap())
}

// project_checkout_ingress.py:37-39; storage/projects.py:20-31.
#[tokio::test]
async fn checkout_free_id_returns_false() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let before = fixture.marker();
    let store = Store::existing();
    for id in [
        "00000000-0000-0000-0000-000000000000",
        "00000000-0000-0000-0000-000000000001",
        "00000000-0000-0000-0000-000000000002",
        "00000000-0000-0000-0000-000000060887",
    ] {
        let result = register_cwd_marker_checkout(
            &store,
            &fixture.context(None),
            fixture.request(id, None),
            &fixture,
        )
        .await;
        assert_eq!(result, Ok(false), "checkout-free id {id}");
    }
    assert!(store.writes.lock().unwrap().is_empty());
    fixture.no_file_effects(&before);
}

// project_checkout_ingress.py:41-43.
#[tokio::test]
async fn empty_path_returns_false() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    let mut request = fixture.request(PROJECT, None);
    request.project_path = "";
    assert_eq!(
        register_cwd_marker_checkout(&store, &fixture.context(None), request, &fixture).await,
        Ok(false)
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// project_checkout_ingress.py:47-50.
#[tokio::test]
async fn soft_deleted_project_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let before = fixture.marker();
    let store = Store::existing();
    *store.projects.lock().unwrap() = VecDeque::from([Some(RegistrationProject {
        name: "Fixture".into(),
        deleted: true,
    })]);
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::SoftDeleted(format!(
            "project {PROJECT} is soft-deleted; hook ingress does not restore"
        )))
    );
    assert!(store.writes.lock().unwrap().is_empty());
    fixture.no_file_effects(&before);
}

// project_checkout_ingress.py:52-59; utils/machine_id.py:64-69.
#[tokio::test]
async fn missing_machine_context_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(None),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::MissingMachineContext(
            "Local machine ID is unavailable".into()
        ))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// workspace_machine_scope.py:36-39; coordinator ruling b7fdfa9b.
#[tokio::test]
async fn machine_mismatch_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    let mut request = fixture.request(PROJECT, None);
    request.machine_id = OTHER_MACHINE.parse().unwrap();
    assert_eq!(
        register_cwd_marker_checkout(&store, &fixture.context(machine()), request, &fixture).await,
        Err(Error::MachineOwnershipMismatch(format!(
            "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, not current machine {MACHINE}"
        )))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// project_checkout_ingress.py:61-64.
#[tokio::test]
async fn blocked_marker_returns_true_without_writing() {
    let fixture = Fixture::new(PROJECT, "Tracked marker");
    let before = fixture.marker();
    let store = Store::existing();
    store
        .block
        .lock()
        .unwrap()
        .push_back(Some(BlockReason::RegisteredOverlay));
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, Some("Tracked marker")),
            &fixture
        )
        .await,
        Ok(true)
    );
    assert!(store.writes.lock().unwrap().is_empty());
    fixture.no_file_effects(&before);
}

// checkout_root.py:109-119.
#[tokio::test]
async fn invalid_checkout_root_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    let mut request = fixture.request(PROJECT, None);
    request.project_path = "relative";
    assert_eq!(
        register_cwd_marker_checkout(&store, &fixture.context(machine()), request, &fixture).await,
        Err(Error::InvalidCheckoutRoot(
            "checkout root 'relative' is not a platform-local normalized absolute path".into()
        ))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// checkout_root.py:23-26, 56-57.
#[tokio::test]
async fn isolated_session_validation_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    *store.block.lock().unwrap() = VecDeque::from([None, Some(BlockReason::IsolatedSession)]);
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::IsolatedAgentProjectPath(ISOLATION_TEXT.into()))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// checkout_root.py:23-26, 93-94.
#[tokio::test]
async fn isolation_path_validation_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    *store.block.lock().unwrap() = VecDeque::from([None, Some(BlockReason::IsolationPath)]);
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::IsolatedAgentProjectPath(ISOLATION_TEXT.into()))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// checkout_root.py:95-98.
#[tokio::test]
async fn overlay_validation_is_refused() {
    let fixture = Fixture::new(PROJECT, "Fixture");
    let store = Store::existing();
    *store.block.lock().unwrap() = VecDeque::from([None, Some(BlockReason::RegisteredOverlay)]);
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::OverlayRejected(format!(
            "root {} is a registered overlay on machine {MACHINE}",
            fixture.root.display()
        )))
    );
    assert!(store.writes.lock().unwrap().is_empty());
}

// checkout_root.py:100-105.
#[tokio::test]
async fn marker_mismatch_is_refused() {
    let fixture = Fixture::new(NEW_PROJECT, "Fixture");
    let before = fixture.marker();
    let store = Store::existing();
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(PROJECT, None),
            &fixture
        )
        .await,
        Err(Error::MarkerMismatch(format!(
            "marker at {} does not match project {PROJECT}",
            fixture.root.display()
        )))
    );
    assert!(store.writes.lock().unwrap().is_empty());
    fixture.no_file_effects(&before);
}

// project_checkout_ingress.py:73-77. Synthetic storage observation, not a live race.
#[tokio::test]
async fn project_missing_after_upsert_is_refused() {
    let fixture = Fixture::new(NEW_PROJECT, "New project");
    let store = Store::existing();
    *store.projects.lock().unwrap() = VecDeque::from([None, None]);
    assert_eq!(
        register_cwd_marker_checkout(
            &store,
            &fixture.context(machine()),
            fixture.request(NEW_PROJECT, Some("New project")),
            &fixture
        )
        .await,
        Err(Error::ProjectMissingAfterUpsert(format!(
            "Project {NEW_PROJECT} not found after ID-targeted upsert"
        )))
    );
    assert_eq!(
        *store.writes.lock().unwrap(),
        [format!("ensure:{NEW_PROJECT}:New project")]
    );
}

#[tokio::test]
async fn registration_rechecks_project_after_waiting_for_purge() {
    let (db, pool) = database().await.expect("isolated test hub required");
    let project = Uuid::parse_str(PROJECT).unwrap();
    let fixture = Arc::new(Fixture::new(PROJECT, "Stale marker name"));
    let before = fixture.marker();
    let budget = Duration::from_secs(5);
    let purge_pool = Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-projects-checkout-purge-test".into(),
                acquire_timeout: budget,
            },
        )
        .unwrap(),
    );
    let (registration, early_result) = ProjectWriteFence::new(Arc::clone(&purge_pool))
        .exclusive(project, budget, async {
            let registration_pool = Arc::clone(&pool);
            let registration_fixture = Arc::clone(&fixture);
            let mut registration = tokio::spawn(async move {
                register_cwd_marker_checkout(
                    &registration_pool,
                    &registration_fixture.context(machine()),
                    registration_fixture.request(PROJECT, Some("Stale marker name")),
                    registration_fixture.as_ref(),
                )
                .await
            });
            let connection = purge_pool.get().await.unwrap();
            let early_result = tokio::select! {
                result = &mut registration => Some(result.expect("registration task completes")),
                () = async {
                    tokio::time::timeout(budget, async {
                        loop {
                            let waiting: bool = connection
                                .query_one(
                                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                                      WHERE locktype = 'advisory' AND NOT granted
                                        AND database = (SELECT oid FROM pg_database
                                                        WHERE datname = current_database()))",
                                    &[],
                                )
                                .await
                                .unwrap()
                                .get(0);
                            if waiting {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("registration finishes or reaches the held fence");
                } => None,
            };
            assert_eq!(
                connection
                    .execute(
                        "UPDATE projects SET deleted_at = now() WHERE id = $1",
                        &[&project]
                    )
                    .await
                    .unwrap(),
                1
            );
            (registration, early_result)
        })
        .await
        .expect("purge acquires the project fence");

    let result = match early_result {
        Some(result) => result,
        None => tokio::time::timeout(budget, registration)
            .await
            .expect("registration resumes after purge releases the fence")
            .expect("registration task completes"),
    };
    assert_eq!(
        result,
        Err(Error::SoftDeleted(format!(
            "project {PROJECT} is soft-deleted; hook ingress does not restore"
        )))
    );
    let connection = pool.get().await.unwrap();
    let checkouts: i64 = connection
        .query_one(
            "SELECT count(*) FROM project_checkouts WHERE project_id = $1",
            &[&project],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(checkouts, 0);
    fixture.no_file_effects(&before);
    assert!(fixture.warnings.lock().unwrap().is_empty());
}

// project_checkout_ingress.py:89-107; project_checkouts.py:138-141.
#[tokio::test]
async fn checkout_conflict_warns_without_index_admission() {
    let (_db, pool) = database().await.expect("isolated test hub required");
    let fixture = Fixture::new(PROJECT, "Fixture");
    let before = fixture.marker();
    let existing = fixture.home.join("existing");
    fs::create_dir(&existing).unwrap();
    let db = pool.get().await.unwrap();
    db.execute("INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1::text::uuid, $2::text::uuid, $3)", &[&MACHINE, &PROJECT, &existing.to_str().unwrap()]).await.unwrap();
    drop(db);
    assert_eq!(
        register_cwd_marker_checkout(
            &pool,
            &fixture.context(machine()),
            fixture.request(PROJECT, Some("Fixture")),
            &fixture
        )
        .await,
        Ok(false)
    );
    assert_eq!(
        *fixture.warnings.lock().unwrap(),
        [format!(
            "Unregistered copy for project Fixture at {} has no .git and is being ignored for code indexing: checkout for machine {MACHINE} project {PROJECT} is already {}.",
            fixture.root.display(),
            existing.display()
        )]
    );
    fixture.no_file_effects(&before);
    let db = pool.get().await.unwrap();
    let row = db.query_one("SELECT root_path FROM project_checkouts WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid", &[&MACHINE, &PROJECT]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), existing.to_str().unwrap());
}

// project_checkout_ingress.py:97-107; project_checkouts.py:284-288.
#[tokio::test]
async fn root_taken_warns_without_index_admission() {
    let (_db, pool) = database().await.expect("isolated test hub required");
    let fixture = Fixture::new(PROJECT, "Fixture");
    fs::create_dir(fixture.root.join(".git")).unwrap();
    let before = fixture.marker();
    let db = pool.get().await.unwrap();
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'Other fixture')",
        &[&NEW_PROJECT],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1::text::uuid, $2::text::uuid, $3)", &[&MACHINE, &NEW_PROJECT, &fixture.root.to_str().unwrap()]).await.unwrap();
    drop(db);
    assert_eq!(
        register_cwd_marker_checkout(
            &pool,
            &fixture.context(machine()),
            fixture.request(PROJECT, Some("Fixture")),
            &fixture
        )
        .await,
        Ok(false)
    );
    let root = fixture.root.display();
    assert_eq!(
        *fixture.warnings.lock().unwrap(),
        [format!(
            "Checkout for project Fixture was not registered at {root}: root {root} is already owned on machine {MACHINE}. Rebind explicitly with `gobby projects rebind Fixture {root}`."
        )]
    );
    fixture.no_file_effects(&before);
    let db = pool.get().await.unwrap();
    let rows = db
        .query(
            "SELECT project_id::text FROM project_checkouts WHERE machine_id = $1::text::uuid",
            &[&MACHINE],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>(0), NEW_PROJECT);
}

// project_checkout_ingress.py:83-110; project_init.py:167-209. Real isolated rows,
// retained marker fields, stripped marker id per ruling b7fdfa9b, and repeat.
#[tokio::test]
async fn registered_checkout_refreshes_marker_and_links_target() {
    let (_db, pool) = database().await.expect("isolated test hub required");
    let id = format!(" {PROJECT} ");
    let details = json!({"labels": ["démo", "local"], "archived": false, "owner": null});
    let fixture = Fixture::new(&id, "Old name");
    *fixture.marker_after_registration.lock().unwrap() = Some(json!({
        "id": id, "name": "Old name", "retained": true, "details": details
    }));
    for name in ["Old name", "Fixture"] {
        assert_eq!(
            register_cwd_marker_checkout(
                &pool,
                &fixture.context(machine()),
                fixture.request(PROJECT, Some(name)),
                &fixture
            )
            .await,
            Ok(true)
        );
    }
    let db = pool.get().await.unwrap();
    let row = db.query_one("SELECT root_path FROM project_checkouts WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid", &[&MACHINE, &PROJECT]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), fixture.root.to_str().unwrap());
    let marker: Value = serde_json::from_slice(&fixture.marker()).unwrap();
    assert_eq!(
        marker,
        json!({"id": id, "name": "Fixture", "retained": true, "details": details})
    );
    assert_eq!(
        *fixture.links.lock().unwrap(),
        [
            (fixture.root.clone(), PROJECT.to_owned()),
            (fixture.root.clone(), PROJECT.to_owned())
        ]
    );
    assert!(fixture.warnings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_marker_refresh_preserves_a_different_project() {
    let fixture = Fixture::new(PROJECT, "Old name");
    let replacement = json!({"id": NEW_PROJECT, "name": "Another project"});
    *fixture.marker_after_registration.lock().unwrap() = Some(replacement.clone());

    assert_eq!(
        register_cwd_marker_checkout(
            &Store::existing(),
            &fixture.context(machine()),
            fixture.request(PROJECT, Some("Old name")),
            &fixture,
        )
        .await,
        Ok(true)
    );

    assert_eq!(fixture.marker(), replacement.to_string().as_bytes());
    assert_eq!(
        *fixture.warnings.lock().unwrap(),
        [format!(
            "Refused stale marker refresh at {}",
            fixture.root.display()
        )]
    );
}

// project_checkout_ingress.py:73-84; storage/projects.py:486-503.
#[tokio::test]
async fn new_marker_creates_project_and_checkout() {
    let (_db, pool) = database().await.expect("isolated test hub required");
    let fixture = Fixture::new(NEW_PROJECT, "New fixture");
    assert_eq!(
        register_cwd_marker_checkout(
            &pool,
            &fixture.context(machine()),
            fixture.request(NEW_PROJECT, Some("New fixture")),
            &fixture
        )
        .await,
        Ok(true)
    );
    let db = pool.get().await.unwrap();
    let row = db.query_one("SELECT p.name, c.root_path FROM projects p JOIN project_checkouts c ON c.project_id = p.id WHERE p.id = $1::text::uuid AND c.machine_id = $2::text::uuid", &[&NEW_PROJECT, &MACHINE]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "New fixture");
    assert_eq!(row.get::<_, String>(1), fixture.root.to_str().unwrap());
    assert_eq!(
        *fixture.links.lock().unwrap(),
        [(fixture.root.clone(), NEW_PROJECT.to_owned())]
    );
}
