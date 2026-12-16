//! Observe each healthy-generation hook and its worker notice.

use super::*;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionWriter};
use crate::lifecycle::stop::budget::NOTICE;
use crate::lifecycle::worker_ops::WorkerOps;

const BACK: &str = "restart_notice";

/// A rig whose driver owns worker admission, as production's does, over `native` steps.
fn admitted(script: Value, native: Vec<Registration>) -> (Rig, AdmissionHandle) {
    let home = tempfile::tempdir().expect("a temporary home");
    let ctx = FamilyContext::unconfigured();
    let progress = RecoveryProgress::new();
    let config = fixture_config(home.path(), &script);
    let (writer, admission) = AdmissionWriter::new();
    let driver = Arc::new(driver(&ctx, &progress, native, Vec::new()).with_admission(writer));
    let supervisor = supervisor(home.path(), config, RunnerMode::Rust, driver.clone());
    let rig = Rig {
        home,
        ctx,
        progress,
        driver,
        supervisor,
    };
    (rig, admission)
}

fn backs(home: &Path, spawn: u64) -> Vec<Value> {
    spawn_records(home, spawn, "op")
        .into_iter()
        .filter(|record| record["name"] == BACK)
        .collect()
}

async fn ready(home: &Path, ops: &WorkerOps, spawn: u64) {
    assert!(
        wait_until(SPAWN_WAIT, || {
            op_call(home, spawn, READY).is_some()
                && ops
                    .current()
                    .is_some_and(|client| client.generation() == spawn)
        })
        .await,
        "generation {spawn} reached readiness and attached"
    );
}

fn crash(home: &Path, spawn: u64) {
    std::fs::write(home.join(format!("recovery-exit-{spawn}")), "exit")
        .expect("the fixture observes its own exit marker");
}

async fn back_arrived(home: &Path, spawn: u64) -> bool {
    wait_until(NOTICE, || !backs(home, spawn).is_empty()).await
}

#[derive(Default)]
struct HeldAgentReconciliation {
    entered: Notify,
    release: Notify,
}

impl NativeRecoveryStep for HeldAgentReconciliation {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(StepOutput::Done)
        })
    }
}

#[tokio::test]
async fn open_admission_can_dispatch_a_native_terminal_create() -> Result<()> {
    let gate = Arc::new(HeldAgentReconciliation::default());
    let recovery = RecoveryRegistry::default();
    recovery
        .register(
            FAMILY,
            RecoverySlot::AgentRunReconciliation,
            StepTiming::EveryStart,
            gate.clone(),
        )
        .expect("the synthetic reconciliation slot is available");
    let (mut rig, admission) = admitted(json!({}), recovery.freeze());
    let ops = rig.supervisor.worker_ops();
    let reply = supervise(&mut rig.supervisor, async {
        timeout(SPAWN_WAIT, gate.entered.notified())
            .await
            .context("the supervisor reaches the held recovery step")?;
        // If admission is already open, test dispatch while recovery is still held.
        // Otherwise, let the generation finish and dispatch as soon as it opens.
        if !admission.is_open() {
            gate.release.notify_one();
        }
        let generation = admission.snapshot().generation;
        timeout(SPAWN_WAIT, admission.wait_open(generation))
            .await
            .context("the generation opens admission")?
            .map_err(|_| anyhow::anyhow!("the generation ended before opening admission"))?;
        let result = ops
            .invoke(
                "spawn_web_terminal",
                json!({
                    "project_id": "00000000-0000-4000-8000-000000000001",
                    "rows": 24,
                    "cols": 80,
                    "cwd": null,
                    "command": ["/bin/sh"],
                    "terminal_theme": null
                }),
                tokio::time::Instant::now() + NOTICE,
            )
            .await;
        gate.release.notify_one();
        result.map_err(|error| {
            anyhow::anyhow!(
                "an admitted Native terminal create could not reach the worker: {error:?}"
            )
        })
    })
    .await?;
    assert_eq!(reply["success"], true);
    Ok(())
}

#[tokio::test]
async fn back_exactly_once_after_healthy_respawn() {
    let (mut rig, _admission) = admitted(
        json!({"record_back": true, "exit_on_spawn_marker": true}),
        Vec::new(),
    );
    let home = rig.home.path();
    let ops = rig.supervisor.worker_ops();
    let observed = supervise(&mut rig.supervisor, async {
        let mut observed = Vec::new();
        for spawn in 1..=3 {
            ready(home, &ops, spawn).await;
            observed.push(back_arrived(home, spawn).await);
            if spawn < 3 {
                crash(home, spawn);
            }
        }
        observed
    })
    .await;
    assert_eq!(
        observed, [true; 3],
        "the start and both healthy respawns sent BACK"
    );
    for spawn in 1..=3 {
        let records = backs(home, spawn);
        assert_eq!(records.len(), 1, "BACK count for generation {spawn}");
        assert_eq!(records[0]["params"]["notice"], "back");
        let timeout = records[0]["params"]["timeout_seconds"]
            .as_str()
            .expect("timeout seconds are decimal text")
            .parse::<f64>()
            .expect("a decimal timeout");
        assert!(timeout > 0.0 && timeout <= NOTICE.as_secs_f64());
    }
}

