//! Recover private marker journals against the isolated commit-witness table.

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use gobby_core::admission::Caller;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, MetadataRefusal};
use gobby_core::route_family::RouteFamily;
use gobby_projects::projects::update_recovery::{RecoveryRequired, recover_checkout};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, database, json_response, request,
};

const OPERATION: &str = "908f34c1-9853-4d41-a19d-f92a200a1e2f";
const BEFORE: &str = r#"{"id":"cf857580-e62a-548b-bfef-90be1a5fc6fc","name":"Before","custom":"preserved","tool_approvals":{"allow":["before"]}}"#;
const AFTER: &str = r#"{"id":"cf857580-e62a-548b-bfef-90be1a5fc6fc","name":"After","custom":"preserved","tool_approvals":{"allow":["after"]}}"#;
const BEFORE_SHA256: &str = "c6f8342a1597bea968db06ddffc74dc3b9eecc06aec5f049478e78a635672eb9";
const AFTER_SHA256: &str = "c902497ff59a60e1523d3716bef6b60367d0e339a1fbe75981257e88b3762ad0";

struct Checkout {
    pool: Arc<Pool>,
    root: PathBuf,
    _temp: tempfile::TempDir,
    database: RunDatabase,
}

impl Checkout {
    async fn new() -> Option<Self> {
        let (database, pool) = database().await?;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(".gobby"))
            .unwrap();
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &root.to_str().unwrap()],
            )
            .await
            .unwrap();
        Some(Self {
            pool,
            root,
            _temp: temp,
            database,
        })
    }

    fn marker(&self) -> PathBuf {
        self.root.join(".gobby/project.json")
    }

    fn journal(&self) -> PathBuf {
        self.root
            .join(".gobby/.project-update-recovery/pending.json")
    }

    fn seed_journal(&self, predecessor: bool, current: Option<&str>) -> Vec<u8> {
        let journal = self.journal();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(journal.parent().unwrap())
            .unwrap();
        if let Some(current) = current {
            private_file(&self.marker(), current.as_bytes());
        }
        let record = serde_json::to_vec(&json!({
            "operation_id": OPERATION,
            "project_id": PROJECT,
            "predecessor": predecessor.then(|| json!({"bytes": BEFORE, "sha256": BEFORE_SHA256})),
            "candidate": {"bytes": AFTER, "sha256": AFTER_SHA256},
        }))
        .unwrap();
        private_file(&journal, &record);
        record
    }

    async fn commit_witness(&self, digest: &str) {
        self.pool
            .get()
            .await
            .unwrap()
            .execute(
                "WITH updated AS (
                    UPDATE projects SET name = 'After' WHERE id = $2::text::uuid RETURNING id
                 )
                 INSERT INTO project_file_mutations (operation_id, project_id, candidate_sha256)
                 SELECT $1::text::uuid, id, decode($3, 'hex') FROM updated",
                &[&OPERATION, &PROJECT, &digest],
            )
            .await
            .unwrap();
    }

    async fn state(&self) -> (String, i64) {
        let row = self
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT name, (SELECT count(*) FROM project_file_mutations
                              WHERE operation_id = $2::text::uuid)
                 FROM projects WHERE id = $1::text::uuid",
                &[&PROJECT, &OPERATION],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    }

    async fn hide_witness_table(&self) {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            let mut fixture_owner = connect_readwrite_without_grant(&url).unwrap();
            fixture_owner
                .batch_execute(
                    "ALTER TABLE public.project_file_mutations RENAME TO recovery_fixture_witness",
                )
                .unwrap();
        })
        .await
        .unwrap();
    }

    async fn recover(&self) -> Result<(), RecoveryRequired> {
        recover_checkout(
            &self.pool,
            Uuid::parse_str(PROJECT).unwrap(),
            Uuid::parse_str(MACHINE).unwrap(),
            &self.root,
        )
        .await
    }

    async fn route(&self, method: Method, body: Option<Value>) -> (StatusCode, Value) {
        self.route_at(&format!("/api/projects/{PROJECT}"), method, body)
            .await
    }

    async fn route_at(
        &self,
        path: &str,
        method: Method,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let home = Fixture::new();
        let family = home
            .start(None, configured_limits(), Some(Arc::clone(&self.pool)))
            .await;
        let mut request = request(
            method,
            path,
            body.map_or_else(Body::empty, |value| Body::from(value.to_string())),
            Caller::BreakGlass,
        );
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let routes: &dyn RouteFamily<()> = &family;
        let response = routes
            .serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 0)), request)
            .await
            .expect_err("the local Projects family answers the request");
        json_response(response).await
    }
}

