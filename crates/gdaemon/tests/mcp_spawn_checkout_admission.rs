use std::{fs, path::Path, process::Command};

use anyhow::{Context, ensure};
use gobby_agents::effects::MachineEffects;
use gobby_agents::hourly_isolation::{Step, run as run_isolation};
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_daemon::agent_effects::AgentEffects;

use super::*;

#[path = "support/paused_checkout_removal.rs"]
mod paused_checkout_removal;

use paused_checkout_removal::PausedRemoval;

#[test]
fn busy_checkout_admission_leaves_no_pending_clone_launch() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let checkout = tempfile::tempdir()?;
        let root = checkout.path().canonicalize()?;
        git(&root, &["init", "--quiet", "--initial-branch=main"])?;
        let path = root.to_str().context("checkout path is UTF-8")?;
        let clone_id = Uuid::new_v4();
        let mut blocker = pool.get().await?;
        blocker
            .execute(
                "INSERT INTO clones (id, project_id, machine_id, clone_path, branch_name, status)
                 VALUES ($1, $2::text::uuid, $3::text::uuid, $4, 'main', 'active')",
                &[&clone_id, &PROJECT, &MACHINE, &path],
            )
            .await?;
        let before = launch_rows(pool).await?;
        let barrier = blocker.transaction().await?;
        let key = format!("checkout-admission:{MACHINE}:{path}");
        barrier
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&key],
            )
            .await?;

        let mut args = spawn_arguments();
        args["clone_id"] = json!(clone_id);
        let answer = tokio::time::timeout(Duration::from_secs(5), call(registry, PARENT, args))
            .await
            .context("checkout admission must return Busy before its deadline")??;
        barrier.rollback().await?;

        assert_eq!(answer["error_code"], "checkout_busy");
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert!(root.is_dir());
        let mut retry = spawn_arguments();
        retry["clone_id"] = json!(clone_id);
        let answer = call(registry, PARENT, retry).await?;
        assert_eq!(
            answer["success"], true,
            "released admission must allow the same launch"
        );
        Ok(())
    })
}

#[test]
fn cancelled_launch_keeps_checkout_until_its_dispatch_settles() -> Result<()> {
    let launch = Arc::new(Pause::default());
    fixture_with_binding(
        FakeIo {
            launch_pause: Some(launch.clone()),
            hub_refuses: true,
            ..FakeIo::default()
        },
        async |pool, registry, io, _, _| {
            let checkout = ExpiryFixture::new(pool, "active").await?;
            let family = checkout.family(pool, None);
            let mut args = spawn_arguments();
            args["worktree_id"] = json!(checkout.id);
            let run = read_id(&call(registry, PARENT, args).await?, "run_id");
            tokio::time::timeout(Duration::from_secs(5), launch.entered.notified()).await?;

            let conn = pool.get().await?;
            conn.execute(
                "UPDATE worktrees SET status = 'merged', cleanup_after = '2020-01-01T00:00:00Z'
                 WHERE id = $1",
                &[&checkout.id],
            )
            .await?;
            conn.execute(
                "UPDATE agent_runs SET status = 'cancelled' WHERE id = $1",
                &[&run],
            )
            .await?;
            drop(conn);
            let expiry = tokio::time::timeout(
                Duration::from_secs(5),
                run_isolation(&family, Step::ExpiredWorktrees, || false),
            )
            .await;
            let retained = checkout.path.is_dir();
            launch.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), io.compensation_finished.notified())
                .await?;
            assert_eq!(
                expiry.context("unresolved launch must not block expiry")??,
                0
            );
            assert!(retained, "an unresolved launch lost its admitted checkout");

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let unsettled: bool = pool.get().await?.query_one(
                        "SELECT resume_metadata_json ? 'native_spawn_phase' FROM agent_runs WHERE id = $1",
                        &[&run],
                    ).await?.try_get(0)?;
                    if !unsettled {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
            assert_eq!(
                run_isolation(&family, Step::ExpiredWorktrees, || false).await?,
                1
            );
            assert!(!checkout.path.exists());
            Ok(())
        },
    )
}

#[test]
fn expiry_reserved_first_refuses_a_path_only_resume_before_dispatch() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, _, _| {
        let checkout = ExpiryFixture::new(pool, "merged").await?;
        let path = checkout.path.to_str().context("checkout path is UTF-8")?;
        let conn = pool.get().await?;
        conn.execute(
            "UPDATE sessions SET status = 'expired', workspace_path = $2 WHERE id = $1::text::uuid",
            &[&CALLER, &path],
        )
        .await?;
        conn.execute(
            "UPDATE agent_runs SET status = 'cancelled' WHERE child_session_id = $1::text::uuid",
            &[&CALLER],
        )
        .await?;
        drop(conn);
        let before = launch_rows(pool).await?;

        let gate = Arc::new(PausedRemoval::default());
        let family = checkout.family(pool, Some(gate.clone()));
        let expiry = run_isolation(&family, Step::ExpiredWorktrees, || false);
        tokio::pin!(expiry);
        tokio::select! {
            result = &mut expiry => {
                result?;
                anyhow::bail!("expiry did not reach the prepared removal effect");
            }
            entered = tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()) => entered?,
        }

        let mut args = spawn_arguments();
        args["resume_session_id"] = json!(CALLER);
        let answer =
            tokio::time::timeout(Duration::from_secs(5), call(registry, PARENT, args)).await;
        gate.resume.notify_one();
        let removed = tokio::time::timeout(Duration::from_secs(75), expiry).await??;
        let answer = answer.context("the launch must refuse while expiry holds the checkout")??;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "checkout_stale");
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(removed, 1);
        Ok(())
    })
}

