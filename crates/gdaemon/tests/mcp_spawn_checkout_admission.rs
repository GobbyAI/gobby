use std::{fs, path::Path, process::Command};

use anyhow::{Context, ensure};
use gobby_agents::effects::MachineEffects;
use gobby_agents::hourly_isolation::{Step, run as run_isolation};
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_daemon::agent_effects::AgentEffects;

use super::*;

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
            let checkout_id = Uuid::new_v4();
            pool.get()
                .await?
                .execute(
                    "UPDATE project_checkouts SET root_path = $3
                 WHERE project_id = $1::text::uuid AND machine_id = $2::text::uuid",
                    &[
                        &PROJECT,
                        &MACHINE,
                        &source.to_str().context("source path is UTF-8")?,
                    ],
                )
                .await?;
            pool.get().await?.execute(
                "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, branch_name, base_branch, status)
                 VALUES ($1, $2::text::uuid, $3::text::uuid, $4, 'launch-retry', 'main', 'active')",
                &[&checkout_id, &PROJECT, &MACHINE, &path],
            ).await?;
            let family = expiry_family(pool, &home);
            let mut args = spawn_arguments();
            args["worktree_id"] = json!(checkout_id);
            let run = read_id(&call(registry, PARENT, args).await?, "run_id");
            tokio::time::timeout(Duration::from_secs(5), launch.entered.notified()).await?;

            let conn = pool.get().await?;
            conn.execute(
                "UPDATE worktrees SET status = 'merged', cleanup_after = '2020-01-01T00:00:00Z'
                 WHERE id = $1",
                &[&checkout_id],
            )
            .await?;
            conn.execute(
                "UPDATE agent_runs SET status = 'cancelled' WHERE id = $1",
                &[&run],
            )
            .await?;
            drop(conn);
            let expiry = run_isolation(&family, Step::ExpiredWorktrees, || false).await;
            let retained = checkout.is_dir();
            launch.release.notify_one();
            assert_eq!(expiry?, 0);
            assert!(retained, "an unresolved launch lost its admitted checkout");

            tokio::time::timeout(Duration::from_secs(5), io.compensation_finished.notified())
                .await?;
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
            assert!(!checkout.exists());
            Ok(())
        },
    )
}

fn expiry_family(pool: &Arc<Pool>, home: &Path) -> FamilyContext {
    let mut extensions = Extensions::default();
    let effects: Arc<dyn MachineEffects> =
        Arc::new(AgentEffects::new(home.to_owned(), None, pool.clone()));
    extensions.insert(effects);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool.clone()),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

fn git(path: &Path, args: &[&str]) -> Result<()> {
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