fn private_file(path: &Path, bytes: &[u8]) {
    use std::io::Write;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[tokio::test]
async fn no_pending_without_witness_schema() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    checkout.hide_witness_table().await;
    checkout.recover().await.unwrap();
    assert!(!checkout.marker().exists());
    assert!(!checkout.journal().exists());
}

#[tokio::test]
async fn witness_recovers_every_crash_boundary() {
    for (label, predecessor, current, committed, expected) in [
        (
            "before publication",
            true,
            Some(BEFORE),
            false,
            Some(BEFORE),
        ),
        (
            "uncommitted publication",
            true,
            Some(AFTER),
            false,
            Some(BEFORE),
        ),
        ("uncommitted creation", false, Some(AFTER), false, None),
        (
            "committed before cleanup",
            true,
            Some(AFTER),
            true,
            Some(AFTER),
        ),
        (
            "committed with predecessor visible",
            true,
            Some(BEFORE),
            true,
            Some(AFTER),
        ),
        (
            "committed creation not visible",
            false,
            None,
            true,
            Some(AFTER),
        ),
    ] {
        let Some(checkout) = Checkout::new().await else {
            return;
        };
        checkout.seed_journal(predecessor, current);
        if committed {
            checkout.commit_witness(AFTER_SHA256).await;
        }
        assert_eq!(
            project_metadata::read(&checkout.root, MAX_LOCK_WAIT),
            Err(MetadataRefusal::PendingRecovery),
            "{label}"
        );
        assert_eq!(checkout.recover().await, Ok(()), "{label}");
        match expected {
            Some(expected) => assert_eq!(fs::read(checkout.marker()).unwrap(), expected.as_bytes()),
            None => assert!(!checkout.marker().exists(), "{label}"),
        }
        assert!(!checkout.journal().exists(), "{label}");
        assert!(project_metadata::read(&checkout.root, MAX_LOCK_WAIT).is_ok());
        let expected_name = if committed { "After" } else { "Fixture" };
        assert_eq!(checkout.state().await, (expected_name.into(), 0));
        assert_eq!(checkout.recover().await, Ok(()), "{label} on retry");
    }
}

#[tokio::test]
async fn unknown_bytes_preserve_journal() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let other = r#"{"name":"Separate edit"}"#;
    let journal = checkout.seed_journal(true, Some(other));
    checkout.commit_witness(AFTER_SHA256).await;
    assert_eq!(checkout.recover().await, Err(RecoveryRequired));
    assert_eq!(fs::read(checkout.marker()).unwrap(), other.as_bytes());
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
    assert_eq!(checkout.state().await, ("After".into(), 1));

    let extended_candidate = format!("{AFTER}     ");
    fs::write(checkout.marker(), &extended_candidate).unwrap();
    assert_eq!(checkout.recover().await, Err(RecoveryRequired));
    assert_eq!(
        fs::read(checkout.marker()).unwrap(),
        extended_candidate.as_bytes()
    );
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
    assert_eq!(checkout.state().await, ("After".into(), 1));
}

#[tokio::test]
async fn mismatched_witness_preserves_journal() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let journal = checkout.seed_journal(true, Some(AFTER));
    checkout.commit_witness(BEFORE_SHA256).await;
    assert_eq!(checkout.recover().await, Err(RecoveryRequired));
    assert_eq!(fs::read(checkout.marker()).unwrap(), AFTER.as_bytes());
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
    assert_eq!(checkout.state().await, ("After".into(), 1));
}

#[tokio::test]
async fn unavailable_witness_preserves_journal() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let journal = checkout.seed_journal(true, Some(AFTER));
    checkout.hide_witness_table().await;
    assert_eq!(checkout.recover().await, Err(RecoveryRequired));
    assert_eq!(fs::read(checkout.marker()).unwrap(), AFTER.as_bytes());
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
}