pub(super) struct ExpiryFixture {
    _root: tempfile::TempDir,
    home: std::path::PathBuf,
    pub(super) path: std::path::PathBuf,
    pub(super) id: Uuid,
}

impl ExpiryFixture {
    pub(super) async fn new(pool: &Pool, status: &str) -> Result<Self> {
        let source: String = pool
            .get()
            .await?
            .query_one(
                "SELECT root_path FROM project_checkouts
                 WHERE project_id = $1::text::uuid AND machine_id = $2::text::uuid",
                &[&PROJECT, &MACHINE],
            )
            .await?
            .try_get(0)?;
        let source = Path::new(&source).canonicalize()?;
        git(&source, &["init", "--quiet", "--initial-branch=main"])?;
        git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "base fixture",
            ],
        )?;
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        fs::write(home.join("machine_id"), MACHINE)?;
        let checkout = home.join("worktrees/spawn-fixture/launch-retry");
        fs::create_dir_all(checkout.parent().context("checkout parent")?)?;
        let path = checkout.to_str().context("checkout path is UTF-8")?;
        git(
            &source,
            &["worktree", "add", "--quiet", "-b", "launch-retry", path],
        )?;
        let id = Uuid::new_v4();
        let conn = pool.get().await?;
        conn.execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE project_id = $1::text::uuid AND machine_id = $2::text::uuid",
            &[
                &PROJECT,
                &MACHINE,
                &source.to_str().context("source path is UTF-8")?,
            ],
        )
        .await?;
        conn.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, branch_name,
                                    base_branch, status, cleanup_after, cleanup_target_branch)
             VALUES ($1, $2::text::uuid, $3::text::uuid, $4, 'launch-retry', 'main', $5,
                     '2020-01-01', 'main')",
            &[&id, &PROJECT, &MACHINE, &path, &status],
        )
        .await?;
        Ok(Self {
            _root: root,
            home,
            path: checkout,
            id,
        })
    }

    pub(super) fn family(
        &self,
        pool: &Arc<Pool>,
        gate: Option<Arc<PausedRemoval>>,
    ) -> FamilyContext {
        let mut extensions = Extensions::default();
        let agent_effects = Arc::new(AgentEffects::new(self.home.clone(), None, pool.clone()));
        let effects: Arc<dyn MachineEffects> = if let Some(gate) = gate {
            gate.bind(agent_effects);
            gate
        } else {
            agent_effects
        };
        extensions.insert(effects);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool.clone()),
            config,
            home: self.home.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        })
    }
}

pub(super) fn git(path: &Path, args: &[&str]) -> Result<()> {
    ensure!(
        Command::new("git")
            .current_dir(path)
            .args(args)
            .status()?
            .success(),
        "prepare Git fixture"
    );
    Ok(())
}

#[test]
fn native_checkout_admission_inventory_reports_unwired_paths() {
    let sites = [
        (
            "session registration/revival",
            include_str!("../../gsessions/src/register.rs"),
        ),
        (
            "fresh/resumed launch preparation",
            include_str!("../../gagents/src/spawn_prepare.rs"),
        ),
        ("launch admission", include_str!("../src/agent_spawn.rs")),
        (
            "launch isolation binding/compensation",
            include_str!("../src/agent_spawn/isolation.rs"),
        ),
        (
            "ordinary and startup deletion",
            include_str!("../../gagents/src/deletion.rs"),
        ),
        (
            "hourly expiry and missing records",
            include_str!("../../gagents/src/hourly_isolation.rs"),
        ),
        (
            "registry reconciliation",
            include_str!("../../gagents/src/hourly_isolation/reconciliation.rs"),
        ),
        (
            "worktree hook replacement",
            include_str!("../src/front_door/hook_execution/lanes/worktree/registry.rs"),
        ),
        (
            "node removal and retry",
            include_str!("../src/nodes/agents/workspace.rs"),
        ),
    ];
    let unwired: Vec<_> = sites
        .iter()
        .filter_map(|(label, source)| (!source.contains("checkout_admission::")).then_some(label))
        .collect();
    assert!(
        unwired.is_empty(),
        "native paths missing checkout admission: {unwired:?}"
    );
}
