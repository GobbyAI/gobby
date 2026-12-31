use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_agents::effects::{
    CheckoutRead, CheckoutReadReply, CheckoutStatus, CheckoutStatusRequest, EffectFailure,
    InspectedCheckout, LocalCheckoutInspection, LocalRemovalSurface, LocalRemoveOutcome,
    LocalWorkspaceRemove, MachineEffects, MergeOutcome, RemoveOutcome, WorkspaceMerge,
    WorkspaceMode, WorkspaceRemove,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;
use uuid::Uuid;

use super::provider_capabilities::tests::migrated_database;
use super::{CohortPolicy, NativeContext, NativeEntry, NativeStop, Pool, registered};
use crate::agent_effects::AgentEffects;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::{
    AdmissionDeps, GroupOrigin, Registry, StepOutcome, registry::SegmentSpec, start, steps,
};

#[cfg(unix)]
mod checkout_admission;

const GROUP: &str = "expired-isolation-cleanup";
const EXPIRED_WORKTREES: &str = "expired-worktrees";
const EXPIRED_CLONES: &str = "expired-clones";
const REMOTE_EXPIRY: &str = "remote-workspace-expiry";
const MISSING_RECORDS: &str = "missing-isolation-records";
const RECONCILE: &str = "isolation-registry-reconcile";
const STEPS: [&str; 5] = [
    EXPIRED_WORKTREES,
    EXPIRED_CLONES,
    REMOTE_EXPIRY,
    MISSING_RECORDS,
    RECONCILE,
];
const DEPLOYMENT: &str = "hourly-isolation-fixture";
const PROJECT_NAME: &str = "hourly-isolation-test";

fn entry(step: &str) -> Result<&'static NativeEntry> {
    registered()
        .find(|entry| entry.group == GROUP && entry.step == step)
        .with_context(|| format!("native registration missing for {step}"))
}

#[test]
fn hourly_steps_bind_as_one_dormant_row_in_python_order() -> Result<()> {
    let row = steps::groups()
        .into_iter()
        .find(|row| row.group == GROUP)
        .context("missing worker row")?;
    let [SegmentSpec::Python { steps: original }] = row.segments.as_slice() else {
        anyhow::bail!("expected one worker-owned Python segment");
    };
    assert_eq!(
        original.iter().map(String::as_str).collect::<Vec<_>>(),
        STEPS
    );

    let entries = registered()
        .filter(|entry| entry.group == GROUP)
        .collect::<Vec<_>>();
    assert_eq!(
        entries.iter().map(|entry| entry.step).collect::<Vec<_>>(),
        STEPS
    );
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    };
    for entry in entries {
        assert_eq!(entry.family, Some("agents"));
        assert!(entry.spec.is_none());
        assert_eq!(entry.hub_only, row.hub_only);
        assert_eq!(entry.cohort, Some(CohortPolicy::AtomicRow));
        let cut = entry.cut.context("hourly step must have an owner cut")?;
        assert_eq!(cut.id, "CP-WAVE2-CUT");
        assert!(!(cut.active)(cut.id, &context));
        assert_eq!(steps::python_rule(GROUP, entry.step), (true, "pass"));
    }
    Ok(())
}

struct Fixture {
    database: RunDatabase,
    _root: TempDir,
    pool: Arc<Pool>,
    family: FamilyContext,
    fence: WriteFence,
    project: Uuid,
    machine: Uuid,
    home: PathBuf,
    source: PathBuf,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_effects(None).await
    }

    async fn with_effects(effects: Option<Arc<dyn MachineEffects>>) -> Result<Self> {
        let database = tokio::task::spawn_blocking(migrated_database).await??;
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let home = root_path.join("gobby-home");
        let source = root_path.join("source");
        fs::create_dir(&home)?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 6,
                application_name: "gobby-gdaemon-hourly-isolation-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )?);
        let project = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let owner = Uuid::new_v4();
        fs::write(home.join("machine_id"), machine.to_string())?;
        let conn = pool.get().await?;
        conn.execute(
            "INSERT INTO deployment_runtime
                 (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
        conn.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'hourly-isolation@example.test', 'Fixture', 'fixture')",
            &[&owner],
        )
        .await?;
        conn.execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ($1, 'hourly-isolation-host', $2)",
            &[&machine, &owner],
        )
        .await?;
        conn.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project, &PROJECT_NAME],
        )
        .await?;
        drop(conn);
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.rebind_fence(fence.clone());
        let mut extensions = Extensions::default();
        let effects = effects
            .unwrap_or_else(|| Arc::new(AgentEffects::new(home.clone(), None, pool.clone())));
        extensions.insert(effects);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool.clone()),
            config,
            home: home.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            database,
            _root: root,
            pool,
            family,
            fence,
            project,
            machine,
            home,
            source,
        })
    }

    async fn source_checkout(&self) -> Result<()> {
        fs::create_dir(&self.source)?;
        git(&self.source, &["init", "--initial-branch=main"])?;
        fs::write(self.source.join("tracked.txt"), "retained on main\n")?;
        git(&self.source, &["add", "tracked.txt"])?;
        git(&self.source, &["commit", "-m", "base fixture"])?;
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
                &[&self.machine, &self.project, &path(&self.source)?],
            )
            .await?;
        Ok(())
    }

    fn checkout(&self, kind: Kind, branch: &str) -> Result<PathBuf> {
        let parent = self.home.join(kind.directory()).join(PROJECT_NAME);
        fs::create_dir_all(&parent)?;
        let checkout = parent.join(branch);
        match kind {
            Kind::Worktree => git(
                &self.source,
                &["worktree", "add", "-b", branch, path(&checkout)?],
            )?,
            Kind::Clone => {
                git(
                    &self.source,
                    &["clone", "--local", path(&self.source)?, path(&checkout)?],
                )?;
                git(&checkout, &["switch", "-c", branch])?;
            }
        }
        Ok(checkout)
    }

    async fn register_expired(&self, kind: Kind, branch: &str, checkout: &Path) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let (target_column, target_value) = match kind {
            Kind::Worktree => (", cleanup_target_branch", ", 'main'"),
            Kind::Clone => ("", ""),
        };
        let query = format!(
            "INSERT INTO {} (id, project_id, machine_id, branch_name, {}, base_branch,
                             status, cleanup_after{target_column})
             VALUES ($1, $2, $3, $4, $5, 'main', 'merged', '2020-01-01T00:00:00+00:00'{target_value})",
            kind.directory(),
            kind.path_column(),
        );
        self.pool
            .get()
            .await?
            .execute(
                &query,
                &[&id, &self.project, &self.machine, &branch, &path(checkout)?],
            )
            .await?;
        Ok(id)
    }

    async fn rows(&self, kind: Kind) -> Result<BTreeSet<Uuid>> {
        let sql = format!("SELECT id FROM {} WHERE project_id = $1", kind.directory());
        Ok(self
            .pool
            .get()
            .await?
            .query(&sql, &[&self.project])
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    }

    async fn remote_machine(&self) -> Result<Uuid> {
        let remote = Uuid::new_v4();
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             SELECT $1, 'hourly-remote-fixture', owner_user_id FROM machines WHERE id = $2",
            &[&remote, &self.machine],
        )
        .await?;
        conn.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&remote, &self.project, &path(&self.source)?],
        )
        .await?;
        Ok(remote)
    }

    async fn move_to_machine(&self, kind: Kind, id: Uuid, machine: Uuid) -> Result<()> {
        let sql = format!(
            "UPDATE {} SET machine_id = $2 WHERE id = $1",
            kind.directory()
        );
        self.pool
            .get()
            .await?
            .execute(&sql, &[&id, &machine])
            .await?;
        Ok(())
    }

    async fn session_in(
        &self,
        machine: Uuid,
        workspace: &Path,
        status: &str,
        sequence: i32,
    ) -> Result<Uuid> {
        let session = Uuid::new_v4();
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, source, status,
                                   workspace_path, seq_num)
             VALUES ($1, $2, $3, $4, 'codex', $5, $6, $7)",
                &[
                    &session,
                    &session.to_string(),
                    &machine,
                    &self.project,
                    &status,
                    &path(workspace)?,
                    &sequence,
                ],
            )
            .await?;
        Ok(session)
    }

    fn bind(&self, step: &str) -> Result<Arc<dyn super::NativeStep>> {
        Ok((entry(step)?.construct)(&NativeContext {
            database_url: self.database.url(),
            home: &self.home,
            fence: Some(&self.fence),
            family: Some(&self.family),
            native_families: None,
            clock: None,
        })?)
    }

    async fn run(&self, step: &str) -> Result<()> {
        let native = self.bind(step)?;
        let (_stop, receiver) = watch::channel(false);
        let outcome = native.run(NativeStop(receiver)).await;
        ensure!(outcome.ok, "{step} failed: {:?}", outcome.error);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Worktree,
    Clone,
}