#[tokio::test]
async fn foreign_checkout_and_witness_preserve_journal() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let journal = checkout.seed_journal(true, Some(AFTER));
    let project = Uuid::parse_str(PROJECT).unwrap();
    let foreign = Uuid::new_v4();
    assert_eq!(
        recover_checkout(&checkout.pool, project, foreign, &checkout.root).await,
        Err(RecoveryRequired)
    );
    assert!(!checkout.root.join(".gobby/.project.json.lock").exists());
    assert_eq!(fs::read(checkout.marker()).unwrap(), AFTER.as_bytes());
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
    checkout
        .pool
        .get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO project_file_mutations (operation_id, project_id, candidate_sha256)
         VALUES ($1::text::uuid, $2, decode($3, 'hex'))",
            &[&OPERATION, &foreign, &AFTER_SHA256],
        )
        .await
        .unwrap();
    assert_eq!(checkout.recover().await, Err(RecoveryRequired));
    assert_eq!(fs::read(checkout.marker()).unwrap(), AFTER.as_bytes());
    assert_eq!(fs::read(checkout.journal()).unwrap(), journal);
    assert_eq!(checkout.state().await, ("Fixture".into(), 1));
}

#[tokio::test]
async fn recovery_precedes_get_materialization() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    checkout.seed_journal(true, Some(AFTER));
    let (status, body) = checkout.route(Method::GET, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["approval_rules"], json!(["before"]));
    assert_eq!(fs::read(checkout.marker()).unwrap(), BEFORE.as_bytes());
    assert!(!checkout.journal().exists());
}

#[tokio::test]
async fn inventory_refuses_policy_from_a_rebound_personal_checkout() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let connection = checkout.pool.get().await.unwrap();
    connection
        .execute(
            "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
            &[&PERSONAL_PROJECT_ID],
        )
        .await
        .unwrap();
    assert_eq!(
        connection
            .execute(
                "UPDATE project_checkouts SET project_id = $1::text::uuid
         WHERE project_id = $2::text::uuid AND machine_id = $3::text::uuid",
                &[&PERSONAL_PROJECT_ID, &PROJECT, &MACHINE],
            )
            .await
            .unwrap(),
        1
    );
    drop(connection);

    private_file(
        &checkout.marker(),
        br#"{"tool_approvals":{"allow":["stale"]}}"#,
    );
    let held = project_metadata::lock(&checkout.root, MAX_LOCK_WAIT).unwrap();
    let sidecar = checkout.root.join(".gobby/.project.json.lock");
    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o640)).unwrap();
    let new_root = tempfile::tempdir().unwrap();
    let rebind = async {
        // Preparation normalizes the permissions before attempting our held flock. That gives
        // the test an observable point at which the request has selected the old binding.
        let mut observations = tokio::time::interval(std::time::Duration::from_millis(10));
        tokio::time::timeout(MAX_LOCK_WAIT, async {
            while fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777 != 0o600 {
                observations.tick().await;
            }
        })
        .await
        .expect("the inventory opened the old sidecar");
        let root = new_root.path().canonicalize().unwrap();
        assert_eq!(
            checkout
                .pool
                .get()
                .await
                .unwrap()
                .execute(
                    "UPDATE project_checkouts SET root_path = $1
             WHERE project_id = $2::text::uuid AND machine_id = $3::text::uuid",
                    &[&root.to_str().unwrap(), &PERSONAL_PROJECT_ID, &MACHINE],
                )
                .await
                .unwrap(),
            1
        );
        drop(held);
    };
    let (outcome, ()) = tokio::join!(
        checkout.route_at("/api/files/projects", Method::GET, None),
        rebind
    );
    assert_eq!(
        outcome,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Project update recovery required"})
        )
    );
    assert!(!new_root.path().join(".gobby").exists());
}

#[tokio::test]
async fn put_patch_refuse_unresolved_recovery_before_mutation() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let external = r#"{"name":"Separate edit"}"#;
    let record = checkout.seed_journal(true, Some(external));
    for method in [Method::PUT, Method::PATCH] {
        let outcome = checkout
            .route(method, Some(json!({"name": "Should stay uncommitted"})))
            .await;
        assert_eq!(
            outcome,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "Project update recovery required"}),
            )
        );
        assert_eq!(checkout.state().await, ("Fixture".into(), 0));
        assert_eq!(fs::read(checkout.marker()).unwrap(), external.as_bytes());
        assert_eq!(fs::read(checkout.journal()).unwrap(), record);
    }
}
