use std::sync::Arc;

use tokio::task::JoinHandle;

use super::{
    BarrierOutcome, BarrierProvenance, NativeRecoveryStep, Reached, RecoveryProgress,
    RecoveryRefused, RecoveryRegistry, RecoverySlot, Registration, StepInput, StepOutput,
    StepTiming, Unsatisfied, barrier_complete,
};
use crate::family::FamilyContext;
use crate::family::lifecycle::HookError;
use crate::route_family::BoxFut;

/// A step the registry only stores; no test runs it.
struct Idle;

impl NativeRecoveryStep for Idle {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async { Ok(StepOutput::Done) })
    }
}

fn idle() -> Arc<dyn NativeRecoveryStep> {
    Arc::new(Idle)
}

fn held(registrations: &[Registration]) -> Vec<(&'static str, RecoverySlot, StepTiming)> {
    registrations
        .iter()
        .map(|registration| (registration.family, registration.slot, registration.timing))
        .collect()
}

/// Lets every spawned task run until it finishes or parks on the progress channel.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

async fn joined<T>(handle: JoinHandle<T>) -> T {
    handle.await.expect("the waiter task panicked")
}

fn outcome(
    settled: bool,
    session_recovery_safe: bool,
    excluded: &[&str],
    queued_runs: &[&str],
    queued_sessions: &[&str],
) -> BarrierOutcome {
    let owned = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
    BarrierOutcome {
        settled,
        session_recovery_safe,
        excluded_session_ids: owned(excluded),
        queued_run_ids: owned(queued_runs),
        queued_session_ids: owned(queued_sessions),
    }
}

#[test]
fn registration_takes_a_declared_slot_once() {
    let registry = RecoveryRegistry::default();

    let first = registry.register(
        "family_one",
        RecoverySlot::SandboxReaping,
        StepTiming::EveryStart,
        idle(),
    );
    let second = registry.register(
        "family_two",
        RecoverySlot::SandboxReaping,
        StepTiming::EveryStart,
        idle(),
    );

    assert_eq!(first, Ok(()));
    assert_eq!(
        second,
        Err(RecoveryRefused::SlotTaken {
            slot: RecoverySlot::SandboxReaping,
            holder: "family_one",
        }),
        "a second registration of a slot must name the family that holds it"
    );
    assert_eq!(
        held(&registry.freeze()),
        vec![(
            "family_one",
            RecoverySlot::SandboxReaping,
            StepTiming::EveryStart
        )]
    );
}

#[test]
fn a_once_per_process_registration_of_a_barrier_slot_is_refused() {
    let registry = RecoveryRegistry::default();

    for slot in [
        RecoverySlot::HookInboxDrain,
        RecoverySlot::HookBarrierClassification,
    ] {
        assert_eq!(
            registry.register("family_one", slot, StepTiming::OncePerProcess, idle()),
            Err(RecoveryRefused::BarrierSlotOncePerProcess { slot }),
            "a once-per-process registration of {slot:?} must be refused"
        );
    }
    for (slot, timing) in [
        (RecoverySlot::HookInboxDrain, StepTiming::EveryStart),
        (
            RecoverySlot::HookBarrierClassification,
            StepTiming::EveryStart,
        ),
        (RecoverySlot::SandboxReaping, StepTiming::OncePerProcess),
    ] {
        assert_eq!(
            registry.register("family_two", slot, timing, idle()),
            Ok(()),
            "{slot:?} with {timing:?} must be accepted"
        );
    }

    assert_eq!(
        held(&registry.freeze()),
        vec![
            (
                "family_two",
                RecoverySlot::HookInboxDrain,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::HookBarrierClassification,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::SandboxReaping,
                StepTiming::OncePerProcess
            ),
        ],
        "the refused registrations must not be held"
    );
}

