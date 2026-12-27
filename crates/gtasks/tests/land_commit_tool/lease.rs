//! The deployment lease a landing writes under (`_reread_authority`), and a landing whose caller
//! goes away. After the ref moves, Python raises on a lost lease; the native landing says that it
//! landed and leaves the receipt to a later call.

use std::fs;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use gobby_core::write_fence::WriteFence;
use serde_json::json;
use uuid::Uuid;

use super::*;

#[derive(Clone, Copy, Debug)]
enum Loss {
    Superseded,
    Revoked,
}

/// Takes the lease away, as a second daemon or this one's shutdown does.
async fn lose(world: &World, loss: Loss) -> Result<()> {
    match loss {
        Loss::Superseded => {
            world
                .client
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1
                     WHERE deployment_token = $1",
                    &[&LEASE],
                )
                .await?;
        }
        Loss::Revoked => world.pool.revoke_fence(),
    }
    Ok(())
}

/// Binds the pool to the hub's current epoch.
async fn renew(world: &World) -> Result<()> {
    let epoch: i64 = world
        .client
        .query_one(
            "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
            &[&LEASE],
        )
        .await?
        .get(0);
    world.pool.rebind_fence(WriteFence::new(LEASE, epoch));
    Ok(())
}

/// Records a tree of `branch` for `task`, which a landing marks merged.
async fn worktree(world: &World, task: &Task, branch: &str) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    let tree = world.temp.0.join(format!("tree-{id}"));
    let path = tree.to_str().context("UTF-8")?;
    world.git(&["worktree", "add", "-q", path, branch])?;
    world
        .client
        .execute(
            "INSERT INTO worktrees
                (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch,
                 status, base_commit_sha)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, $5, $6,
                     'trunk', 'active', $7)",
            &[
                &id,
                &PROJECT,
                &MACHINE,
                &task.id,
                &branch,
                &path,
                &world.base,
            ],
        )
        .await?;
    Ok(id)
}

async fn worktree_status(world: &World, id: &str) -> Result<String> {
    Ok(world
        .client
        .query_one(
            "SELECT status FROM worktrees WHERE id = $1::text::uuid",
            &[&id],
        )
        .await?
        .get(0))
}

/// Nothing was written for the task: no receipt, message, escalation or worktree mark.
async fn unwritten(world: &World, task: &Task, tree: &str, row: &str) -> Result<()> {
    assert!(world.receipts(task).await?.is_empty(), "{row}: receipt");
    assert!(
        world.messages.stored.lock().unwrap().is_empty(),
        "{row}: message"
    );
    assert_eq!(
        world.escalation(task).await?,
        (false, None, Some(LANDER.to_owned())),
        "{row}: escalation"
    );
    assert_eq!(worktree_status(world, tree).await?, "active", "{row}");
    Ok(())
}

#[test]
fn a_lease_lost_before_the_ref_moves_lands_nothing() -> Result<()> {
    with_world(async |mut world| {
        for loss in [Loss::Superseded, Loss::Revoked] {
            // A shared path would escalate the task, which is a write too.
            for shared in [false, true] {
                let row = format!("{loss:?}, shared {shared}");
                world.fresh().await?;
                let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
                if shared {
                    world.direct(&[("docs/lane.md", "tip\n")])?;
                }
                let tip = world.tip()?;
                let task = world.task(&[&sha]).await?;
                let tree = worktree(&world, &task, "lane").await?;

                let answer = world
                    .land_during(&task, &sha, ("merge-tree", 1), async |world| {
                        lose(world, loss).await
                    })
                    .await;
                let error = answer.err().map(|error| error.to_string());
                assert!(
                    error.as_ref().is_some_and(|error| error.starts_with(TOOL)),
                    "{row}: {error:?}"
                );
                assert_eq!(world.tip()?, tip, "{row}");
                assert_eq!(world.shim.take("targets")?, [""; 0], "{row}: merge started");
                unwritten(&world, &task, &tree, &row).await?;
                assert!(world.lock().await? && world.unlock().await?, "{row}: lock");
                renew(&world).await?;
            }
        }
        Ok(())
    })
}

