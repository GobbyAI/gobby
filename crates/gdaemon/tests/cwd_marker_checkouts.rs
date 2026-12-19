//! The production cwd-marker checkout writer behind the hook door's port, on an isolated
//! hub database (#26887). Python: src/gobby/hooks/project_checkout_ingress.py:16-130.
//! The registration logic's own cases live in crates/gprojects/tests/cwd_marker_checkout.rs;
//! these prove the binding over the real pool store.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::cwd_marker_checkouts::{CwdMarkerCheckoutWriter, extension};
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError as Error, CwdMarkerCheckout, CwdMarkerCheckoutPort,
};
use gobby_test_support::database::RunDatabase;
use serde_json::json;
use uuid::Uuid;

use super::fixture_database::ready_database;

const HUB: &str = "26887000-0000-4000-8000-000000000001";
const OTHER_MACHINE: &str = "26887000-0000-4000-8000-000000000002";
const OWNER: &str = "26887000-0000-4000-8000-000000000003";
const PROJECT: &str = "26887000-0000-4000-8000-000000000004";
const OTHER_PROJECT: &str = "26887000-0000-4000-8000-000000000005";
/// The orphaned-projects id, one of the projects that own no checkout.
const CHECKOUT_FREE: &str = "00000000-0000-0000-0000-000000000000";
const NAME: &str = "cwd-marker-fixture";

struct Fixture {
    pool: Arc<Pool>,
    base: PathBuf,
    _temp: tempfile::TempDir,
    _run: RunDatabase,
}

impl Fixture {
    async fn new() -> Result<Option<Self>> {
        let Some(run) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-cwd-marker-checkouts".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, 'cwd-marker@example.test', 'Fixture', 'fixture')",
                &[&OWNER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, hostname, os, owner_user_id) VALUES \
                 ($1::text::uuid, 'cwd-marker-hub', 'fixture', $3::text::uuid), \
                 ($2::text::uuid, 'cwd-marker-other', 'fixture', $3::text::uuid)",
                &[&HUB, &OTHER_MACHINE, &OWNER],
            )
            .await?;
        drop(client);
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        fs::create_dir_all(base.join("home"))?;
        Ok(Some(Self {
            pool: Arc::new(pool),
            base,
            _temp: temp,
            _run: run,
        }))
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    /// A checkout at `root` whose marker names `marker_id`.
    fn checkout_at(&self, root: &Path, marker_id: &str) -> Result<PathBuf> {
        fs::create_dir_all(root.join(".gobby"))?;
        fs::write(
            root.join(".gobby/project.json"),
            json!({"id": marker_id, "name": NAME}).to_string(),
        )?;
        Ok(root.canonicalize()?)
    }

    fn checkout(&self, folder: &str, marker_id: &str) -> Result<PathBuf> {
        self.checkout_at(&self.base.join(folder), marker_id)
    }

    fn writer(&self, machine: Option<&str>) -> CwdMarkerCheckoutWriter {
        CwdMarkerCheckoutWriter::new(
            Arc::clone(&self.pool),
            self.home(),
            machine.map(|id| id.parse().unwrap()),
            None,
        )
    }

    async fn checkouts(&self, project: &str) -> Result<Vec<(Uuid, String)>> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT machine_id, root_path FROM project_checkouts \
                 WHERE project_id = $1::text::uuid ORDER BY root_path",
                &[&project],
            )
            .await?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    /// The project's name and whether it is soft-deleted.
    async fn project(&self, id: &str) -> Result<Option<(String, bool)>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT name, deleted_at IS NOT NULL FROM projects WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?;
        Ok(row.map(|row| (row.get(0), row.get(1))))
    }

    async fn store_config(&self, key: &str, value: &str) -> Result<()> {
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2)",
                &[&key, &value],
            )
            .await?;
        Ok(())
    }
}

async fn register(
    port: &dyn CwdMarkerCheckoutPort,
    machine: &str,
    project: &str,
    root: &Path,
) -> std::result::Result<bool, Error> {
    port.register(CwdMarkerCheckout {
        machine_id: machine.parse().unwrap(),
        project_id: project,
        project_path: root.to_str().unwrap(),
        name: Some(NAME),
    })
    .await
}

fn hub() -> Uuid {
    HUB.parse().unwrap()
}

fn root_text(root: &Path) -> String {
    root.to_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_marker_checkout_registers_on_the_hub_machine() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("checkout", PROJECT)?;
    let writer = fixture.writer(Some(HUB));

    let result = register(&writer, HUB, PROJECT, &root).await;

    assert_eq!(result, Ok(true));
    assert_eq!(fixture.project(PROJECT).await?, Some((NAME.into(), false)));
    assert_eq!(
        fixture.checkouts(PROJECT).await?,
        vec![(hub(), root_text(&root))]
    );
    Ok(())
}