impl Kind {
    fn directory(self) -> &'static str {
        match self {
            Self::Worktree => "worktrees",
            Self::Clone => "clones",
        }
    }

    fn path_column(self) -> &'static str {
        match self {
            Self::Worktree => "worktree_path",
            Self::Clone => "clone_path",
        }
    }
}

fn path(path: &Path) -> Result<&str> {
    path.to_str().context("fixture path must be UTF-8")
}

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(root)
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
        ])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "fixture Git operation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn two_iterations_replay_the_recorded_isolation_case() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/periodic/cases/isolation.json"
    ))?;
    let case = &cases["groups"][GROUP];
    let present = fixture.home.join("present");
    let absent = fixture.home.join("absent");
    fs::create_dir(&present)?;
    let retained = present.join("kept.txt");
    fs::write(&retained, "retained fixture file")?;
    let conn = fixture.pool.get().await?;
    for statement in case["seed"].as_array().context("case seed")? {
        let query = statement
            .as_str()
            .context("seed statement")?
            .replace("%(project_id)s", "$1")
            .replace("%(machine_id)s", "$2")
            .replace("%(present_path)s", "$3")
            .replace("%(absent_path)s", "$4");
        conn.execute(
            &query,
            &[
                &fixture.project,
                &fixture.machine,
                &path(&present)?,
                &path(&absent)?,
            ],
        )
        .await?;
    }
    drop(conn);
    let present_clone = Uuid::parse_str("2a000000-0000-4000-8000-000000000002")?;
    let present_worktree = Uuid::parse_str("2b000000-0000-4000-8000-000000000002")?;

    for _ in 0..2 {
        for step in STEPS {
            fixture.run(step).await?;
        }
        assert_eq!(
            fixture.rows(Kind::Clone).await?,
            BTreeSet::from([present_clone])
        );
        assert_eq!(
            fixture.rows(Kind::Worktree).await?,
            BTreeSet::from([present_worktree])
        );
        assert_eq!(fs::read_to_string(&retained)?, "retained fixture file");
        assert!(!absent.exists());
    }
    Ok(())
}

async fn unproven_checkout_results(
    kind: Kind,
    step: &str,
) -> Result<(Vec<PathBuf>, Vec<(PathBuf, LocalRemoveOutcome)>)> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let safe = fixture.checkout(kind, "safe")?;
    let dirty = fixture.checkout(kind, "dirty")?;
    let untracked = fixture.checkout(kind, "untracked")?;
    let ignored = fixture.checkout(kind, "ignored")?;
    let unmerged = fixture.checkout(kind, "unmerged")?;
    let unreadable = fixture
        .home
        .join(kind.directory())
        .join(PROJECT_NAME)
        .join("unreadable");
    fs::create_dir(&unreadable)?;
    fs::write(unreadable.join("unknown-data.txt"), "opaque fixture data")?;
    fs::write(dirty.join("tracked.txt"), "uncommitted change")?;
    fs::write(untracked.join("untracked.txt"), "untracked change")?;
    let exclude = match kind {
        Kind::Worktree => fixture.source.join(".git/info/exclude"),
        Kind::Clone => ignored.join(".git/info/exclude"),
    };
    fs::write(exclude, "private-notes.txt\n")?;
    let notes = ignored.join("private-notes.txt");
    fs::write(&notes, "private checkout notes")?;
    git(&ignored, &["check-ignore", "private-notes.txt"])?;
    fs::write(unmerged.join("tracked.txt"), "only in this checkout")?;
    git(&unmerged, &["commit", "-am", "unmerged fixture commit"])?;
    fixture.register_expired(kind, "safe", &safe).await?;
    let mut keep = BTreeSet::from([
        fixture.register_expired(kind, "dirty", &dirty).await?,
        fixture
            .register_expired(kind, "untracked", &untracked)
            .await?,
        fixture.register_expired(kind, "ignored", &ignored).await?,
        fixture
            .register_expired(kind, "unmerged", &unmerged)
            .await?,
        fixture
            .register_expired(kind, "unreadable", &unreadable)
            .await?,
        fixture
            .register_expired(kind, "main", &fixture.source)
            .await?,
    ]);
    let mut additional = Vec::new();
    match kind {
        Kind::Worktree => {
            let detached = fixture.checkout(kind, "detached-head")?;
            git(&detached, &["switch", "--detach"])?;
            fs::write(detached.join("tracked.txt"), "only in the detached HEAD")?;
            git(&detached, &["commit", "-am", "detached fixture commit"])?;
            keep.insert(
                fixture
                    .register_expired(kind, "detached-head", &detached)
                    .await?,
            );
            additional.push(detached);
        }
        Kind::Clone => {
            let stashed = fixture.checkout(kind, "stashed")?;
            fs::write(stashed.join("tracked.txt"), "only in the stash")?;
            git(&stashed, &["stash", "push", "-m", "fixture stash"])?;
            keep.insert(fixture.register_expired(kind, "stashed", &stashed).await?);
            additional.push(stashed);

            let other_branch = fixture.checkout(kind, "clean-current-branch")?;
            git(&other_branch, &["switch", "-c", "clone-only-branch"])?;
            fs::write(
                other_branch.join("tracked.txt"),
                "only on the second local branch",
            )?;
            git(
                &other_branch,
                &["commit", "-am", "clone-only fixture commit"],
            )?;
            git(&other_branch, &["switch", "clean-current-branch"])?;
            keep.insert(
                fixture
                    .register_expired(kind, "clean-current-branch", &other_branch)
                    .await?,
            );
            additional.push(other_branch);

            #[cfg(unix)]
            {
                let configured = fixture.checkout(kind, "configured-filter")?;
                let marker = fixture.home.join("expiry-filter-ran");
                let helper = fixture.home.join("expiry-filter.sh");
                fs::write(
                    &helper,
                    format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
                )?;
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
                git(
                    &configured,
                    &["config", "filter.fixture.clean", path(&helper)?],
                )?;
                fs::write(
                    configured.join(".gitattributes"),
                    "tracked.txt filter=fixture\n",
                )?;
                fs::write(configured.join("tracked.txt"), "uncommitted filter witness")?;
                keep.insert(
                    fixture
                        .register_expired(kind, "configured-filter", &configured)
                        .await?,
                );
                additional.push(configured);
            }

            let grafted = fixture.checkout(kind, "grafted-history")?;
            fs::write(
                grafted.join(".git/info/grafts"),
                fs::read(fixture.source.join(".git/refs/heads/main"))?,
            )?;
            keep.insert(
                fixture
                    .register_expired(kind, "grafted-history", &grafted)
                    .await?,
            );
            additional.push(grafted);
        }
    }

    let native = fixture.bind(step)?;
    let (_stop, receiver) = watch::channel(false);
    let outcome = native.run(NativeStop(receiver)).await;
    ensure!(outcome.ok, "{step} failed: {:?}", outcome.error);
    assert!(
        !safe.exists(),
        "{step} must remove the checkout whose work is retained"
    );
    assert_eq!(outcome.count, Some(1));
    assert_eq!(
        fs::read_to_string(&notes).context("ignored checkout notes must survive expiry")?,
        "private checkout notes"
    );
    assert!(!fixture.home.join("expiry-filter-ran").exists());
    let removed = [
        &dirty,
        &untracked,
        &ignored,
        &unmerged,
        &unreadable,
        &fixture.source,
    ]
    .into_iter()
    .chain(&additional)
    .filter(|checkout| !checkout.is_dir())
    .cloned()
    .collect();
    assert_eq!(fixture.rows(kind).await?, keep);
    let effects = fixture
        .family
        .extension::<Arc<dyn MachineEffects>>()
        .context("fixture checkout effects")?;
    let mode = match kind {
        Kind::Worktree => WorkspaceMode::Worktree,
        Kind::Clone => WorkspaceMode::Clone,
    };
    let mut refusals = Vec::new();
    // Observe the expiry proof independently of the existing Git removal checks.
    for checkout in [&dirty, &ignored, &unmerged].into_iter().chain(&additional) {
        let outcome = effects
            .local_workspace_remove(LocalWorkspaceRemove {
                project_id: fixture.project,
                mode,
                path: checkout.clone(),
                branch_name: checkout
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned),
                source_root: fixture.source.clone(),
                base_branch: Some("main".into()),
                force: false,
                force_delete_branch: false,
                merged_into: matches!(kind, Kind::Worktree).then(|| "main".into()),
                surface: LocalRemovalSurface::HourlyExpiry,
                leaving_session: None,
                #[cfg(unix)]
                admission: None,
            })
            .await;
        refusals.push((checkout.clone(), outcome));
    }
    assert!(!fixture.home.join("expiry-filter-ran").exists());
    Ok((removed, refusals))
}