#[test]
fn a_lease_lost_after_the_ref_moved_leaves_the_receipt_to_a_later_call() -> Result<()> {
    with_world(async |mut world| {
        for loss in [Loss::Superseded, Loss::Revoked] {
            let row = format!("{loss:?}");
            world.fresh().await?;
            world.messages.stored.lock().unwrap().clear();
            let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
            let task = world.task(&[&sha]).await?;
            let tree = worktree(&world, &task, "lane").await?;

            let answer = world
                .land_around(&task, &sha, ("merge", 1, When::After), async |world| {
                    lose(world, loss).await
                })
                .await?;
            assert_eq!(answer["landed"], true, "{row}: {answer}");
            assert_eq!(answer["receipt_pending"], true, "{row}: {answer}");
            assert_eq!(answer.get("receipt_id"), None, "{row}");
            assert_eq!(answer["worktree_merged"], false, "{row}");
            assert_eq!(world.tip()?, sha, "{row}");
            unwritten(&world, &task, &tree, &row).await?;
            assert!(world.lock().await? && world.unlock().await?, "{row}: lock");

            renew(&world).await?;
            let later = world.land_as(OTHER, &task, &sha).await?;
            assert_eq!(later["provenance"], "reflog", "{row}: {later}");
            assert_eq!(later["landed_by_session_id"], LANDER, "{row}");
            assert_eq!(later.get("receipt_pending"), None, "{row}");
            let receipt = world.receipt(&task).await?;
            assert_eq!(receipt.body["facts"]["landed_by_session_id"], LANDER);
            assert_eq!(worktree_status(&world, &tree).await?, "merged", "{row}");
            let replay = world.land(&task, &sha).await?;
            assert_eq!(replay["receipt_id"], json!(receipt.id), "{row}");
            assert_eq!(world.receipt(&task).await?.id, receipt.id, "{row}");
        }
        Ok(())
    })
}

/// Restarts the daemon inside its process: the next lifetime binds the pool to its own lease.
async fn restart(world: &World) -> Result<()> {
    lose(world, Loss::Superseded).await?;
    lose(world, Loss::Revoked).await?;
    renew(world).await
}

#[test]
fn a_landing_left_by_a_restart_moves_nothing_under_the_next_lease() -> Result<()> {
    with_world(async |mut world| {
        world.fresh().await?;
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let tip = world.tip()?;
        let task = world.task(&[&sha]).await?;
        let tree = worktree(&world, &task, "lane").await?;

        let admitted = world.pool.capture_fence();
        let answer = admitted
            .scope(world.land_during(&task, &sha, ("merge-tree", 1), restart))
            .await;
        let error = answer.as_ref().err().map(|error| error.to_string());
        assert!(
            error.as_ref().is_some_and(|error| error.starts_with(TOOL)),
            "{answer:?}"
        );
        assert_eq!(world.tip()?, tip);
        assert_eq!(world.shim.take("targets")?, [""; 0], "merge started");
        unwritten(&world, &task, &tree, "restart").await?;
        assert!(world.lock().await? && world.unlock().await?, "lock");
        Ok(())
    })
}

#[test]
fn a_landing_left_by_a_restart_records_nothing_under_the_next_lease() -> Result<()> {
    with_world(async |mut world| {
        world.fresh().await?;
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        let tree = worktree(&world, &task, "lane").await?;

        let admitted = world.pool.capture_fence();
        let answer = admitted
            .scope(world.land_around(&task, &sha, ("merge", 1, When::After), restart))
            .await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(answer["receipt_pending"], true, "{answer}");
        assert_eq!(answer["worktree_merged"], false, "{answer}");
        assert_eq!(world.tip()?, sha);
        unwritten(&world, &task, &tree, "restart").await?;
        assert!(world.lock().await? && world.unlock().await?, "lock");
        Ok(())
    })
}