#[test]
fn a_once_per_process_registration_of_a_hold_slot_is_refused() {
    let registry = RecoveryRegistry::default();
    let hold_slots = [
        RecoverySlot::DeadHandoffResume,
        RecoverySlot::WakeReplayOpen,
        RecoverySlot::CompletionSubscriberRecovery,
        RecoverySlot::PipelineRecovery,
    ];
    for slot in hold_slots {
        assert_eq!(
            registry.register("family_one", slot, StepTiming::OncePerProcess, idle()),
            Err(RecoveryRefused::HoldSlotOncePerProcess { slot }),
            "a once-per-process registration of {slot:?} must be refused"
        );
    }
    for slot in hold_slots {
        assert_eq!(
            registry.register("family_two", slot, StepTiming::EveryStart, idle()),
            Ok(()),
            "{slot:?} must be accepted with every-start timing"
        );
    }
    assert_eq!(
        registry.register(
            "family_two",
            RecoverySlot::CronScheduler,
            StepTiming::OncePerProcess,
            idle()
        ),
        Ok(())
    );

    assert_eq!(
        held(&registry.freeze()),
        [
            (
                "family_two",
                RecoverySlot::DeadHandoffResume,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::WakeReplayOpen,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::CompletionSubscriberRecovery,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::CronScheduler,
                StepTiming::OncePerProcess
            ),
            (
                "family_two",
                RecoverySlot::PipelineRecovery,
                StepTiming::EveryStart
            ),
        ],
        "freeze must contain only the accepted registrations"
    );
}

#[test]
fn only_slots_with_a_queued_session_hold_install_a_hold() {
    for (slot, installs_hold) in [
        (RecoverySlot::PendingInteractionExpire, false),
        (RecoverySlot::FeedbackOrphanMark, false),
        (RecoverySlot::MemoryDreamReconcile, false),
        (RecoverySlot::WorktreeDeleteRecovery, false),
        (RecoverySlot::CommunicationsStart, false),
        (RecoverySlot::HookInboxDrain, false),
        (RecoverySlot::HookBarrierClassification, false),
        (RecoverySlot::RestartSessionReconciliation, false),
        (RecoverySlot::DeadHandoffResume, true),
        (RecoverySlot::WakeReplayOpen, true),
        (RecoverySlot::AgentRunReconciliation, false),
        (RecoverySlot::SandboxReaping, false),
        (RecoverySlot::CompletionSubscriberRecovery, true),
        (RecoverySlot::CoreServices, false),
        (RecoverySlot::NodeMachineLocalLifecycle, false),
        (RecoverySlot::AgentLifecycleMonitor, false),
        (RecoverySlot::CronScheduler, false),
        (RecoverySlot::PipelineRecovery, true),
        (RecoverySlot::SystemAutomationStart, false),
        (RecoverySlot::RecoveryReady, false),
    ] {
        assert_eq!(slot.installs_hold(), installs_hold, "{slot:?}");
    }
}

#[test]
fn a_native_registration_of_the_worker_owned_slot_is_refused() {
    let slot = RecoverySlot::RecoveryReady;
    for timing in [StepTiming::EveryStart, StepTiming::OncePerProcess] {
        let registry = RecoveryRegistry::default();
        assert_eq!(
            registry.register("family_one", slot, timing, idle()),
            Err(RecoveryRefused::WorkerOwnedSlot { slot }),
            "{slot:?} with {timing:?} must be refused"
        );
        assert!(registry.freeze().is_empty());
    }
}