#[tokio::test]
async fn expired_worktrees_keep_unproven_work_and_remove_the_safe_checkout() -> Result<()> {
    let (removed, refusals) = unproven_checkout_results(Kind::Worktree, EXPIRED_WORKTREES).await?;
    assert!(
        removed.is_empty(),
        "unproven worktrees were deleted: {removed:?}"
    );
    for (path, outcome) in refusals {
        let (expected_code, expected_dirty) = match path.file_name().and_then(|name| name.to_str())
        {
            Some("dirty" | "ignored") => (None, true),
            Some("unmerged" | "detached-head") => (Some("branch_not_merged_into_target"), false),
            _ => panic!("unexpected worktree fixture: {}", path.display()),
        };
        assert!(
            matches!(&outcome, LocalRemoveOutcome::Refused {
                error_code,
                uncommitted_changes,
                ..
            } if error_code.as_deref() == expected_code && *uncommitted_changes == expected_dirty),
            "{}: expected code {expected_code:?}, uncommitted changes {expected_dirty}, got {outcome:?}",
            path.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn expired_clones_keep_unproven_work_and_remove_the_safe_checkout() -> Result<()> {
    let (removed, refusals) = unproven_checkout_results(Kind::Clone, EXPIRED_CLONES).await?;
    assert!(
        removed.is_empty(),
        "unproven clones were deleted: {removed:?}"
    );
    for (path, outcome) in refusals {
        assert!(
            matches!(&outcome, LocalRemoveOutcome::Refused { error_code: Some(code), .. }
                if code == "checkout_expiry_unproven"),
            "{}: {outcome:?}",
            path.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn expired_clones_need_a_local_base_and_this_machine() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let kind = Kind::Clone;

    let safe = fixture.checkout(kind, "retained-in-parent")?;
    fixture
        .register_expired(kind, "retained-in-parent", &safe)
        .await?;
    let mut keep = BTreeSet::new();
    let mut kept = Vec::new();
    for (branch, base) in [
        ("missing-base", "branch-that-does-not-exist"),
        ("remote-base", "origin/main"),
    ] {
        let checkout = fixture.checkout(kind, branch)?;
        let id = fixture.register_expired(kind, branch, &checkout).await?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE clones SET base_branch=$2 WHERE id=$1",
                &[&id, &base],
            )
            .await?;
        keep.insert(id);
        kept.push(checkout);
    }

    let remote = fixture.checkout(kind, "other-machine")?;
    let remote_id = fixture
        .register_expired(kind, "other-machine", &remote)
        .await?;
    fixture
        .move_to_machine(kind, remote_id, fixture.remote_machine().await?)
        .await?;
    keep.insert(remote_id);
    kept.push(remote);

    fixture.run(EXPIRED_CLONES).await?;
    assert!(
        !safe.exists(),
        "remove the clean clone with HEAD retained in the parent"
    );
    assert_eq!(fixture.rows(kind).await?, keep);
    for checkout in kept {
        assert!(checkout.is_dir(), "{} was deleted", checkout.display());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn local_expiry_never_removes_a_symlink_or_outside_checkout() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let safe = fixture.checkout(Kind::Worktree, "safe-path")?;
    let outside = fixture.source.with_file_name("outside");
    let outside_link_target = fixture.source.with_file_name("outside-link-target");
    git(
        &fixture.source,
        &["worktree", "add", "-b", "outside", path(&outside)?],
    )?;
    git(
        &fixture.source,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            path(&outside_link_target)?,
        ],
    )?;
    let linked = safe.with_file_name("linked");
    std::os::unix::fs::symlink(&outside_link_target, &linked)?;
    fixture
        .register_expired(Kind::Worktree, "safe-path", &safe)
        .await?;
    let outside_id = fixture
        .register_expired(Kind::Worktree, "outside", &outside)
        .await?;
    let linked_id = fixture
        .register_expired(Kind::Worktree, "linked", &linked)
        .await?;

    fixture.run(EXPIRED_WORKTREES).await?;

    assert!(!safe.exists());
    assert!(outside.join("tracked.txt").is_file());
    assert!(outside_link_target.join("tracked.txt").is_file());
    assert!(linked.symlink_metadata()?.is_symlink());
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([outside_id, linked_id])
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reconciliation_adopts_managed_checkouts_once_without_touching_files() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let existing = fixture.checkout(Kind::Worktree, "existing")?;
    let adopted_worktree = fixture.checkout(Kind::Worktree, "adopt-worktree")?;
    let adopted_clone = fixture.checkout(Kind::Clone, "adopt-clone")?;
    let outside = fixture.source.with_file_name("outside-reconcile");
    git(
        &fixture.source,
        &["clone", "--local", path(&fixture.source)?, path(&outside)?],
    )?;
    let symlink = adopted_clone.with_file_name("outside-link");
    std::os::unix::fs::symlink(&outside, &symlink)?;
    let existing_id = fixture
        .register_expired(Kind::Worktree, "existing", &existing)
        .await?;
    let existing_base = "1111111111111111111111111111111111111111";
    ensure!(
        fixture.database.name().is_some(),
        "expected a disposable reconciliation database"
    );
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        connect_readwrite_without_grant(&url)?
            .batch_execute("ALTER TABLE worktrees ADD COLUMN IF NOT EXISTS base_commit_sha text")?;
        Ok(())
    })
    .await??;
    let conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE worktrees SET base_commit_sha=$2 WHERE id=$1",
        &[&existing_id, &existing_base],
    )
    .await?;
    drop(conn);
    let files = [&existing, &adopted_worktree, &adopted_clone, &outside];
    let original = files
        .iter()
        .map(|checkout| fs::read(checkout.join("tracked.txt")))
        .collect::<std::io::Result<Vec<_>>>()?;

    fixture.run(RECONCILE).await?;
    let worktrees = fixture.rows(Kind::Worktree).await?;
    let clones = fixture.rows(Kind::Clone).await?;
    fixture.run(RECONCILE).await?;

    assert_eq!(worktrees.len(), 2);
    assert!(worktrees.contains(&existing_id));
    assert_eq!(clones.len(), 1);
    assert_eq!(fixture.rows(Kind::Worktree).await?, worktrees);
    assert_eq!(fixture.rows(Kind::Clone).await?, clones);
    let conn = fixture.pool.get().await?;
    let registered_clone_path: String = conn
        .query_one(
            "SELECT clone_path FROM clones WHERE project_id = $1",
            &[&fixture.project],
        )
        .await?
        .get(0);
    let registered = conn
        .query_one(
            "SELECT worktree_path, base_commit_sha FROM worktrees WHERE project_id = $1 AND id <> $2",
            &[&fixture.project, &existing_id],
        )
        .await?;
    let existing = conn
        .query_one(
            "SELECT status, base_commit_sha FROM worktrees WHERE id = $1",
            &[&existing_id],
        )
        .await?;
    assert_eq!(registered_clone_path, path(&adopted_clone)?);
    assert_eq!(registered.get::<_, String>(0), path(&adopted_worktree)?);
    assert_eq!(registered.get::<_, Option<String>>(1), None);
    assert_eq!(existing.get::<_, String>(0), "merged");
    assert_eq!(
        existing.get::<_, Option<String>>(1).as_deref(),
        Some(existing_base)
    );
    for (checkout, before) in files.into_iter().zip(original) {
        assert_eq!(fs::read(checkout.join("tracked.txt"))?, before);
    }
    assert!(symlink.symlink_metadata()?.is_symlink());
    Ok(())
}

#[tokio::test]
async fn lost_lease_keeps_checkouts_and_a_current_lease_can_remove_them() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "lease-safe")?;
    let id = fixture
        .register_expired(Kind::Worktree, "lease-safe", &checkout)
        .await?;
    let lost = fixture.bind(EXPIRED_WORKTREES)?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let (_stop, receiver) = watch::channel(false);
    let outcome = lost.run(NativeStop(receiver)).await;
    assert!(!outcome.ok);
    assert!(checkout.is_dir());
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));

    let fence = WriteFence::new(DEPLOYMENT, 2);
    fixture.pool.rebind_fence(fence.clone());
    let fixture = Fixture { fence, ..fixture };
    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(!checkout.exists());
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn hourly_expiry_keeps_legacy_worktree_with_unknown_target() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "legacy-unknown")?;
    let id = fixture
        .register_expired(Kind::Worktree, "legacy-unknown", &checkout)
        .await?;
    let conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE worktrees SET cleanup_target_branch=NULL WHERE id=$1",
        &[&id],
    )
    .await?;

    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(checkout.is_dir());
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    conn.execute(
        "UPDATE worktrees SET cleanup_target_branch='main' WHERE id=$1",
        &[&id],
    )
    .await?;
    drop(conn);
    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(!checkout.exists());
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_removes_worktree_merged_only_into_the_recorded_landing_branch() -> Result<()>
{
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "train-member")?;
    git(
        &checkout,
        &["commit", "--allow-empty", "-m", "landed only on the train"],
    )?;
    git(&fixture.source, &["branch", "train", "train-member"])?;
    assert!(
        git(
            &fixture.source,
            &["merge-base", "--is-ancestor", "train-member", "HEAD"],
        )
        .is_err()
    );
    assert!(
        git(
            &fixture.source,
            &["rev-parse", "--verify", "train-member@{upstream}"],
        )
        .is_err()
    );
    let id = fixture
        .register_expired(Kind::Worktree, "train-member", &checkout)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET cleanup_target_branch='train' WHERE id=$1",
            &[&id],
        )
        .await?;

    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(!checkout.exists());
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    assert!(
        git(
            &fixture.source,
            &["show-ref", "--verify", "--quiet", "refs/heads/train-member"],
        )
        .is_err()
    );
    git(
        &fixture.source,
        &["show-ref", "--verify", "--quiet", "refs/heads/train"],
    )?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_keeps_a_worktree_when_its_branch_is_the_landing_target() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "landing-itself")?;
    let id = fixture
        .register_expired(Kind::Worktree, "landing-itself", &checkout)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET cleanup_target_branch='landing-itself' WHERE id=$1",
            &[&id],
        )
        .await?;

    fixture.run(EXPIRED_WORKTREES).await?;

    assert!(checkout.exists());
    assert_eq!(fixture.rows(Kind::Worktree).await?.len(), 1);
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/landing-itself",
        ],
    )?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_keeps_a_worktree_when_the_landing_target_is_already_symbolic() -> Result<()>
{
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "member-before-symbolic")?;
    let id = fixture
        .register_expired(Kind::Worktree, "member-before-symbolic", &checkout)
        .await?;
    git(
        &fixture.source,
        &[
            "symbolic-ref",
            "refs/heads/symbolic-train",
            "refs/heads/main",
        ],
    )?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET cleanup_target_branch='symbolic-train' WHERE id=$1",
            &[&id],
        )
        .await?;

    fixture.run(EXPIRED_WORKTREES).await?;

    assert!(checkout.exists());
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    git(
        &fixture.source,
        &["symbolic-ref", "refs/heads/symbolic-train"],
    )?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_keeps_a_worktree_with_a_live_process_in_its_descendant() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "busy-due")?;
    let id = fixture
        .register_expired(Kind::Worktree, "busy-due", &checkout)
        .await?;
    let target = fixture
        .home
        .join("cache/sandbox/cargo-target")
        .join(crate::nodes::agents::sandbox::checkout_component(&checkout));
    fs::create_dir_all(&target)?;
    let (descendant, mut child) = spawn_descendant_cwd(&checkout)?;
    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(child.try_wait()?.is_none());
    assert!(descendant.is_dir());
    assert!(target.is_dir());
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));

    child.kill().await?;
    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(!checkout.exists());
    assert!(!target.exists());
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_keeps_a_clone_with_a_live_process_in_its_descendant() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Clone, "busy-due")?;
    let id = fixture
        .register_expired(Kind::Clone, "busy-due", &checkout)
        .await?;
    let (descendant, mut child) = spawn_descendant_cwd(&checkout)?;
    let effects = fixture
        .family
        .extension::<Arc<dyn MachineEffects>>()
        .context("fixture checkout effects")?;
    fixture.run(EXPIRED_CLONES).await?;
    // The periodic step hides the reason, so ask the deletion effect for it.
    let outcome = effects
        .local_workspace_remove(clone_expiry_request(&fixture, "busy-due", &checkout))
        .await;
    assert!(
        matches!(&outcome,
        LocalRemoveOutcome::Refused { error_code: Some(code), .. } if code == "worktree_in_use"),
        "{outcome:?}"
    );
    assert!(descendant.is_dir());
    assert_eq!(fixture.rows(Kind::Clone).await?, BTreeSet::from([id]));

    child.kill().await?;
    fixture.run(EXPIRED_CLONES).await?;
    assert!(!checkout.exists());
    assert!(fixture.rows(Kind::Clone).await?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hourly_expiry_keeps_a_clone_that_left_its_recorded_branch() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let switched = fixture.checkout(Kind::Clone, "switched")?;
    git(&switched, &["switch", "-c", "another-branch"])?;
    let detached = fixture.checkout(Kind::Clone, "detached")?;
    git(&detached, &["switch", "--detach"])?;
    let keep = BTreeSet::from([
        fixture
            .register_expired(Kind::Clone, "switched", &switched)
            .await?,
        fixture
            .register_expired(Kind::Clone, "detached", &detached)
            .await?,
    ]);
    let effects = fixture
        .family
        .extension::<Arc<dyn MachineEffects>>()
        .context("fixture checkout effects")?;

    fixture.run(EXPIRED_CLONES).await?;
    assert_eq!(fixture.rows(Kind::Clone).await?, keep);
    for (branch, checkout) in [("switched", &switched), ("detached", &detached)] {
        let outcome = effects
            .local_workspace_remove(clone_expiry_request(&fixture, branch, checkout))
            .await;
        assert!(
            matches!(&outcome, LocalRemoveOutcome::Refused { error_code: Some(code), .. }
                if code == "checkout_expiry_unproven"),
            "{branch}: {outcome:?}"
        );
        assert!(checkout.is_dir());
    }
    Ok(())
}

