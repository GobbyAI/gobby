use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use gobby_core::bootstrap::RunMode;
use gobby_core::deployment::deployment_token;
use gobby_core::family::FamilyContext;
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use tokio::sync::watch;
use tokio::time::sleep;

use super::*;
use crate::completion_delivery::{COMPOSED_OP, EXISTING_OP, RETRY};
use crate::lease::{ActiveDaemonLease, LeaseMode, NamedLock};
use crate::lifecycle::backend::{BackendConfig, BackendSupervisor, SupervisorExit};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::lifecycle::worker_ops::WorkerOps;

const WAIT: Duration = Duration::from_secs(90);
const BARRIER: &str = "recovery.hook_barrier_classification";
const RECOVERY: &str = "recovery.completion_subscriber_recovery";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn records(home: &Path, file: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join(file))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn signal(pid: i32, signal: i32) -> std::io::Result<()> {
    // SAFETY: the pid comes from the test worker's private boot log.
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

async fn generation(ops: &WorkerOps, previous: u64) -> Result<u64> {
    timeout(WAIT, async {
        loop {
            ops.wait_for_attachment().await?;
            if let Some(client) = ops
                .current()
                .filter(|client| client.generation() != previous)
            {
                return Ok(client.generation());
            }
            // test-quality: allow SLEEP_IN_TEST -- wait_for_attachment also accepts the old generation
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("FIXTURE: wait for a distinct worker attachment")?
}

fn pid(home: &Path, spawn: u64) -> Result<i32> {
    let pid = records(home, "boots.jsonl")
        .iter()
        .find(|row| row["spawn"] == spawn)
        .and_then(|row| row["pid"].as_i64())
        .context("FIXTURE: missing worker boot record")?;
    let pid = i32::try_from(pid)?;
    ensure!(pid > 1, "FIXTURE: invalid worker PID");
    Ok(pid)
}

fn config(hub: &Hub) -> Result<BackendConfig> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = root.join("../../.venv/bin/python");
    ensure!(python.is_file(), "FIXTURE: missing checkout interpreter");
    let worker = root.join("tests/fixtures/completion_recovery_worker.py");
    let command = serde_json::to_string(&[python, worker])?;
    let mut config = BackendConfig::from_command_json(hub.home.path(), Some(&command))?;
    config
        .environment
        .insert("PYTHONPATH".into(), root.join("../../src").into_os_string());
    config
        .environment
        .insert("DATABASE_URL".into(), hub.database.url().into());
    config
        .environment
        .insert("GOBBY_TEST_PROTECT".into(), "1".into());
    config.heartbeat_interval = Duration::from_millis(100);
    Ok(config)
}

fn assert_acknowledged(rows: &[Value], run: Uuid, session: Uuid, spawn: u64) {
    let run = run.to_string();
    let matching: Vec<_> = rows
        .iter()
        .filter(|row| row["kind"] == "subscriber_ack" && row["run_id"] == run)
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "each subscriber must get exactly one acknowledged wake"
    );
    assert_eq!(matching[0]["spawn"], spawn);
    assert_eq!(matching[0]["session_id"], session.to_string());
}

#[tokio::test]
async fn queued_completions_recover_once_after_a_real_lease_rebind() -> Result<()> {
    let hub = Hub::new().await?;
    let home = hub.home.path();
    let (existing_run, existing_parent) = (Uuid::new_v4(), Uuid::new_v4());
    let (composed_run, composed_parent) = (Uuid::new_v4(), Uuid::new_v4());
    let (prior_run, prior_parent) = (Uuid::new_v4(), Uuid::new_v4());
    let composed = ComposedResult {
        status: "success".into(),
        run_id: composed_run,
        dirty_paths: Some(vec![]),
        terminal_reason: None,
        incomplete_step: None,
        remediation: None,
        signoff_message: Some("Retained completion".into()),
        error: None,
    };
    let result = composed.to_value();
    hub.seed_completion(prior_run, prior_parent, json!({}))
        .await?;

    let lease_pool = super::super::pool(hub.database.url())?;
    let token = deployment_token(home);
    let lease = Arc::new(NamedLock::new(ActiveDaemonLease::new(
        lease_pool,
        &MACHINE.to_string(),
        &token,
        LeaseMode::Hub,
    )?));
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?
        .context("FIXTURE: claim the fixture home")?;
    let recovery = Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        vec![],
        vec![],
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        15_000,
    ));
    let mut supervisor = BackendSupervisor::with_runner(
        Some(Arc::clone(&lease)),
        claim,
        config(&hub)?,
        RunnerMode::Rust,
    )
    .with_recovery(recovery);
    supervisor.configure_epoch_retirement(&mut *lease.lock_as("configure fixture").await);
    let ops = supervisor.worker_ops();
    let (stop, shutdown) = watch::channel(false);

    // Synchronize the queue separately from the real startup order. The old hand-offs must reach
    // their dispatch check only once a new worker can receive them, even under the control patch.
    let dispatch = RecoveryProgress::new();
    dispatch.begin_attempt(1);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let read_log = Arc::clone(&reads);
    let pending = hub.pending();
    let (delivery, delivery_stop) = completion_delivery(
        ops.clone(),
        HubPorts {
            pending: Arc::new(move |run| {
                lock(&read_log).push(run);
                pending(run)
            }),
            pool: Some(Arc::clone(&hub.pool)),
            ..super::Rereads::default().read()
        },
        dispatch.clone(),
    );

    let first = lease
        .lock_as("first fixture admission")
        .await
        .begin_lifetime(None)
        .await?
        .context("FIXTURE: first admission")?;
    let (loss, old_epoch) = {
        let held = lease.lock_as("observe first admission").await;
        (
            held.loss(),
            held.fence().context("FIXTURE: first fence")?.epoch,
        )
    };
    let admit = async |fence: Option<WriteFence>| {
        hub.pool
            .rebind_fence(fence.context("FIXTURE: acquired worker fence")?);
        Ok(())
    };
    let queue = async {
        let old_generation = generation(&ops, 0).await?;
        let old_pid = pid(home, 1)?;
        assert_eq!(
            hub.pending()(prior_run).await,
            Ok(0),
            "first startup acknowledged the control"
        );
        hub.seed_completion(existing_run, existing_parent, json!({}))
            .await?;
        hub.seed_completion(composed_run, composed_parent, json!({"completion": result}))
            .await?;
        let capture = hub.pool.capture_fence();
        assert!(
            capture.is_current(),
            "queue both under the old live admission"
        );
        assert_eq!(
            delivery
                .deliver_completion(super::super::existing(existing_run))
                .await,
            Ok(())
        );
        assert_eq!(
            delivery
                .deliver_completion(CompletionHandoff::Composed {
                    run_id: composed_run,
                    result: Some(composed),
                    message: "Agent completed".into(),
                })
                .await,
            Ok(())
        );
        assert!(capture.is_current(), "both were admitted before lease loss");
        loss.publish();
        Ok((old_generation, old_pid, capture))
    };
    let (exit, (old_generation, old_pid, old_capture)) = timeout(WAIT, async {
        tokio::try_join!(supervisor.run_admitting(shutdown.clone(), admit), queue)
    })
    .await
    .context("FIXTURE: first worker did not finish")??;
    assert_eq!(exit, SupervisorExit::LeaseLost);
    assert_eq!(
        signal(old_pid, 0).unwrap_err().raw_os_error(),
        Some(libc::ESRCH),
        "old worker was reaped"
    );
    assert!(ops.current().is_none(), "old attachment is gone");
    hub.pool.revoke_fence();

    let _second = lease
        .lock_as("replacement fixture admission")
        .await
        .begin_lifetime(Some(first))
        .await?
        .context("FIXTURE: lease reacquisition")?;
    let new_epoch = lease
        .lock_as("observe replacement admission")
        .await
        .fence()
        .context("FIXTURE: replacement fence")?
        .epoch;
    assert!(
        new_epoch > old_epoch,
        "the same supervisor acquired a new epoch"
    );
    let verify = async {
        timeout(WAIT, async {
            while !home.join("completion-recovery-parked").exists() {
                // test-quality: allow SLEEP_IN_TEST -- bounded wait for the real child to park
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("FIXTURE: replacement did not reach the recovery handoff")?;
        assert!(
            !old_capture.is_current(),
            "the captured admission cannot follow the pool"
        );
        assert_eq!(
            hub.pending()(existing_run).await,
            Ok(1),
            "existing subscriber waits for acknowledgement"
        );
        assert_eq!(
            hub.pending()(composed_run).await,
            Ok(1),
            "composed subscriber waits for acknowledgement"
        );
        assert_eq!(
            get_run_outcome(&hub.pool, composed_run).await?,
            DurableCompletion::Settled(result)
        );
        assert_eq!(
            hub.owner
                .query_one(
                    "SELECT status FROM agent_runs WHERE id = $1",
                    &[&existing_run]
                )
                .await?
                .get::<_, String>(0),
            "success"
        );
        let rows = records(home, "ops.jsonl");
        let replacement: Vec<_> = rows.iter().filter(|row| row["spawn"] == 2).collect();
        let barrier = replacement.iter().position(|row| row["name"] == BARRIER);
        let recovery = replacement.iter().position(|row| row["name"] == RECOVERY);
        assert!(
            matches!((barrier, recovery), (Some(b), Some(r)) if b < r),
            "subscriber recovery followed the hook barrier"
        );
        assert!(
            ops.current().is_none(),
            "replacement cannot serve before recovery acknowledgement"
        );
        std::fs::write(home.join("completion-recovery-release"), "release")?;
        let second_generation = generation(&ops, old_generation).await?;
        for run in [existing_run, composed_run] {
            assert_eq!(
                hub.pending()(run).await,
                Ok(0),
                "the acknowledged subscriber was deleted"
            );
        }

        dispatch.succeed(1, RecoverySlot::CompletionSubscriberRecovery);
        // test-quality: allow SLEEP_IN_TEST -- the regression is sending during the retry window
        sleep(3 * RETRY).await;
        let live_frames = |rows: Vec<Value>| {
            rows.into_iter()
                .filter(|row| row["name"] == EXISTING_OP || row["name"] == COMPOSED_OP)
                .collect::<Vec<_>>()
        };
        assert!(
            live_frames(records(home, "ops.jsonl")).is_empty(),
            "a hand-off was sent under the old admission"
        );
        assert!(
            lock(&reads).is_empty(),
            "neither old admission reread subscribers"
        );
        let fresh_run = Uuid::new_v4();
        hub.seed_run(fresh_run, Uuid::new_v4()).await?;
        hub.set_status(fresh_run, "success").await?;
        assert_eq!(
            delivery
                .deliver_completion(super::super::existing(fresh_run))
                .await,
            Ok(())
        );
        timeout(WAIT, async {
            while lock(&reads).as_slice() != [fresh_run] {
                // test-quality: allow SLEEP_IN_TEST -- wait for the real worker reply and reread
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("fresh admission did not complete")?;
        let frames = live_frames(records(home, "ops.jsonl"));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["spawn"], 2);
        assert_eq!(frames[0]["params"]["run_id"], fresh_run.to_string());

        signal(pid(home, 2)?, libc::SIGKILL)?;
        generation(&ops, second_generation).await?;
        let rows = records(home, "ops.jsonl");
        assert!(
            rows.iter()
                .any(|row| row["spawn"] == 3 && row["name"] == RECOVERY),
            "the later worker ran subscriber recovery"
        );
        assert_acknowledged(&rows, prior_run, prior_parent, 1);
        assert_acknowledged(&rows, existing_run, existing_parent, 2);
        assert_acknowledged(&rows, composed_run, composed_parent, 2);
        for run in [prior_run, existing_run, composed_run] {
            assert_eq!(hub.pending()(run).await, Ok(0));
        }
        stop.send(true)?;
        Ok(())
    };
    let (exit, ()) = timeout(WAIT * 2, async {
        tokio::try_join!(supervisor.run_admitting(shutdown, admit), verify)
    })
    .await
    .context("FIXTURE: replacement workers did not finish")??;
    assert_eq!(exit, SupervisorExit::Stopped);
    delivery_stop.stop().await;
    Ok(())
}
