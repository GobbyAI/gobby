//! Runs whose process lived on another machine. Nodes deliver nothing themselves, so
//! the hub settles their endings; each recipient is still woken by its own machine.

use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_agents::messaging::WakeDispatcher;
use gobby_agents::runs::completion::CompletionRefusal;
use gobby_core::family::lifecycle::SpawnKind;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::recovery_step::{
    BarrierOutcome, RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;
use uuid::Uuid;

use crate::completion_delivery::completion_delivery;
use crate::completion_delivery::native::{NativePort, install};
use crate::lifecycle::worker_ops::tests::rig;
use crate::node_commands::{CONTRACT_VERSION, ExitReason, ReportBody, ReportExit};
use crate::nodes::{HubNodes, report_inbox::NodeReportInbox};
use crate::periodic::NativeStop;
use crate::periodic::natives::{NativeContext, registered};

use super::super::{Rereads, attached, recovered};
use super::{CompletionHandoff, DEPLOYMENT, FIRST, FOREIGN, Hub, MACHINE, PROJECT, RUN, SECOND};

fn ending() -> CompletionHandoff {
    CompletionHandoff::Existing {
        run_id: RUN,
        message: Some("The remote ending committed".into()),
    }
}

#[tokio::test]
async fn startup_recovers_foreign_reconcile_completion_after_admission_closes() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, FOREIGN, "pending", None, &[FIRST]).await?;
    let terminal = Uuid::new_v4();
    hub.pool
        .get()
        .await?
        .execute(
            "INSERT INTO terminals
                 (id, backend, ownership, state, spawn_key, machine_id, project_id, agent_run_id)
             VALUES ($1, 'native', 'gobby', 'pending', 'completion-fixture', $2, $3, $4)",
            &[&terminal, &FOREIGN, &PROJECT, &RUN],
        )
        .await?;

    let worker = rig([]);
    let (delivery, stop) =
        completion_delivery(attached(&worker), Rereads::default().read(), recovered());
    let mut extensions = Extensions::new();
    extensions.insert(stop.native.clone());
    stop.stop().await;
    assert_eq!(
        delivery.deliver_completion(ending()).await,
        Err(CompletionRefusal::AdmissionClosed)
    );
    let inbox = Arc::new(NodeReportInbox::new());
    extensions.insert(delivery);
    extensions.insert_shared(Arc::clone(&inbox));
    extensions.insert_shared(Arc::new(HubNodes {
        db: Arc::clone(&hub.pool),
        registry: Default::default(),
        timing: Default::default(),
    }));
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&hub.pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let entry = registered()
        .find(|entry| entry.step == "remote-run-reconcile")
        .context("the reconcile job is registered")?;
    let native_context = NativeContext {
        database_url: hub.database.url(),
        home: home.path(),
        fence: Some(&WriteFence::new(DEPLOYMENT, 1)),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let cut = entry.cut.context("reconcile requires its cut")?;
    assert!(
        !(cut.active)(cut.id, &native_context),
        "a completion port without native startup recovery cannot activate reconcile"
    );
    let job = (entry.construct)(&native_context)?;
    let reported = inbox
        .submit(
            &FOREIGN.to_string(),
            ReportBody {
                v: CONTRACT_VERSION,
                hub_epoch: Some(inbox.hub_epoch()),
                revision: 1,
                host_epoch: 1,
                accepted: Vec::new(),
                agents: Vec::new(),
                exits: vec![ReportExit {
                    run_id: RUN.to_string(),
                    terminal_id: terminal.to_string(),
                    launched: false,
                    exit_code: None,
                    reason: ExitReason::LaunchFailed,
                    workspace: None,
                    sandbox: None,
                }],
            },
            65_536,
            async |_, _| Ok::<_, std::convert::Infallible>(()),
            async |_, _| Ok(()),
        )
        .await;
    assert!(reported.is_ok(), "report refused: {reported:?}");
    let (_stop, running) = watch::channel(false);
    assert!(!job.run(NativeStop(running)).await.ok);
    assert!(worker.worker.frames().is_empty());
    let settled = hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, r.completed_at IS NOT NULL, t.state
             FROM agent_runs r JOIN terminals t ON t.agent_run_id = r.id
             WHERE r.id = $1 AND r.machine_id = $2 AND t.id = $3",
            &[&RUN, &FOREIGN, &terminal],
        )
        .await?;
    assert_eq!(settled.get::<_, String>(0), "error");
    assert!(settled.get::<_, bool>(1));
    assert_eq!(settled.get::<_, String>(2), "exited");
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    drop((job, inbox, family, home));

    let registry = RecoveryRegistry::default();
    let (port, _retries) = NativePort::new();
    let mut extensions = Extensions::new();
    extensions.insert(registry.clone());
    extensions.insert(port);
    let wakes: Arc<dyn WakeDispatcher> = hub.wakes.clone();
    extensions.insert(wakes);
    let startup = FamilyContext::unconfigured();
    install(&startup, &mut extensions, Arc::clone(&hub.pool), MACHINE);
    let steps = registry.freeze();
    let [step] = steps.as_slice() else {
        panic!("expected one completion recovery step");
    };
    assert_eq!(step.slot, RecoverySlot::CompletionSubscriberRecovery);
    assert_eq!(step.timing, StepTiming::EveryStart);
    let barrier = BarrierOutcome {
        session_recovery_safe: true,
        ..BarrierOutcome::fail_closed()
    };
    for _ in 0..2 {
        assert_eq!(
            step.step
                .run(
                    &startup,
                    StepInput {
                        spawn: SpawnKind::Respawn,
                        restart_horizon_ms: 0,
                        drain: None,
                        outcome: Some(&barrier),
                        barrier: None,
                        barrier_complete: Some(true),
                    },
                )
                .await,
            Ok(StepOutput::Done)
        );
        assert!(hub.subscribers(RUN).await?.is_empty());
        let notices = hub.notices(RUN).await?;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, FIRST);
        assert_eq!(notices[0].2["status"], "error");
        assert_eq!(hub.wakes.sessions(), [FIRST]);
    }
    Ok(())
}

#[tokio::test]
async fn native_delivery_settles_a_remote_run_live_once() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, FOREIGN, "success", None, &[FIRST]).await?;

    hub.delivery().deliver(&ending()).await?;
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.wakes.sessions(), [FIRST]);

    hub.delivery().recover().await?;
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_recovers_a_remote_run_after_a_refused_handoff_once() -> Result<()> {
    let hub = Hub::new().await?;
    // The run's ending is committed before its handoff, so a refusal leaves only the
    // terminal row and its subscriber behind.
    hub.run(RUN, FOREIGN, "success", None, &[FIRST]).await?;
    let owner = hub.refuse_settlement().await?;
    assert!(hub.delivery().deliver(&ending()).await.is_err());
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    owner
        .batch_execute("DROP TRIGGER refuse_native_completion ON completion_subscribers")
        .await?;

    hub.delivery().recover().await?;
    hub.delivery().recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_leaves_a_remote_recipients_wake_to_its_own_machine() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, FOREIGN, "success", None, &[FIRST, SECOND])
        .await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&FOREIGN, &SECOND],
        )
        .await?;

    hub.delivery().deliver(&ending()).await?;
    hub.delivery().recover().await?;
    let notices = hub.notices(RUN).await?;
    let recipients: Vec<_> = notices.iter().map(|(session, ..)| *session).collect();
    assert_eq!(recipients, [FIRST, SECOND]);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}