#[cfg(unix)]
fn clone_expiry_request(fixture: &Fixture, branch: &str, checkout: &Path) -> LocalWorkspaceRemove {
    LocalWorkspaceRemove {
        project_id: fixture.project,
        mode: WorkspaceMode::Clone,
        path: checkout.to_owned(),
        branch_name: Some(branch.into()),
        source_root: fixture.source.clone(),
        base_branch: Some("main".into()),
        force: false,
        force_delete_branch: false,
        merged_into: None,
        surface: LocalRemovalSurface::HourlyExpiry,
        leaving_session: None,
        admission: None,
    }
}

#[cfg(unix)]
fn spawn_descendant_cwd(checkout: &Path) -> Result<(PathBuf, tokio::process::Child)> {
    let descendant = checkout.join("process-cwd");
    std::fs::create_dir(&descendant)?;
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .current_dir(&descendant)
        .kill_on_drop(true)
        .spawn()?;
    Ok((descendant, child))
}

#[tokio::test]
async fn hourly_expiry_keeps_a_python_reactivated_worktree_with_a_stale_target() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "reactivated")?;
    let id = fixture
        .register_expired(Kind::Worktree, "reactivated", &checkout)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET cleanup_target_branch='main' WHERE id=$1",
            &[&id],
        )
        .await?;
    let python = tokio::process::Command::new("uv")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .env("GOBBY_HOME", &fixture.home)
        .env("DATABASE_URL", fixture.database.url())
        .args([
            "run",
            "--no-sync",
            "--offline",
            "python",
            "-c",
            r"
import os
import sys

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.worktrees import LocalWorktreeManager

db = PostgresHubDatabase(os.environ['DATABASE_URL'], runtime_role='gobby_daemon_runtime')
try:
    db.open()
    row = LocalWorktreeManager(db).update(sys.argv[1], status='active')
    assert row is not None and row.status == 'active'
finally:
    db.close()
",
        ])
        .arg(id.to_string())
        .output()
        .await?;
    assert!(
        python.status.success(),
        "Python reactivation {}",
        python.status
    );

    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(checkout.is_dir());
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT status, cleanup_target_branch FROM worktrees WHERE id=$1",
            &[&id],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "active");
    assert_eq!(row.get::<_, String>(1), "main");
    Ok(())
}

#[tokio::test]
async fn expiry_pages_past_fifty_refused_worktrees() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let eligible = fixture.checkout(Kind::Worktree, "eligible")?;
    let eligible_id = fixture
        .register_expired(Kind::Worktree, "eligible", &eligible)
        .await?;
    let parent = eligible.parent().context("managed worktree parent")?;
    let mut kept = BTreeSet::new();
    for index in 0..50 {
        let branch = format!("refused-{index}");
        let checkout = parent.join(&branch);
        fs::create_dir(&checkout)?;
        fs::write(checkout.join("keep.txt"), "keep this unproven directory")?;
        kept.insert(
            fixture
                .register_expired(Kind::Worktree, &branch, &checkout)
                .await?,
        );
    }
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET cleanup_after = '2021-01-01T00:00:00+00:00' WHERE id = $1",
            &[&eligible_id],
        )
        .await?;

    fixture.run(EXPIRED_WORKTREES).await?;

    assert!(
        !eligible.exists(),
        "the second page's eligible checkout survived"
    );
    assert_eq!(fixture.rows(Kind::Worktree).await?, kept);
    for index in 0..50 {
        assert!(parent.join(format!("refused-{index}/keep.txt")).is_file());
    }
    Ok(())
}

