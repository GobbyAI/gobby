use anyhow::Result;
use gobby_core::git_child::run_git_in_held_directory_capped;
use gobby_core::held_directory;
use tokio::process::Command;

use super::*;
use crate::merge::tests::divergent_checkout;

const TOPIC: &str = "refs/heads/topic";

#[tokio::test]
async fn disconnect_before_dispatch_aborts_the_ref_lock_without_switching() -> Result<()> {
    let (branch, head, expected) = exercise_disconnect(false).await?;
    assert_eq!(branch, "main");
    assert_eq!(head, expected);
    Ok(())
}

#[tokio::test]
async fn disconnected_dispatched_worker_keeps_target_locked_through_switch() -> Result<()> {
    let (branch, head, expected) = exercise_disconnect(true).await?;
    assert_eq!(branch, "topic");
    assert_eq!(head, expected);
    Ok(())
}

#[tokio::test]
async fn timeout_after_dispatch_reports_unsettled_while_worker_keeps_ownership() -> Result<()> {
    let (dispatched, observed_dispatch) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let (settled, mut observed_settlement) = oneshot::channel();
    let deadline = Instant::now() + Duration::from_millis(100);
    let request = tokio::spawn(run_owned(deadline, move |_, started| async move {
        started.store(true, Ordering::Release);
        dispatched.send(()).expect("report dispatch");
        released.await.expect("let worker settle");
        settled.send(()).expect("report settlement");
        Ok(SwitchOutcome::Switched)
    }));
    observed_dispatch.await?;
    assert!(matches!(request.await?, Err(SwitchError::Unsettled)));
    assert!(matches!(
        observed_settlement.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    release.send(()).expect("release detached worker");
    observed_settlement.await?;
    Ok(())
}

#[tokio::test]
async fn reftable_is_refused_before_dispatch() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().canonicalize()?;
    let init = std::process::Command::new("git")
        .current_dir(&root)
        .env("LC_ALL", "C")
        .args(["init", "-b", "main", "--ref-format=reftable"])
        .output()?;
    if !init.status.success() && String::from_utf8_lossy(&init.stderr).contains("unknown option") {
        return Ok(());
    }
    assert!(init.status.success());
    let repo = Repository::open(&root, TIMEOUT)
        .await
        .expect("reftable fixture checkout");
    assert_eq!(
        require_files_backend(&repo).await,
        Err(SwitchError::Refused)
    );
    assert_eq!(repo.branch().await.expect("unchanged branch"), "main");
    Ok(())
}

async fn exercise_disconnect(dispatched: bool) -> Result<(String, String, String)> {
    let fixture = divergent_checkout()?;
    let root = fixture.path().canonicalize()?;
    let repo = Arc::new(
        Repository::open(&root, TIMEOUT)
            .await
            .expect("fixture checkout"),
    );
    let main = repo.oid("HEAD").await.expect("original HEAD");
    let target = repo.oid(TOPIC).await.expect("topic HEAD");
    let worker_repo = Arc::clone(&repo);
    let worker_target = target.clone();
    let (prepared, ready) = oneshot::channel();
    let (proceed, resume) = oneshot::channel();
    let (finished, settled) = oneshot::channel();
    let deadline = Instant::now() + TIMEOUT;
    let request = tokio::spawn(run_owned(
        deadline,
        move |mut cancelled, started| async move {
            let mut lock = RefLock::prepare(&worker_repo, TOPIC, &worker_target, deadline).await?;
            assert!(lock.is_held());
            started.store(dispatched, Ordering::Release);
            prepared.send(()).expect("report prepared lock");
            if dispatched {
                let directory = held_directory::open(worker_repo.root()).expect("checkout fd");
                let mut child = Command::new("sh");
                child.args([
                    "-c",
                    ": > child-started; while test ! -e child-release; do sleep .02; done",
                ]);
                let settled = run_git_in_held_directory_capped(
                    &directory.into(),
                    child,
                    deadline.saturating_duration_since(Instant::now()),
                    1024,
                )
                .await
                .expect("held child settles after disconnect");
                assert!(settled.status.success());
            }
            timeout_at(deadline, resume)
                .await
                .expect("worker resumes before deadline")
                .expect("resume worker");
            assert!(client_disconnected(&mut cancelled));
            assert!(lock.is_held());
            if dispatched {
                let output = worker_repo
                    .run(&["switch", "--no-guess", "--", "topic"])
                    .await?;
                assert_eq!(output.status, GitExit::Code(0));
                assert_eq!(worker_repo.oid("HEAD").await?, worker_target);
                assert!(lock.is_held());
            }
            assert!(lock.release().await?.success());
            finished.send(()).expect("report settled lock");
            Ok(SwitchOutcome::Switched)
        },
    ));
    timeout_at(deadline, ready).await??;
    if dispatched {
        timeout_at(deadline, async {
            while !root.join("child-started").is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
    }
    request.abort();
    assert!(matches!(request.await, Err(error) if error.is_cancelled()));
    let competing = repo
        .run(&["update-ref", TOPIC, &main, &target])
        .await
        .expect("competing Git");
    assert_ne!(competing.status, GitExit::Code(0));
    assert_eq!(repo.oid(TOPIC).await.expect("held ref"), target);
    if dispatched {
        std::fs::write(root.join("child-release"), "release\n")?;
    }
    proceed.send(()).expect("let detached worker settle");
    timeout_at(deadline, settled).await??;
    assert!(!root.join(".git/refs/heads/topic.lock").exists());
    assert_eq!(repo.oid(TOPIC).await.expect("verified ref"), target);
    let head = repo.oid("HEAD").await.expect("settled HEAD");
    let branch = repo.branch().await.expect("settled branch");
    Ok((branch, head, if dispatched { target } else { main }))
}
