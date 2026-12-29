//! What a launch leaves in the daemon's composer ledger, and whose launches the settler sees.

use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::local_spawn::Launching;

use super::*;

const OTHER_PANE: &str = "another pane";
const UNTRACKED: ComposerRead = ComposerRead::Blocked(BlockReason::Untracked);

struct Recorded {
    case: Case,
    ledger: Arc<tokio::sync::Mutex<ComposerLedger>>,
    launching: Launching,
}

impl Recorded {
    /// A launch whose daemon already tracks another pane on `epoch`.
    async fn new(script: Script, epoch: &str) -> anyhow::Result<Self> {
        let mut case = Case::new(script).await?;
        let pool = case.hub.coordinator_pool()?;
        pool.rebind_fence(case.fence.clone());
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn(OTHER_PANE, epoch);
        let ledger = Arc::new(tokio::sync::Mutex::new(ledger));
        let launching = Launching::default();
        case.spawner = Arc::new(
            LocalSpawner::new(
                pool,
                Arc::new(Socket(Arc::clone(&case.host))),
                case.ready.subscribe(),
            )
            .with_launching(launching.clone())
            .with_composer(Arc::clone(&ledger)),
        );
        Ok(Self {
            case,
            ledger,
            launching,
        })
    }

    async fn composer(&self, pane: &str) -> ComposerRead {
        self.ledger.lock().await.read_for_delivery(pane)
    }

    async fn launched_composer(&self) -> ComposerRead {
        self.composer(&self.case.row.id.to_string()).await
    }
}

#[tokio::test]
async fn a_committed_launch_starts_with_an_empty_composer() -> anyhow::Result<()> {
    let recorded = Recorded::new(Script::default(), EPOCH).await?;
    assert_eq!(recorded.launched_composer().await, UNTRACKED);

    let outcome = recorded.case.launch().await?;

    assert!(matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert_eq!(recorded.launched_composer().await, ComposerRead::Empty);
    assert_eq!(recorded.composer(OTHER_PANE).await, ComposerRead::Empty);
    Ok(())
}

/// The host has the child, so its composer is known even if the row could not go live.
#[tokio::test]
async fn an_accepted_commit_is_recorded_even_if_its_row_cannot_go_live() -> anyhow::Result<()> {
    let script = Script {
        holds_reply_of: Some("spawn_commit"),
        ..Script::default()
    };
    let recorded = Recorded::new(script, EPOCH).await?;
    let launch = recorded.case.launch_until_held().await?;
    recorded.case.hub.fault(Some("commit")).await?;
    recorded.case.host.gate.add_permits(1);

    let outcome = timeout(PATIENCE, launch).await??;

    assert!(is_in_doubt(&outcome), "{outcome:?}");
    assert_eq!(recorded.launched_composer().await, ComposerRead::Empty);
    Ok(())
}

/// The pane goes live without a record, so nothing is typed into it blindly.
#[tokio::test]
async fn a_busy_composer_ledger_does_not_keep_a_launch_from_going_live() -> anyhow::Result<()> {
    let recorded = Recorded::new(Script::default(), EPOCH).await?;
    let busy = recorded.ledger.lock().await;

    let outcome = timeout(PATIENCE, recorded.case.launch()).await??;

    drop(busy);
    assert!(matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert_eq!(recorded.launched_composer().await, UNTRACKED);
    Ok(())
}

#[tokio::test]
async fn a_launch_without_an_accepted_commit_records_nothing() -> anyhow::Result<()> {
    for (name, script) in [
        (
            "refused",
            Script {
                refuses: Some("spawn_commit"),
                ..Script::default()
            },
        ),
        (
            "unanswered",
            Script {
                loses_reply_of: Some("spawn_commit"),
                ..Script::default()
            },
        ),
    ] {
        let recorded = Recorded::new(script, EPOCH).await?;

        let outcome = recorded.case.launch().await?;

        assert!(
            !matches!(outcome, SpawnOutcome::Live { .. }),
            "{name}: {outcome:?}"
        );
        assert_eq!(recorded.launched_composer().await, UNTRACKED, "{name}");
    }
    Ok(())
}

/// Recording a pane of an older host would clear every pane of the current one.
#[tokio::test]
async fn a_late_commit_of_a_replaced_host_keeps_the_new_hosts_composers() -> anyhow::Result<()> {
    let script = Script {
        holds_reply_of: Some("spawn_commit"),
        ..Script::default()
    };
    let recorded = Recorded::new(script, EPOCH).await?;
    let launch = recorded.case.launch_until_held().await?;
    recorded.case.ready.send_replace(Some(Ready {
        machine_id: recorded.case.row.machine_id,
        host_epoch: "epoch-F".into(),
        fence: recorded.case.fence.clone(),
    }));
    recorded
        .ledger
        .lock()
        .await
        .record_spawn(OTHER_PANE, "epoch-F");
    recorded.case.host.gate.add_permits(1);

    timeout(PATIENCE, launch).await??;

    assert_eq!(recorded.composer(OTHER_PANE).await, ComposerRead::Empty);
    assert_eq!(recorded.launched_composer().await, UNTRACKED);
    Ok(())
}

#[tokio::test]
async fn a_running_launch_is_visible_to_the_settler() -> anyhow::Result<()> {
    let script = Script {
        holds_reply_of: Some("spawn"),
        ..Script::default()
    };
    let recorded = Recorded::new(script, EPOCH).await?;
    let terminal = recorded.case.row.id;

    let launch = recorded.case.launch_until_held().await?;
    let held = recorded.launching.holds(terminal);
    recorded.case.host.gate.add_permits(1);
    timeout(PATIENCE, launch).await??;

    assert!(held, "the settler shares the running launches");
    assert!(!recorded.launching.holds(terminal));
    Ok(())
}