#[tokio::test]
async fn expiry_continues_after_one_candidate_statement_is_cancelled() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let blocked = fixture.checkout(Kind::Worktree, "admission-timeout")?;
    let eligible = fixture.checkout(Kind::Worktree, "after-timeout")?;
    let blocked_id = fixture
        .register_expired(Kind::Worktree, "admission-timeout", &blocked)
        .await?;
    fixture
        .register_expired(Kind::Worktree, "after-timeout", &eligible)
        .await?;
    let mut conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE worktrees SET cleanup_after = '2019-01-01T00:00:00+00:00' WHERE id = $1",
        &[&blocked_id],
    )
    .await?;
    let barrier = conn.transaction().await?;
    barrier
        .query_one(
            "SELECT id FROM worktrees WHERE id = $1 FOR UPDATE",
            &[&blocked_id],
        )
        .await?;
    let blocker: i32 = barrier
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let (observer, connection) =
        tokio_postgres::connect(fixture.database.url(), tokio_postgres::NoTls).await?;
    tokio::pin!(connection);

    // A PostgreSQL statement timeout uses the same SQLSTATE as an explicit cancellation.
    // Cancel the fixture's blocked admission query without waiting for a wall-clock timeout.
    // Observe it outside the locking transaction so each poll sees current activity.
    // Use the fixture login directly because the runtime role cannot signal this test backend.
    let cancel_blocked_query = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(waiter) = observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                     AND application_name = 'gobby-gdaemon-hourly-isolation-test'
                     AND $1 = ANY(pg_blocking_pids(pid))",
                    &[&blocker],
                )
                .await?
            {
                let pid = waiter.get::<_, i32>(0);
                let cancelled = observer
                    .query_one("SELECT pg_cancel_backend($1)", &[&pid])
                    .await?
                    .get::<_, bool>(0);
                ensure!(cancelled, "cancel the fixture's candidate recheck");
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    let expiry = fixture.run(EXPIRED_WORKTREES);
    tokio::pin!(expiry);
    tokio::select! {
        result = &mut connection => {
            result.context("observe candidate admission")?;
            anyhow::bail!("candidate observer disconnected before cancellation");
        }
        result = &mut expiry => {
            result?;
            anyhow::bail!("expiry finished before reaching the blocked checkout");
        }
        result = cancel_blocked_query => result.context("wait for candidate admission")??,
    }
    barrier.commit().await?;
    expiry.await?;

    assert!(blocked.join("tracked.txt").is_file());
    assert!(
        !eligible.exists(),
        "checkout after the cancelled row survived"
    );
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([blocked_id])
    );
    Ok(())
}

#[tokio::test]
async fn missing_cleanup_continues_after_a_database_error_for_one_row() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let blocked = fixture.home.join("blocked-absent");
    let eligible = fixture.home.join("eligible-absent");
    let blocked_id = fixture
        .register_expired(Kind::Worktree, "blocked-absent", &blocked)
        .await?;
    let eligible_id = fixture
        .register_expired(Kind::Worktree, "eligible-absent", &eligible)
        .await?;
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut admin = connect_readwrite_without_grant(&url)?;
        admin.batch_execute(
            "CREATE TABLE isolation_delete_block (id uuid REFERENCES worktrees(id))",
        )?;
        admin.execute(
            "INSERT INTO isolation_delete_block (id) VALUES ($1)",
            &[&blocked_id],
        )?;
        admin.execute(
            "UPDATE worktrees SET created_at = '2020-01-01T00:00:00+00:00' WHERE id = $1",
            &[&eligible_id],
        )?;
        Ok(())
    })
    .await??;

    fixture.run(MISSING_RECORDS).await?;

    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([blocked_id])
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn absent_checkout_with_preserved_branch_keeps_its_registry_and_targets() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "partial-expiry")?;
    let id = fixture
        .register_expired(Kind::Worktree, "partial-expiry", &checkout)
        .await?;
    let target = fixture
        .home
        .join("cache/sandbox/cargo-target")
        .join(crate::nodes::agents::sandbox::checkout_component(&checkout));
    fs::create_dir_all(&target)?;
    fs::write(target.join("keep"), b"partial expiry")?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    assert!(!checkout.exists());

    fixture.run(EXPIRED_WORKTREES).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    assert!(target.join("keep").is_file());
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/partial-expiry"],
    )?;

    git(&fixture.source, &["branch", "-d", "partial-expiry"])?;
    fixture.run(MISSING_RECORDS).await?;
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    assert!(!target.exists());
    Ok(())
}

#[tokio::test]
async fn missing_cleanup_keeps_worktree_when_source_checkout_is_unknown_or_invalid() -> Result<()> {
    let fixture = Fixture::new().await?;
    let checkout = fixture.home.join("missing-source");
    let id = fixture
        .register_expired(Kind::Worktree, "missing-source", &checkout)
        .await?;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));

    fixture.source_checkout().await?;
    fs::rename(
        fixture.source.join(".git"),
        fixture.source.join("unavailable"),
    )?;
    let parent = fixture.source.parent().context("source parent")?;
    git(parent, &["init", "--initial-branch=main"])?;
    git(
        parent,
        &["commit", "--allow-empty", "-m", "unrelated parent"],
    )?;
    git(&fixture.source, &["rev-parse", "--show-toplevel"])?;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    Ok(())
}

#[tokio::test]
async fn missing_cleanup_keeps_worktree_without_a_recorded_branch() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.home.join("unknown-branch");
    let id = fixture
        .register_expired(Kind::Worktree, "", &checkout)
        .await?;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    Ok(())
}

#[tokio::test]
async fn missing_cleanup_keeps_rows_with_an_ambiguous_qualified_branch_name() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.home.join("qualified-branch");
    let target = fixture
        .home
        .join("cache/sandbox/cargo-target")
        .join(crate::nodes::agents::sandbox::checkout_component(&checkout));
    fs::create_dir_all(&target)?;
    git(&fixture.source, &["branch", "qualified-branch"])?;
    let id = fixture
        .register_expired(Kind::Worktree, "refs/heads/qualified-branch", &checkout)
        .await?;

    fixture.run(MISSING_RECORDS).await?;

    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    assert!(target.is_dir());
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/qualified-branch"],
    )?;
    Ok(())
}

#[tokio::test]
async fn missing_cleanup_keeps_a_dangling_symbolic_branch() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.home.join("dangling-branch");
    let target = fixture
        .home
        .join("cache/sandbox/cargo-target")
        .join(crate::nodes::agents::sandbox::checkout_component(&checkout));
    fs::create_dir_all(&target)?;
    git(
        &fixture.source,
        &[
            "symbolic-ref",
            "refs/heads/dangling-branch",
            "refs/heads/unborn",
        ],
    )?;
    let id = fixture
        .register_expired(Kind::Worktree, "dangling-branch", &checkout)
        .await?;

    fixture.run(MISSING_RECORDS).await?;

    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    assert!(target.is_dir());
    git(
        &fixture.source,
        &["symbolic-ref", "refs/heads/dangling-branch"],
    )?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_retries_failed_finalization_after_git_removal() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "finalization-retry")?;
    let id = fixture
        .register_expired(Kind::Worktree, "finalization-retry", &checkout)
        .await?;
    let url = fixture.database.url().to_owned();
    let mut admin = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut admin = connect_readwrite_without_grant(&url)?;
        admin.batch_execute(
            "CREATE TABLE isolation_delete_block (id uuid REFERENCES worktrees(id))",
        )?;
        admin.execute(
            "INSERT INTO isolation_delete_block (id) VALUES ($1)",
            &[&id],
        )?;
        Ok(admin)
    })
    .await??;

    fixture.run(EXPIRED_WORKTREES).await?;
    assert!(!checkout.exists(), "Git removal did not reach finalization");
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));

    tokio::task::spawn_blocking(move || {
        admin.execute("DELETE FROM isolation_delete_block WHERE id = $1", &[&id])
    })
    .await??;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    let report = gobby_agents::recovery::recover_deleting(&fixture.family).await;
    assert_eq!(report.completed, 1, "{report:?}");
    assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reconciliation_continues_after_a_database_error_for_one_checkout() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let blocked = fixture.checkout(Kind::Worktree, "a-blocked")?;
    let eligible = fixture.checkout(Kind::Worktree, "b-eligible")?;
    let listing = Command::new("git")
        .current_dir(&fixture.source)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()?;
    ensure!(listing.status.success(), "list fixture worktrees");
    let listing = String::from_utf8(listing.stdout)?;
    let blocked_entry = listing
        .find(&format!("worktree {}\0", path(&blocked)?))
        .context("blocked worktree in Git listing")?;
    let eligible_entry = listing
        .find(&format!("worktree {}\0", path(&eligible)?))
        .context("eligible worktree in Git listing")?;
    assert!(
        blocked_entry < eligible_entry,
        "blocked checkout must be visited first"
    );
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut admin = connect_readwrite_without_grant(&url)?;
        admin.batch_execute("ALTER TABLE worktrees ADD CHECK (branch_name <> 'a-blocked')")?;
        Ok(())
    })
    .await??;

    fixture.run(RECONCILE).await?;

    let conn = fixture.pool.get().await?;
    let registered: String = conn
        .query_one(
            "SELECT worktree_path FROM worktrees WHERE project_id = $1",
            &[&fixture.project],
        )
        .await?
        .get(0);
    assert_eq!(registered, path(&eligible)?);
    assert!(blocked.join("tracked.txt").is_file());
    Ok(())
}