#[test]
fn only_recovery_ready_is_worker_owned() {
    for (slot, worker_owned) in [
        (RecoverySlot::PendingInteractionExpire, false),
        (RecoverySlot::FeedbackOrphanMark, false),
        (RecoverySlot::MemoryDreamReconcile, false),
        (RecoverySlot::WorktreeDeleteRecovery, false),
        (RecoverySlot::CommunicationsStart, false),
        (RecoverySlot::HookInboxDrain, false),
        (RecoverySlot::HookBarrierClassification, false),
        (RecoverySlot::RestartSessionReconciliation, false),
        (RecoverySlot::DeadHandoffResume, false),
        (RecoverySlot::WakeReplayOpen, false),
        (RecoverySlot::AgentRunReconciliation, false),
        (RecoverySlot::SandboxReaping, false),
        (RecoverySlot::CompletionSubscriberRecovery, false),
        (RecoverySlot::CoreServices, false),
        (RecoverySlot::NodeMachineLocalLifecycle, false),
        (RecoverySlot::AgentLifecycleMonitor, false),
        (RecoverySlot::CronScheduler, false),
        (RecoverySlot::PipelineRecovery, false),
        (RecoverySlot::SystemAutomationStart, false),
        (RecoverySlot::RecoveryReady, true),
    ] {
        assert_eq!(slot.worker_owned(), worker_owned, "{slot:?}");
    }
}

#[test]
fn a_register_after_freeze_is_refused() {
    let registry = RecoveryRegistry::default();
    let frozen = registry.freeze();

    let late = registry.register(
        "family_one",
        RecoverySlot::AgentLifecycleMonitor,
        StepTiming::EveryStart,
        idle(),
    );

    assert!(frozen.is_empty());
    assert_eq!(late, Err(RecoveryRefused::Frozen));
    assert!(
        registry.clone().freeze().is_empty(),
        "a refused late registration must not be held by any clone"
    );
}

#[test]
fn freeze_returns_the_registrations_in_slot_order() {
    let registry = RecoveryRegistry::default();
    let shared = registry.clone();
    for (family, slot) in [
        ("family_one", RecoverySlot::SandboxReaping),
        ("family_two", RecoverySlot::HookInboxDrain),
        ("family_three", RecoverySlot::PendingInteractionExpire),
    ] {
        assert_eq!(
            shared.register(family, slot, StepTiming::EveryStart, idle()),
            Ok(())
        );
    }

    assert_eq!(
        held(&registry.freeze()),
        vec![
            (
                "family_three",
                RecoverySlot::PendingInteractionExpire,
                StepTiming::EveryStart
            ),
            (
                "family_two",
                RecoverySlot::HookInboxDrain,
                StepTiming::EveryStart
            ),
            (
                "family_one",
                RecoverySlot::SandboxReaping,
                StepTiming::EveryStart
            ),
        ]
    );
}

#[tokio::test]
async fn wait_reached_holds_until_the_current_spawn_publishes_the_slot() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    let waiter = tokio::spawn({
        let progress = progress.clone();
        async move { progress.wait_reached(RecoverySlot::HookInboxDrain).await }
    });

    progress.publish(1, RecoverySlot::PendingInteractionExpire);
    settle().await;
    assert!(
        !waiter.is_finished(),
        "a waiter on HookInboxDrain must not return before the spawn passes it"
    );

    progress.publish(1, RecoverySlot::HookInboxDrain);
    let reached = joined(waiter).await;

    assert_eq!(reached.spawn, 1);
    assert_eq!(reached.last, Some(RecoverySlot::HookInboxDrain));
    assert!(!reached.complete);
}

#[tokio::test]
async fn a_respawn_never_releases_a_waiter_on_the_previous_spawns_progress() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.publish(1, RecoverySlot::RecoveryReady);
    progress.complete(1);
    progress.begin_spawn(2);
    let waiter = tokio::spawn({
        let progress = progress.clone();
        async move { progress.wait_reached(RecoverySlot::HookInboxDrain).await }
    });

    settle().await;
    assert!(
        !waiter.is_finished(),
        "spawn 1's completed progress must not release a waiter in spawn 2"
    );

    progress.publish(2, RecoverySlot::HookInboxDrain);
    let reached = joined(waiter).await;

    assert_eq!(reached.spawn, 2);
    assert_eq!(reached.last, Some(RecoverySlot::HookInboxDrain));
}