/// A failed drain leaves the barrier incomplete, which seals the generation shut: it never
/// opens, so it gets no BACK.
#[tokio::test]
async fn no_back_for_a_generation_whose_admission_never_opens() {
    let (mut rig, _admission) = admitted(
        json!({
            "record_back": true,
            "by_spawn": {"1": {(DRAIN): {"op_failed": "probe drain failure"}}}
        }),
        Vec::new(),
    );
    let home = rig.home.path();
    let ops = rig.supervisor.worker_ops();
    let clean_sent = supervise(&mut rig.supervisor, async {
        ready(home, &ops, 2).await;
        back_arrived(home, 2).await
    })
    .await;
    assert_eq!(
        failed_steps(home, 1),
        Some(json!([
            "hook_inbox_drain",
            "periodic_monitor_not_admittable"
        ]))
    );
    assert!(backs(home, 1).is_empty(), "a failed order sent no BACK");
    assert!(
        clean_sent,
        "the proven recorder sees BACK only on the clean successor"
    );
    assert_eq!(backs(home, 2).len(), 1);
}

#[tokio::test]
async fn after_healthy_runs_once_per_healthy_spawn() {
    let (family, entries) = spawn_kinds();
    let mut rig = Rig::with(json!({"exit_on_spawn_marker": true}), Vec::new(), entries);
    let home = rig.home.path();
    let ops = rig.supervisor.worker_ops();
    let observed = supervise(&mut rig.supervisor, async {
        ready(home, &ops, 1).await;
        let first = wait_until(NOTICE, || family.healthy_calls() >= 1).await;
        crash(home, 1);
        ready(home, &ops, 2).await;
        let second = wait_until(NOTICE, || family.healthy_calls() >= 2).await;
        (first, second)
    })
    .await;
    assert_eq!(
        observed,
        (true, true),
        "after_healthy ran in each generation"
    );
    assert_eq!(family.healthy_calls(), 2);
}

/// Python's runner sends BACK once its subsystems started, whichever of them failed. A failed
/// step that cannot open admission leaves an opened generation serving, so it still gets BACK.
#[tokio::test]
async fn back_sent_for_an_open_generation_with_a_failed_non_opening_step() {
    let step = Scripted::new(|call| {
        if call == 0 {
            Err(HookError::Ordinary {
                message: "probe non-barrier failure".into(),
            })
        } else {
            Ok(StepOutput::Done)
        }
    });
    let registry = RecoveryRegistry::default();
    registry
        .register(
            FAMILY,
            RecoverySlot::AgentLifecycleMonitor,
            StepTiming::EveryStart,
            step,
        )
        .expect("the synthetic monitor slot is available");
    let (mut rig, admission) = admitted(
        json!({"record_back": true, "exit_on_spawn_marker": true}),
        registry.freeze(),
    );
    let home = rig.home.path();
    let ops = rig.supervisor.worker_ops();
    let sent = supervise(&mut rig.supervisor, async {
        ready(home, &ops, 1).await;
        assert_eq!(
            failed_steps(home, 1),
            Some(json!([
                "agent_lifecycle_monitor",
                "periodic_monitor_not_admittable"
            ]))
        );
        assert!(
            matches!(
                timeout(SPAWN_WAIT, admission.wait_open(1)).await,
                Ok(Ok(()))
            ),
            "the failed step left generation 1 open"
        );
        let first = back_arrived(home, 1).await;
        crash(home, 1);
        ready(home, &ops, 2).await;
        (first, back_arrived(home, 2).await)
    })
    .await;
    assert_eq!(
        sent,
        (true, true),
        "the open generation with a failed step and its clean successor each sent BACK"
    );
    assert_eq!(backs(home, 1).len(), 1);
    assert_eq!(failed_steps(home, 2), Some(json!([])));
    assert_eq!(backs(home, 2).len(), 1);
}

#[tokio::test]
async fn no_back_without_a_recovery_driver() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .unwrap()
        .unwrap();
    let config = fixture_config(home, &json!({"record_back": true}));
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let ops = supervisor.worker_ops();
    supervise(&mut supervisor, async {
        assert!(wait_until(SPAWN_WAIT, || ops.current().is_some()).await);
        assert!(
            !back_arrived(home, 1).await,
            "an attached worker with no order sends no BACK"
        );
    })
    .await;
    assert!(backs(home, 1).is_empty());
}