#[tokio::test]
async fn interrupted_local_removal_finishes_only_the_missing_checkout_record() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let removed = fixture.checkout(Kind::Worktree, "interrupted")?;
    let current = fixture.checkout(Kind::Worktree, "current")?;
    let removed_id = fixture
        .register_expired(Kind::Worktree, "interrupted", &removed)
        .await?;
    let current_id = fixture
        .register_expired(Kind::Worktree, "current", &current)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status = CASE WHEN id = $1 THEN 'merged' ELSE 'active' END
         WHERE id IN ($1, $2)",
            &[&removed_id, &current_id],
        )
        .await?;
    git(&fixture.source, &["worktree", "remove", path(&removed)?])?;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([removed_id, current_id])
    );
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/interrupted"],
    )?;
    git(&fixture.source, &["branch", "-d", "interrupted"])?;

    for _ in 0..2 {
        for step in STEPS {
            fixture.run(step).await?;
        }
        assert!(!removed.exists());
        assert!(current.join("tracked.txt").is_file());
        assert_eq!(
            fixture.rows(Kind::Worktree).await?,
            BTreeSet::from([current_id])
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_recovers_expiry_with_the_reserved_landing_target() -> Result<()> {
    let report = recovery_after_expiry_reservation(Some("landing")).await?;
    assert_eq!(report.completed, 1, "{report:?}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_keeps_expiry_without_the_reserved_landing_target() -> Result<()> {
    let report = recovery_after_expiry_reservation(None).await?;
    assert_eq!(report.completed, 0, "{report:?}");
    Ok(())
}

#[cfg(unix)]
async fn recovery_after_expiry_reservation(
    target: Option<&str>,
) -> Result<gobby_agents::recovery::RecoveryReport> {
    use gobby_agents::recovery::recover_deleting;
    use gobby_core::checkout_admission::{
        Kind as CheckoutKind,
        removal::{Receipt, ReceiptIntent, Reservation, Witness},
    };

    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    git(&fixture.source, &["branch", "landing"])?;
    let branch = "interrupted-expiry";
    let checkout = fixture.checkout(Kind::Worktree, branch)?;
    let id = fixture
        .register_expired(Kind::Worktree, branch, &checkout)
        .await?;
    let witness = Witness::observe(
        CheckoutKind::Worktree,
        &checkout,
        &fixture.source,
        Some(branch),
        Some("landing"),
    )?;
    let version = fixture
        .pool
        .get()
        .await?
        .query_one(
            "UPDATE worktrees SET status='deleting', cleanup_target_branch=$2
             WHERE id=$1 RETURNING xmin::text",
            &[&id, &target],
        )
        .await?
        .get::<_, String>(0);
    Receipt {
        reservation: Reservation {
            machine: fixture.machine,
            project: fixture.project,
            row: id,
            version: version.clone(),
            kind: CheckoutKind::Worktree,
            path: checkout.clone(),
            source: fixture.source.clone(),
        },
        epoch: fixture
            .pool
            .effective_capture()
            .captured_epoch()
            .context("fixture lease")?,
        intent: ReceiptIntent::Expire,
        witness,
    }
    .save(&fixture.home)?;

    let report = recover_deleting(&fixture.family).await;
    let branch_ref = format!("refs/heads/{branch}");
    if target.is_some() {
        assert!(!checkout.exists());
        assert!(git(&fixture.source, &["show-ref", "--verify", &branch_ref]).is_err());
        assert!(fixture.rows(Kind::Worktree).await?.is_empty());
    } else {
        assert!(checkout.join("tracked.txt").is_file());
        git(&fixture.source, &["show-ref", "--verify", &branch_ref])?;
        let row = fixture
            .pool
            .get()
            .await?
            .query_one(
                "SELECT status, xmin::text FROM worktrees WHERE id=$1",
                &[&id],
            )
            .await?;
        assert_eq!(row.get::<_, &str>(0), "deleting");
        assert_eq!(row.get::<_, &str>(1), version);
    }
    Ok(report)
}

#[cfg(unix)]
#[tokio::test]
async fn missing_sweep_leaves_absent_deleting_worktree_for_recovery() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_agents::hourly_isolation::{Step, run};
    use gobby_agents::recovery::recover_deleting;
    use gobby_core::checkout_admission::{
        Kind as CheckoutKind,
        removal::{Receipt, ReceiptIntent, Reservation, Witness},
    };

    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let branch = "reserved-recovery";
    let checkout = fixture.checkout(Kind::Worktree, branch)?;
    let id = fixture
        .register_expired(Kind::Worktree, branch, &checkout)
        .await?;
    let witness = Witness::observe(
        CheckoutKind::Worktree,
        &checkout,
        &fixture.source,
        Some(branch),
        Some("main"),
    )?;
    // A surviving branch may only be deleted at the OID recorded in the receipt.
    git(
        &checkout,
        &["commit", "--allow-empty", "-m", "advance after the witness"],
    )?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    let target = fixture
        .home
        .join("cache/sandbox/cargo-target")
        .join(crate::nodes::agents::sandbox::checkout_component(&checkout));
    fs::create_dir_all(&target)?;
    fs::write(target.join("keep"), b"reserved")?;

    let conn = fixture.pool.get().await?;
    let task = Uuid::new_v4();
    let moved_task = Uuid::new_v4();
    let base_commit = "0123456789abcdef0123456789abcdef01234567";
    conn.execute(
        "INSERT INTO tasks (id, project_id, title, validation_criteria, closed_at, closed_reason)
         VALUES ($1, $3, 'fixture task', 'fixture criterion', now(), 'done'),
                ($2, $3, 'moved task', 'fixture criterion', now(), 'done')",
        &[&task, &moved_task, &fixture.project],
    )
    .await?;
    conn.execute(
        "INSERT INTO task_artifacts (task_id, worktree_id, worktree_path, base_commit_sha, target_branch)
         VALUES ($1, $3, $4, $5, 'main'), ($2, $3, $4, $5, 'main')",
        &[&task, &moved_task, &id, &path(&checkout)?, &base_commit],
    )
    .await?;
    let version: String = conn
        .query_one(
            "UPDATE worktrees SET status='deleting' WHERE id=$1 RETURNING xmin::text",
            &[&id],
        )
        .await?
        .get(0);
    Receipt {
        reservation: Reservation {
            machine: fixture.machine,
            project: fixture.project,
            row: id,
            version: version.clone(),
            kind: CheckoutKind::Worktree,
            path: checkout.clone(),
            source: fixture.source.clone(),
        },
        epoch: fixture
            .pool
            .effective_capture()
            .captured_epoch()
            .context("fixture lease")?,
        intent: ReceiptIntent::Expire,
        witness,
    }
    .save(&fixture.home)?;
    let candidates = AtomicUsize::new(0);
    let removed = run(&fixture.family, Step::MissingRecords, || {
        candidates.fetch_add(1, Ordering::Relaxed);
        false
    })
    .await?;
    assert_eq!(
        candidates.load(Ordering::Relaxed),
        0,
        "recovery owns the row"
    );
    assert_eq!(removed, 0);
    let row = conn
        .query_one(
            "SELECT status, xmin::text FROM worktrees WHERE id=$1",
            &[&id],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "deleting");
    assert_eq!(row.get::<_, String>(1), version);
    let artifact = conn
        .query_one(
            "SELECT worktree_id, worktree_path, base_commit_sha FROM task_artifacts WHERE task_id=$1",
            &[&task],
        )
        .await?;
    assert_eq!(artifact.get::<_, Uuid>(0), id);
    assert_eq!(artifact.get::<_, String>(1), path(&checkout)?);
    assert_eq!(artifact.get::<_, &str>(2), base_commit);
    let epoch: i64 = conn
        .query_one(
            "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token=$1",
            &[&DEPLOYMENT],
        )
        .await?
        .get(0);
    assert_eq!(epoch, 1);
    assert!(target.join("keep").is_file());
    git(
        &fixture.source,
        &["show-ref", "--verify", "refs/heads/reserved-recovery"],
    )?;
    let replacement_branch = "replacement-for-moved-task";
    let replacement = fixture.checkout(Kind::Worktree, replacement_branch)?;
    let replacement_id = fixture
        .register_expired(Kind::Worktree, replacement_branch, &replacement)
        .await?;
    let replacement_base = "123456789abcdef0123456789abcdef012345678";
    conn.execute(
        "UPDATE task_artifacts SET worktree_id=$2, worktree_path=$3, base_commit_sha=$4 WHERE task_id=$1",
        &[&moved_task, &replacement_id, &path(&replacement)?, &replacement_base],
    )
    .await?;
    drop(conn);

    let recovery = recover_deleting(&fixture.family).await;
    assert_eq!(recovery.completed, 0, "{recovery:?}");
    assert!(target.join("keep").is_file());
    git(&fixture.source, &["branch", "-D", branch])?;
    let recovery = recover_deleting(&fixture.family).await;
    assert_eq!(recovery.completed, 1, "{recovery:?}");
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([replacement_id])
    );
    assert!(!target.exists());
    let conn = fixture.pool.get().await?;
    let retired = conn
        .query_one(
            "SELECT worktree_id, worktree_path, base_commit_sha, target_branch
             FROM task_artifacts WHERE task_id=$1",
            &[&task],
        )
        .await?;
    assert_eq!(retired.get::<_, Option<Uuid>>(0), None);
    assert_eq!(retired.get::<_, Option<&str>>(1), None);
    assert_eq!(retired.get::<_, Option<&str>>(2), None);
    assert_eq!(retired.get::<_, &str>(3), "main");
    let moved = conn
        .query_one(
            "SELECT worktree_id, worktree_path, base_commit_sha, target_branch
             FROM task_artifacts WHERE task_id=$1",
            &[&moved_task],
        )
        .await?;
    assert_eq!(moved.get::<_, Uuid>(0), replacement_id);
    assert_eq!(moved.get::<_, &str>(1), path(&replacement)?);
    assert_eq!(moved.get::<_, &str>(2), replacement_base);
    assert_eq!(moved.get::<_, &str>(3), "main");
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn missing_sweep_leaves_worktree_reserved_after_selection() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_agents::hourly_isolation::{Step, run};

    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let branch = "late-recovery";
    let checkout = fixture.checkout(Kind::Worktree, branch)?;
    let id = fixture
        .register_expired(Kind::Worktree, branch, &checkout)
        .await?;
    git(&fixture.source, &["worktree", "remove", path(&checkout)?])?;
    let selected = AtomicUsize::new(0);
    let removed = run(&fixture.family, Step::MissingRecords, || {
        selected.fetch_add(1, Ordering::Relaxed);
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let conn = fixture.pool.get().await?;
                conn.execute("UPDATE worktrees SET status='deleting' WHERE id=$1", &[&id])
                    .await?;
                Ok::<_, anyhow::Error>(())
            })
        })
        .expect("reserve selected worktree for recovery");
        false
    })
    .await?;
    assert_eq!(selected.load(Ordering::Relaxed), 1);
    assert_eq!(removed, 0);
    assert_eq!(fixture.rows(Kind::Worktree).await?, BTreeSet::from([id]));
    Ok(())
}