#[tokio::test]
async fn a_failed_slot_is_passed_and_named_in_failed() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    let waiter = tokio::spawn({
        let progress = progress.clone();
        async move { progress.wait_reached(RecoverySlot::HookInboxDrain).await }
    });

    settle().await;
    assert!(
        !waiter.is_finished(),
        "a waiter on HookInboxDrain must not return before the slot is passed"
    );

    progress.fail(1, RecoverySlot::HookInboxDrain);
    let reached = joined(waiter).await;
    assert_eq!(reached.spawn, 1);
    assert_eq!(reached.failed, vec![RecoverySlot::HookInboxDrain]);

    progress.publish(1, RecoverySlot::HookBarrierClassification);
    let later = progress.current();
    assert_eq!(later.last, Some(RecoverySlot::HookBarrierClassification));
    assert_eq!(
        later.failed,
        vec![RecoverySlot::HookInboxDrain],
        "a later publication must keep the failure"
    );
}

#[test]
fn begin_spawn_is_a_no_op_for_the_current_spawn() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.publish(1, RecoverySlot::PendingInteractionExpire);

    progress.begin_spawn(1);
    let same = progress.current();
    assert_eq!(same.spawn, 1);
    assert_eq!(
        same.last,
        Some(RecoverySlot::PendingInteractionExpire),
        "begin_spawn for the current spawn must keep its progress"
    );

    progress.begin_spawn(2);
    assert_eq!(
        progress.current(),
        Reached {
            spawn: 2,
            last: None,
            failed: vec![],
            succeeded: vec![],
            complete: false,
        }
    );
}

#[test]
fn begin_attempt_resets_the_current_spawn() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.fail(1, RecoverySlot::PendingInteractionExpire);
    assert_eq!(
        progress.current(),
        Reached {
            spawn: 1,
            last: Some(RecoverySlot::PendingInteractionExpire),
            failed: vec![RecoverySlot::PendingInteractionExpire],
            succeeded: vec![],
            complete: false,
        }
    );

    progress.begin_attempt(1);

    assert_eq!(
        progress.current(),
        Reached {
            spawn: 1,
            last: None,
            failed: vec![],
            succeeded: vec![],
            complete: false,
        },
        "begin_attempt must give a retried spawn a fresh failure set"
    );
}

#[test]
fn the_fail_closed_outcome_is_unsettled_and_unsafe() {
    assert_eq!(
        BarrierOutcome::fail_closed(),
        outcome(false, false, &[], &[], &[])
    );
}

#[test]
fn barrier_complete_needs_success_and_a_safe_flag() {
    let cases = [
        (outcome(false, true, &["s1"], &[], &[]), true),
        (outcome(true, true, &[], &[], &[]), true),
        (outcome(false, true, &["c1"], &["r1"], &["c1"]), true),
        (outcome(false, false, &[], &[], &[]), false),
        (BarrierOutcome::fail_closed(), false),
    ];

    for (index, (payload, expected)) in cases.iter().enumerate() {
        assert_eq!(
            barrier_complete(BarrierProvenance::Succeeded, payload),
            *expected,
            "case {index} under a classification that returned"
        );
        assert!(
            !barrier_complete(BarrierProvenance::Failed, payload),
            "case {index} must be incomplete under a classification that failed"
        );
    }
}

#[tokio::test]
async fn a_waiter_whose_prerequisite_failed_is_not_satisfied() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    let waiter = tokio::spawn({
        let progress = progress.clone();
        async move {
            progress
                .wait_satisfied(&[
                    RecoverySlot::MemoryDreamReconcile,
                    RecoverySlot::FeedbackOrphanMark,
                ])
                .await
        }
    });

    progress.succeed(1, RecoverySlot::FeedbackOrphanMark);
    settle().await;
    assert!(
        !waiter.is_finished(),
        "the waiter must hold until the later prerequisite is passed"
    );

    progress.fail(1, RecoverySlot::MemoryDreamReconcile);

    assert_eq!(
        joined(waiter).await,
        Err(Unsatisfied {
            spawn: 1,
            slot: RecoverySlot::MemoryDreamReconcile,
        })
    );
}