/// Generated isolation files show as changes in the main checkout, because a linked tree shares
/// its exclude file (`isolation_git_hygiene.py::blocking_status_lines`).
#[test]
fn generated_isolation_files_do_not_block_a_landing_from_a_linked_tree() -> Result<()> {
    with_world(async |world| {
        // Tracked neighbours make Git list the generated files one by one.
        world.direct(&[(".gobby/tracked", "x\n"), (".claude/tracked.json", "{}\n")])?;
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.tip()?)?;
        let task = world.task(&[&sha]).await?;
        let linked = world.temp.0.join("linked");
        let path = linked.to_str().context("UTF-8")?;
        world.git(&["worktree", "add", "-q", path, "lane"])?;
        world.bind(&linked).await?;

        let metadata = |parent: &str| {
            json!({"id": PROJECT, "parent_project_id": PROJECT, "parent_project_path": parent})
                .to_string()
        };
        for generated in [
            ".mcp.json",
            ".claude/settings.json",
            ".codex/config.toml",
            ".factory/hooks/hooks.json",
            ".gobby/isolation.json",
        ] {
            world.write(generated, "{}\n")?;
        }
        world.write(".gobby/project.json", &metadata(path))?;

        for (file, contents, clean) in [
            ("notes.txt", "mine\n".to_owned(), None),
            // Only untracked files of these directories are generated.
            (
                ".claude/tracked.json",
                "{\"mine\":1}\n".to_owned(),
                Some("{}\n".to_owned()),
            ),
            // Another checkout's metadata is not this isolation's.
            (
                ".gobby/project.json",
                metadata("/elsewhere"),
                Some(metadata(path)),
            ),
        ] {
            world.write(file, &contents)?;
            let answer = world.land(&task, &sha).await?;
            assert_eq!(answer["error"], "checkout_dirty", "{file}: {answer}");
            match clean {
                Some(clean) => world.write(file, &clean)?,
                None => fs::remove_file(world.repo.join(file))?,
            }
        }

        let answer = world.land(&task, &sha).await?;
        assert_eq!(answer["landed"], true, "{answer}");
        assert_eq!(world.tip()?, sha);
        Ok(())
    })
}

#[test]
fn a_landing_finishes_when_its_caller_goes_away() -> Result<()> {
    with_world(async |world| {
        let sha = world.candidate("lane", &[("docs/lane.md", "x\n")], &world.base)?;
        let task = world.task(&[&sha]).await?;
        let (reached, go) = (world.shim.0.join("reached"), world.shim.0.join("go"));
        world.shim.arm(&[(
            "merge",
            1,
            When::Before,
            format!(
                "touch '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
                reached.display(),
                go.display()
            ),
        )])?;
        tokio::select! {
            answer = world.land(&task, &sha) => bail!("answered before git merge: {answer:?}"),
            waited = tokio::time::timeout(Duration::from_secs(20), async {
                let mut poll = tokio::time::interval(Duration::from_millis(10));
                while !reached.exists() {
                    poll.tick().await;
                }
            }) => waited.context("the landing never ran git merge")?,
        }

        // The call is dropped here, with Git still running.
        let held = !world.lock().await?;
        fs::write(&go, "")?;
        ensure!(held, "the dropped call gave its lock back");
        tokio::time::timeout(
            Duration::from_secs(20),
            world.client.query_one(
                "SELECT pg_advisory_lock(hashtext($1))",
                &[&format!("main_checkout_landing:{PROJECT}")],
            ),
        )
        .await
        .context("the landing never ended")??;

        // The lock is free only once the landing is complete.
        assert_eq!(world.tip()?, sha);
        assert_eq!(world.receipt(&task).await?.author, LANDER);
        assert_eq!(world.messages.stored.lock().unwrap().len(), 2);
        ensure!(world.unlock().await?, "the test took the lock");
        Ok(())
    })
}
