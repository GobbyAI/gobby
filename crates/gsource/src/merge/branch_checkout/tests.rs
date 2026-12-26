use anyhow::Result;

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
    request.abort();
    assert!(matches!(request.await, Err(error) if error.is_cancelled()));
    let competing = repo
        .run(&["update-ref", TOPIC, &main, &target])
        .await
        .expect("competing Git");
    assert_ne!(competing.status, GitExit::Code(0));
    assert_eq!(repo.oid(TOPIC).await.expect("held ref"), target);
    proceed.send(()).expect("let detached worker settle");
    timeout_at(deadline, settled).await??;
    assert!(!root.join(".git/refs/heads/topic.lock").exists());
    assert_eq!(repo.oid(TOPIC).await.expect("verified ref"), target);
    let head = repo.oid("HEAD").await.expect("settled HEAD");
    let branch = repo.branch().await.expect("settled branch");
    Ok((branch, head, if dispatched { target } else { main }))
}