#[tokio::test]
async fn a_soft_deleted_project_is_refused_unrestored() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO projects (id, name, deleted_at) VALUES ($1::text::uuid, $2, now())",
            &[&PROJECT, &NAME],
        )
        .await?;
    let root = fixture.checkout("checkout", PROJECT)?;

    let result = register(&fixture.writer(Some(HUB)), HUB, PROJECT, &root).await;

    assert!(matches!(result, Err(Error::SoftDeleted(_))), "{result:?}");
    assert_eq!(fixture.project(PROJECT).await?, Some((NAME.into(), true)));
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_missing_local_machine_is_missing_machine_context() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("checkout", PROJECT)?;

    let result = register(&fixture.writer(None), HUB, PROJECT, &root).await;

    assert!(
        matches!(result, Err(Error::MissingMachineContext(_))),
        "{result:?}"
    );
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_foreign_machine_claim_is_an_ownership_mismatch() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("checkout", PROJECT)?;

    let result = register(&fixture.writer(Some(HUB)), OTHER_MACHINE, PROJECT, &root).await;

    assert!(
        matches!(&result, Err(error @ Error::MachineOwnershipMismatch(_)) if error.is_runtime()),
        "{result:?}"
    );
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_second_clone_is_not_admitted_and_writes_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let first = fixture.checkout("first", PROJECT)?;
    let second = fixture.checkout("second", PROJECT)?;
    let writer = fixture.writer(Some(HUB));

    let registered = register(&writer, HUB, PROJECT, &first).await;
    let refused = register(&writer, HUB, PROJECT, &second).await;

    assert_eq!((registered, refused), (Ok(true), Ok(false)));
    assert_eq!(
        fixture.checkouts(PROJECT).await?,
        vec![(hub(), root_text(&first))]
    );
    Ok(())
}

#[tokio::test]
async fn a_checkout_free_project_is_not_admitted() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("checkout", CHECKOUT_FREE)?;

    let result = register(&fixture.writer(Some(HUB)), HUB, CHECKOUT_FREE, &root).await;

    assert_eq!(result, Ok(false));
    assert_eq!(fixture.checkouts(CHECKOUT_FREE).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_path_under_the_worktrees_root_is_admitted_without_a_write() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout_at(&fixture.home().join("worktrees/isolated"), PROJECT)?;

    let result = register(&fixture.writer(Some(HUB)), HUB, PROJECT, &root).await;

    assert_eq!(result, Ok(true));
    assert_eq!(fixture.project(PROJECT).await?, None);
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

/// The path-based isolation block stands in for Python's process-env session check, which
/// the native writer does not port (local_session_id is None).
#[tokio::test]
async fn a_registered_worktree_path_is_admitted_without_a_write() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("registered-worktree", PROJECT)?;
    let client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'cwd-marker-owner')",
            &[&OTHER_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path) \
             VALUES ($1, $2::text::uuid, $3::text::uuid, 'cwd-marker-isolated', $4)",
            &[&Uuid::new_v4(), &OTHER_PROJECT, &HUB, &root_text(&root)],
        )
        .await?;
    drop(client);

    let result = register(&fixture.writer(Some(HUB)), HUB, PROJECT, &root).await;

    assert_eq!(result, Ok(true));
    assert_eq!(fixture.project(PROJECT).await?, None);
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_marker_naming_another_project_is_a_marker_mismatch() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let root = fixture.checkout("checkout", OTHER_PROJECT)?;

    let result = register(&fixture.writer(Some(HUB)), HUB, PROJECT, &root).await;

    assert!(
        matches!(result, Err(Error::MarkerMismatch(_))),
        "{result:?}"
    );
    assert_eq!(fixture.project(PROJECT).await?, None);
    assert_eq!(fixture.checkouts(PROJECT).await?, vec![]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bound_extension_registers_on_the_home_machine() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    fs::write(fixture.home().join("machine_id"), format!("{HUB}\n"))?;
    let root = fixture.checkout("checkout", PROJECT)?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    let bound = extension(Arc::clone(&fixture.pool), &fixture.home()).await;

    let result = register(bound.0.as_ref(), HUB, PROJECT, &root).await;

    assert_eq!(result, Ok(true));
    assert_eq!(
        fixture.checkouts(PROJECT).await?,
        vec![(hub(), root_text(&root))]
    );
    assert!(
        fs::symlink_metadata(root.join("target"))?.is_symlink(),
        "the bound writer links the checkout's cargo target"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unresolvable_build_root_still_registers() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    fs::write(fixture.home().join("machine_id"), format!("{HUB}\n"))?;
    fixture
        .store_config("agent_build.build_root", "\"relative/build-root\"")
        .await?;
    let root = fixture.checkout("checkout", PROJECT)?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    let bound = extension(Arc::clone(&fixture.pool), &fixture.home()).await;

    let result = register(bound.0.as_ref(), HUB, PROJECT, &root).await;

    assert_eq!(result, Ok(true));
    assert_eq!(
        fixture.checkouts(PROJECT).await?,
        vec![(hub(), root_text(&root))]
    );
    assert!(
        fs::symlink_metadata(root.join("target")).is_err(),
        "an unresolvable build root skips only the cargo link"
    );
    Ok(())
}