#[tokio::test]
async fn a_waiter_whose_prerequisites_passed_is_satisfied() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    let waiter = tokio::spawn({
        let progress = progress.clone();
        async move {
            progress
                .wait_satisfied(&[
                    RecoverySlot::MemoryDreamReconcile,
                    RecoverySlot::FeedbackOrphanMark,
                ])
                .await
        }
    });

    progress.succeed(1, RecoverySlot::FeedbackOrphanMark);
    progress.succeed(1, RecoverySlot::MemoryDreamReconcile);

    assert_eq!(
        joined(waiter).await,
        Ok(Reached {
            spawn: 1,
            last: Some(RecoverySlot::MemoryDreamReconcile),
            failed: vec![],
            succeeded: vec![
                RecoverySlot::FeedbackOrphanMark,
                RecoverySlot::MemoryDreamReconcile,
            ],
            complete: false,
        })
    );
}

#[tokio::test]
async fn a_failure_outside_the_named_prerequisites_does_not_block() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.succeed(1, RecoverySlot::MemoryDreamReconcile);
    progress.fail(1, RecoverySlot::HookInboxDrain);
    progress.publish(1, RecoverySlot::AgentLifecycleMonitor);

    let satisfied = progress
        .wait_satisfied(&[RecoverySlot::MemoryDreamReconcile])
        .await;

    let reached = satisfied.expect("a failure outside the prerequisites must not block");
    assert_eq!(reached.spawn, 1);
    assert_eq!(
        reached.failed,
        vec![RecoverySlot::HookInboxDrain],
        "the satisfied waiter must still see the unrelated failure"
    );
}

#[tokio::test]
async fn a_waiter_on_a_published_but_not_succeeded_slot_is_not_satisfied() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    let gated = tokio::spawn({
        let progress = progress.clone();
        async move {
            progress
                .wait_satisfied(&[RecoverySlot::CronScheduler])
                .await
        }
    });
    let observer = tokio::spawn({
        let progress = progress.clone();
        async move { progress.wait_reached(RecoverySlot::CronScheduler).await }
    });

    settle().await;
    assert!(
        !gated.is_finished(),
        "the gated waiter must hold until CronScheduler is passed"
    );
    assert!(
        !observer.is_finished(),
        "the observer must hold until CronScheduler is passed"
    );

    progress.publish(1, RecoverySlot::CronScheduler);

    assert_eq!(
        joined(gated).await,
        Err(Unsatisfied {
            spawn: 1,
            slot: RecoverySlot::CronScheduler,
        }),
        "a slot passed for position only is not a success"
    );
    let reached = joined(observer).await;
    assert_eq!(reached.spawn, 1);
    assert_eq!(reached.last, Some(RecoverySlot::CronScheduler));
}

#[tokio::test]
async fn complete_releases_waiters_with_the_failure_visible() {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.fail(1, RecoverySlot::MemoryDreamReconcile);
    let both = tokio::spawn({
        let progress = progress.clone();
        async move {
            progress
                .wait_satisfied(&[
                    RecoverySlot::MemoryDreamReconcile,
                    RecoverySlot::CronScheduler,
                ])
                .await
        }
    });
    let unrun = tokio::spawn({
        let progress = progress.clone();
        async move {
            progress
                .wait_satisfied(&[RecoverySlot::CronScheduler])
                .await
        }
    });
    let observer = tokio::spawn({
        let progress = progress.clone();
        async move { progress.wait_reached(RecoverySlot::CronScheduler).await }
    });

    settle().await;
    for (name, finished) in [
        ("waiter A", both.is_finished()),
        ("waiter B", unrun.is_finished()),
        ("observer C", observer.is_finished()),
    ] {
        assert!(!finished, "{name} must hold until the spawn completes");
    }

    progress.complete(1);

    assert_eq!(
        joined(both).await,
        Err(Unsatisfied {
            spawn: 1,
            slot: RecoverySlot::MemoryDreamReconcile,
        }),
        "waiter A must name its first prerequisite that did not succeed"
    );
    assert_eq!(
        joined(unrun).await,
        Err(Unsatisfied {
            spawn: 1,
            slot: RecoverySlot::CronScheduler,
        }),
        "waiter B's prerequisite never ran"
    );
    let reached = joined(observer).await;
    assert_eq!(reached.spawn, 1);
    assert!(reached.complete);
    assert_eq!(reached.failed, vec![RecoverySlot::MemoryDreamReconcile]);
}