#[derive(Default)]
struct RemoteRemovals {
    calls: Mutex<Vec<(Uuid, WorkspaceRemove)>>,
    vanish_after_inspection: bool,
}

impl MachineEffects for RemoteRemovals {
    fn workspace_remove(
        &self,
        machine: Uuid,
        request: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        let outcome = if request.branch_name == "remote-dirty" {
            RemoveOutcome::Dirty
        } else {
            RemoveOutcome::Removed
        };
        self.calls.lock().unwrap().push((machine, request));
        Box::pin(async move { Ok(outcome) })
    }

    fn workspace_merge(
        &self,
        _machine: Uuid,
        _request: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        panic!("hourly expiry must not merge remote checkouts");
    }

    fn local_checkout_inspect(
        &self,
        request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        Box::pin(async move {
            if !self.vanish_after_inspection {
                return Err("unexpected inspection".into());
            }
            let inspected = InspectedCheckout {
                path: request.path,
                branch_name: Some("vanishing-checkout".into()),
                base_branch: "main".into(),
                remote_url: None,
            };
            tokio::fs::remove_dir_all(&inspected.path)
                .await
                .map_err(|error| error.to_string())?;
            Ok(inspected)
        })
    }

    fn local_checkout_removal_guard(&self, _path: PathBuf) -> BoxFut<'_, Option<Box<dyn Send>>> {
        Box::pin(async { Some(Box::new(()) as Box<dyn Send>) })
    }

    fn checkout_status(
        &self,
        _machine: Uuid,
        _request: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        panic!("the owning node checks work before its guarded removal");
    }

    fn checkout_read(
        &self,
        _machine: Uuid,
        _request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        panic!("hourly expiry must not read remote checkout files");
    }

    fn local_workspace_remove(
        &self,
        _request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome> {
        panic!("remote expiry must not remove a local checkout");
    }
}

#[tokio::test]
async fn remote_expiry_stays_disabled_until_receivers_prove_unattended_safety() -> Result<()> {
    let effects = Arc::new(RemoteRemovals::default());
    let fixture = Fixture::with_effects(Some(effects.clone())).await?;
    let remote = fixture.remote_machine().await?;
    let safe_path = fixture.home.join("remote-safe");
    let dirty_path = fixture.home.join("remote-dirty");
    let held_path = fixture.home.join("remote-held");
    let corrupt_path = fixture.home.join("remote-unreadable-hold");
    let local_path = fixture.home.join("local-expired");
    let local = fixture
        .register_expired(Kind::Worktree, "local-expired", &local_path)
        .await?;
    let safe = fixture
        .register_expired(Kind::Worktree, "remote-safe", &safe_path)
        .await?;
    let dirty = fixture
        .register_expired(Kind::Clone, "remote-dirty", &dirty_path)
        .await?;
    let held = fixture
        .register_expired(Kind::Worktree, "remote-held", &held_path)
        .await?;
    let corrupt = fixture
        .register_expired(Kind::Worktree, "remote-unreadable-hold", &corrupt_path)
        .await?;
    for id in [safe, held, corrupt] {
        fixture.move_to_machine(Kind::Worktree, id, remote).await?;
    }
    fixture.move_to_machine(Kind::Clone, dirty, remote).await?;
    for (id, checkout, sequence) in [(held, &held_path, 1), (corrupt, &corrupt_path, 2)] {
        let session = fixture
            .session_in(remote, checkout, "expired", sequence)
            .await?;
        let run = Uuid::new_v4();
        let terminal = Uuid::new_v4();
        let marker = if id == held {
            json!({ "remote_stop": {
                "run_id": run, "terminal_id": terminal, "machine_id": remote,
                "attempt_generation": 1, "expected_host_epoch": "hourly-remote-hold",
                "workspace_held": true
            } })
        } else {
            json!({ "remote_stop": [] })
        };
        let conn = fixture.pool.get().await?;
        conn.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, status, worktree_id, resume_metadata_json)
             VALUES ($1, $2, $3, $3, 'codex', 'fixture', 'error', $4, $5::text::jsonb)",
            &[&run, &remote, &session, &id, &marker.to_string()],
        )
        .await?;
        conn.execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ($1, 'native', 'gobby', 'exited', $2, $3, $4, $5, $6,
                     '{\"host_terminal_id\":\"fixture\"}'::jsonb, $7, 'hourly-remote-hold')",
            &[&terminal, &run.to_string(), &remote, &fixture.project, &session, &run,
              &format!("native:hourly-remote-hold:{terminal}")],
        ).await?;
        conn.execute(
            "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
            &[&terminal, &run],
        )
        .await?;
    }

    fixture.run(REMOTE_EXPIRY).await?;
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([local, safe, held, corrupt])
    );
    assert_eq!(fixture.rows(Kind::Clone).await?, BTreeSet::from([dirty]));
    fixture.run(REMOTE_EXPIRY).await?;

    let calls = effects.calls.lock().unwrap();
    assert!(calls.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reconciliation_refuses_a_checkout_removed_after_inspection() -> Result<()> {
    let effects = Arc::new(RemoteRemovals {
        vanish_after_inspection: true,
        ..Default::default()
    });
    let fixture = Fixture::with_effects(Some(effects)).await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Clone, "vanishing-checkout")?;
    fixture.run(RECONCILE).await?;
    assert!(!checkout.exists());
    assert!(fixture.rows(Kind::Clone).await?.is_empty());
    Ok(())
}