#[test]
fn the_three_named_owner_slots_exist_with_their_phase() {
    assert!(
        RecoverySlot::PendingInteractionExpire.pre_spawn(),
        "PendingInteractionExpire runs before the worker spawns"
    );
    assert!(!RecoverySlot::SandboxReaping.pre_spawn());
    assert!(!RecoverySlot::PipelineRecovery.pre_spawn());
}

#[test]
fn slot_names_are_snake_case_slot_names() {
    let expected = [
        (
            RecoverySlot::PendingInteractionExpire,
            "pending_interaction_expire",
        ),
        (RecoverySlot::FeedbackOrphanMark, "feedback_orphan_mark"),
        (RecoverySlot::MemoryDreamReconcile, "memory_dream_reconcile"),
        (
            RecoverySlot::WorktreeDeleteRecovery,
            "worktree_delete_recovery",
        ),
        (RecoverySlot::CommunicationsStart, "communications_start"),
        (RecoverySlot::HookInboxDrain, "hook_inbox_drain"),
        (
            RecoverySlot::HookBarrierClassification,
            "hook_barrier_classification",
        ),
        (
            RecoverySlot::RestartSessionReconciliation,
            "restart_session_reconciliation",
        ),
        (RecoverySlot::DeadHandoffResume, "dead_handoff_resume"),
        (RecoverySlot::WakeReplayOpen, "wake_replay_open"),
        (
            RecoverySlot::AgentRunReconciliation,
            "agent_run_reconciliation",
        ),
        (RecoverySlot::SandboxReaping, "sandbox_reaping"),
        (
            RecoverySlot::CompletionSubscriberRecovery,
            "completion_subscriber_recovery",
        ),
        (RecoverySlot::CoreServices, "core_services"),
        (
            RecoverySlot::NodeMachineLocalLifecycle,
            "node_machine_local_lifecycle",
        ),
        (
            RecoverySlot::AgentLifecycleMonitor,
            "agent_lifecycle_monitor",
        ),
        (RecoverySlot::CronScheduler, "cron_scheduler"),
        (RecoverySlot::PipelineRecovery, "pipeline_recovery"),
        (
            RecoverySlot::SystemAutomationStart,
            "system_automation_start",
        ),
        (
            RecoverySlot::MemoryProjectionRepair,
            "memory_projection_repair",
        ),
        (RecoverySlot::RecoveryReady, "recovery_ready"),
    ];

    for (slot, name) in expected {
        assert_eq!(slot.name(), name, "the name of {slot:?}");
        assert_eq!(
            serde_json::to_value(slot).ok(),
            Some(serde_json::Value::String(name.to_owned())),
            "the wire name of {slot:?} must match its name"
        );
    }
}

#[test]
fn memory_projection_repair_follows_core_services_and_precedes_readiness() {
    let slot = RecoverySlot::MemoryProjectionRepair;
    assert!(RecoverySlot::CoreServices < slot);
    assert!(slot < RecoverySlot::RecoveryReady);
    assert!(!slot.pre_spawn());
    assert!(!slot.worker_owned());
}