enum LateGuard {
    RunningAgent,
    ClaimedTask,
    StopHold,
    UnreadableStopHold,
    LeaseLost,
    Reactivated,
}

async fn expiry_keeps_files_after_the_candidate_list(change: LateGuard) -> Result<bool> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let safe = fixture.checkout(Kind::Worktree, "unclaimed")?;
    let protected_branch = if matches!(change, LateGuard::LeaseLost) {
        "late-authority"
    } else {
        "late-claim"
    };
    let protected = fixture.checkout(Kind::Worktree, protected_branch)?;
    let safe_id = fixture
        .register_expired(Kind::Worktree, "unclaimed", &safe)
        .await?;
    let protected_id = fixture
        .register_expired(Kind::Worktree, protected_branch, &protected)
        .await?;
    let task = Uuid::new_v4();
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO tasks (id, project_id, title, validation_criteria, closed_at, closed_reason)
         VALUES ($1, $2, 'fixture task', 'fixture criterion', now(), 'done')",
        &[&task, &fixture.project],
    )
    .await?;
    conn.execute(
        "UPDATE worktrees SET task_id = $1, cleanup_after = '2019-01-01T00:00:00+00:00' WHERE id = $2",
        &[&task, &protected_id],
    ).await?;
    drop(conn);
    let mut blocker = fixture.pool.get().await?;
    let barrier = blocker.transaction().await?;
    barrier
        .query_one(
            "SELECT id FROM worktrees WHERE id = $1 FOR UPDATE",
            &[&protected_id],
        )
        .await?;
    let attempt = fixture.run(EXPIRED_WORKTREES);
    tokio::pin!(attempt);
    let waiting = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = barrier
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .get(0);
            if blocked {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = &mut attempt => {
            result?;
            anyhow::bail!("expiry finished before reaching the reserved row");
        }
        result = waiting => result.context("wait for deletion to reach its row recheck")??,
    }
    match change {
        LateGuard::Reactivated => {
            // Leave the old due time and target so only activation and version guard the row.
            barrier
                .execute(
                    "UPDATE worktrees SET status='active' WHERE id=$1",
                    &[&protected_id],
                )
                .await?;
        }
        LateGuard::LeaseLost => {
            barrier
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .await?;
        }
        LateGuard::ClaimedTask => {
            let session = fixture
                .session_in(fixture.machine, &fixture.source, "active", 1)
                .await?;
            barrier
                .execute(
                    "UPDATE tasks SET claimed_by_session_id = $1, closed_at = NULL, closed_reason = NULL
                     WHERE id = $2",
                    &[&session, &task],
                )
                .await?;
        }
        LateGuard::RunningAgent | LateGuard::StopHold | LateGuard::UnreadableStopHold => {
            let run = Uuid::new_v4();
            let (session_status, run_status, marker) = match change {
                LateGuard::RunningAgent => ("active", "running", json!({})),
                LateGuard::StopHold => (
                    "expired",
                    "error",
                    json!({"remote_stop": {
                        "run_id": run,
                        "machine_id": fixture.machine,
                        "terminal_id": Uuid::new_v4(),
                        "attempt_generation": 1,
                        "workspace_held": true,
                        "expected_host_epoch": null,
                    }}),
                ),
                _ => ("expired", "error", json!({"remote_stop": []})),
            };
            let session = fixture
                .session_in(fixture.machine, &protected, session_status, 1)
                .await?;
            barrier.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, status, worktree_id, resume_metadata_json)
                 VALUES ($1, $2, $3, $3, 'codex', 'fixture', $4, $5, $6::text::jsonb)",
                &[&run, &fixture.machine, &session, &run_status, &protected_id, &marker.to_string()],
            ).await?;
        }
    }
    barrier.commit().await?;
    let result = attempt.await;

    if matches!(change, LateGuard::LeaseLost) {
        assert!(result.is_err());
        assert!(safe.join("tracked.txt").is_file());
        assert_eq!(
            fixture.rows(Kind::Worktree).await?,
            BTreeSet::from([safe_id, protected_id])
        );
    } else {
        result?;
        assert!(!safe.exists());
        assert_eq!(
            fixture.rows(Kind::Worktree).await?,
            BTreeSet::from([protected_id])
        );
    }
    Ok(protected.join("tracked.txt").is_file())
}

#[tokio::test]
async fn a_run_started_after_candidate_listing_keeps_its_checkout() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::RunningAgent).await?);
    Ok(())
}

#[tokio::test]
async fn a_task_claimed_after_candidate_listing_keeps_its_checkout() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::ClaimedTask).await?);
    Ok(())
}

#[tokio::test]
async fn a_worktree_reactivated_after_candidate_listing_keeps_its_checkout() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::Reactivated).await?);
    Ok(())
}

#[tokio::test]
async fn a_workspace_hold_after_candidate_listing_keeps_its_checkout() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::StopHold).await?);
    Ok(())
}

#[tokio::test]
async fn an_unreadable_hold_after_candidate_listing_keeps_its_checkout() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::UnreadableStopHold).await?);
    Ok(())
}

#[tokio::test]
async fn a_lease_lost_after_candidate_listing_keeps_checkouts_and_fails_the_step() -> Result<()> {
    assert!(expiry_keeps_files_after_the_candidate_list(LateGuard::LeaseLost).await?);
    Ok(())
}

#[tokio::test]
async fn a_candidate_query_error_ends_the_pass_without_removing_any_checkout() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let worktree = fixture.checkout(Kind::Worktree, "query-error-worktree")?;
    let clone = fixture.checkout(Kind::Clone, "query-error-clone")?;
    let worktree_id = fixture
        .register_expired(Kind::Worktree, "query-error-worktree", &worktree)
        .await?;
    let clone_id = fixture
        .register_expired(Kind::Clone, "query-error-clone", &clone)
        .await?;
    let mut group = steps::groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .context("missing worker row")?;
    group.origin = GroupOrigin::LeaseNative;
    group.cadence.first_run = Duration::ZERO;
    group.segments = STEPS
        .into_iter()
        .map(|step| {
            let (skip_rest_on_error, error_scope) = steps::python_rule(GROUP, step);
            SegmentSpec::Native {
                step: step.into(),
                skip_rest_on_error,
                error_scope: error_scope.into(),
            }
        })
        .collect();
    let registry = Arc::new(Registry::new(vec![group]));
    for step in STEPS {
        registry
            .bind_native(step, fixture.bind(step)?)
            .map_err(|error| anyhow::anyhow!("bind {step}: {error:?}"))?;
    }
    let url = fixture.database.url().to_owned();
    let admin = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut admin = connect_readwrite_without_grant(&url)?;
        admin.batch_execute("ALTER TABLE worktrees RENAME TO fixture_unavailable_worktrees")?;
        Ok(admin)
    })
    .await??;

    let driver = start(
        RunnerMode::Rust,
        registry.clone(),
        AdmissionDeps { hub: true },
    )
    .context("start native test iteration")?;
    let completed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let statuses = registry.statuses();
            if statuses
                .group(GROUP)
                .is_some_and(|status| status.last_result.is_some())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    driver.drain().await;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut admin = admin;
        admin.batch_execute("ALTER TABLE fixture_unavailable_worktrees RENAME TO worktrees")?;
        Ok(())
    })
    .await??;
    completed.context("wait for the failed isolation pass")?;

    let statuses = registry.statuses();
    let status = statuses.group(GROUP).context("missing isolation status")?;
    assert!(
        !status
            .last_result
            .as_ref()
            .context("missing pass result")?
            .ok
    );
    assert_eq!(
        status
            .native_results
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [EXPIRED_WORKTREES]
    );
    assert_eq!(
        status.native_results[EXPIRED_WORKTREES].outcome,
        StepOutcome::Failed
    );
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([worktree_id])
    );
    assert_eq!(fixture.rows(Kind::Clone).await?, BTreeSet::from([clone_id]));
    assert!(worktree.join("tracked.txt").is_file());
    assert!(clone.join("tracked.txt").is_file());
    Ok(())
}
