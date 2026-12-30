use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::{
    postgres_pool::{Pool, Transaction},
    write_fence::WriteFence,
};
use gobby_terminals::{
    control::{HostEvent, HostEventKind, Inventory},
    host::EpochSnapshot,
    reconcile::{Effects, ProcessStatus},
    repository::{State, Terminal},
    settler::{HostEffects, Ready, Settler, clear_viewer_latches},
    ws::TerminalLease,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::common::{Hub, terminal};
use super::ws_effects::{Published, idle_lease};

const EPOCH: &str = "epoch-E";
const SEQ: u64 = 8;

#[derive(Default)]
struct Host {
    killed: Mutex<Vec<String>>,
    reaped: Mutex<Vec<Uuid>>,
    interrupted: Mutex<Vec<Uuid>>,
    /// Readiness as the hook found it, once per completed reconcile.
    hooked: Mutex<Vec<(Ready, Option<Ready>)>>,
    ready: Mutex<Option<tokio::sync::watch::Receiver<Option<Ready>>>>,
    hook_fails: Mutex<bool>,
    run_fails: Mutex<bool>,
    announced: Mutex<Vec<(Uuid, State)>>,
    broadcast: Mutex<Option<(Arc<TerminalLease>, Published)>>,
    /// Clears old viewer latches from the hook, as the daemon does.
    sweep: Mutex<Option<Arc<Pool>>>,
    /// Recorded processes that are not proven dead.
    processes: Mutex<BTreeMap<Uuid, ProcessStatus>>,
}

impl Effects for Host {
    async fn process_status(&self, terminal: &Terminal) -> anyhow::Result<ProcessStatus> {
        let processes = self.processes.lock().expect("processes");
        Ok(processes
            .get(&terminal.id)
            .copied()
            .unwrap_or(ProcessStatus::Dead))
    }

    async fn kill(&self, _host_epoch: &str, host_terminal_id: &str) -> anyhow::Result<bool> {
        self.killed
            .lock()
            .expect("kills")
            .push(host_terminal_id.into());
        Ok(true)
    }

    async fn settle_run(
        &self,
        _tx: &Transaction<'_>,
        before: &Terminal,
        after: &Terminal,
    ) -> anyhow::Result<()> {
        if after.state == State::Orphaned {
            self.interrupted.lock().expect("runs").push(before.id);
        }
        anyhow::ensure!(
            !*self.run_fails.lock().expect("run"),
            "injected run failure"
        );
        Ok(())
    }

    fn settled(&self, row: &Terminal) {
        self.announced
            .lock()
            .expect("announcements")
            .push((row.id, row.state));
        if let Some((lease, publisher)) = &*self.broadcast.lock().expect("broadcast") {
            lease.publish_settled(publisher, row);
        }
    }
}

impl HostEffects for Host {
    async fn reconciled(&self, ready: &Ready) -> anyhow::Result<()> {
        let published = self
            .ready
            .lock()
            .expect("readiness")
            .as_ref()
            .and_then(|ready| ready.borrow().clone());
        self.hooked
            .lock()
            .expect("hooks")
            .push((ready.clone(), published));
        anyhow::ensure!(
            !*self.hook_fails.lock().expect("hook"),
            "injected hook failure"
        );
        let sweep = self.sweep.lock().expect("sweep").clone();
        if let Some(pool) = sweep {
            clear_viewer_latches(&pool, ready).await?;
        }
        Ok(())
    }

    async fn reap(&self, terminal: &Terminal) {
        self.reaped.lock().expect("reaps").push(terminal.id);
    }
}

struct Case {
    hub: Hub,
    fence: WriteFence,
    machine: Uuid,
    settler: Settler<Host>,
}

impl Case {
    async fn new() -> anyhow::Result<Self> {
        let hub = Hub::new().await?;
        let (_, fence) = hub.recovery_pool(7).await?;
        let pool = hub.coordinator_pool()?;
        pool.rebind_fence(fence.clone());
        let machine = Uuid::new_v4();
        let settler = Settler::new(
            Arc::clone(&pool),
            machine,
            fence.clone(),
            Duration::from_secs(30),
            Host::default(),
        );
        *settler.effects().ready.lock().expect("readiness") = Some(settler.ready());
        Ok(Self {
            hub,
            fence,
            machine,
            settler,
        })
    }

    /// Stores a row of this machine whose attempt started `age` ago.
    async fn row(
        &self,
        state: State,
        epoch: Option<&str>,
        age: TimeDelta,
    ) -> anyhow::Result<Terminal> {
        let mut row = terminal();
        let slot = format!("slot-{}", row.id);
        row.machine_id = self.machine;
        row.state = state;
        row.attempt_started_at = Utc::now() - age;
        row.process = Some(json!({"host_terminal_id": slot, "pgid": 1234, "start_time": 123.25}));
        if let Some(epoch) = epoch {
            row.host_epoch = Some(epoch.into());
            row.locator = Some(json!({"host_terminal_id": slot}));
            row.locator_key = Some(format!("native:{epoch}:{slot}"));
        }
        self.hub.insert(&row).await?;
        Ok(row)
    }

    async fn live(&self) -> anyhow::Result<Terminal> {
        self.row(State::Live, Some(EPOCH), TimeDelta::zero()).await
    }

    async fn state(&self, row: &Terminal) -> anyhow::Result<State> {
        Ok(self.hub.get(row.id).await?.state)
    }

    fn epochs(&self) -> EpochSnapshot {
        EpochSnapshot {
            machine_id: self.machine,
            current_epoch: Some(EPOCH.into()),
            exited_epochs: Default::default(),
        }
    }

    fn expected(&self) -> Ready {
        Ready {
            machine_id: self.machine,
            host_epoch: EPOCH.into(),
            fence: self.fence.clone(),
        }
    }

    fn published(&self) -> Option<Ready> {
        self.settler.ready().borrow().clone()
    }

    async fn recover(&self, listed: Vec<Value>, replay: &[HostEvent]) -> anyhow::Result<()> {
        self.settler
            .recover(&self.epochs(), &inventory(listed), replay)
            .await
    }
}

fn inventory(terminals: Vec<Value>) -> Inventory {
    Inventory {
        epoch: EPOCH.into(),
        seq: SEQ,
        terminals,
    }
}

fn slot(row: &Terminal) -> String {
    format!("slot-{}", row.id)
}

fn listed(row: &Terminal, commit: &str) -> Value {
    json!({
        "terminal_id": row.id.to_string(), "spawn_key": row.spawn_key,
        "host_terminal_id": slot(row), "commit_state": commit,
        "pgid": 1234, "start_time": 123.25
    })
}

fn exited(row: &Terminal, epoch: &str, seq: u64, slot: String) -> HostEvent {
    HostEvent {
        epoch: epoch.into(),
        seq,
        kind: HostEventKind::TerminalExited {
            terminal_id: row.id.to_string(),
            host_terminal_id: slot,
            exit_code: Some(0),
        },
    }
}

#[tokio::test]
async fn recovery_reconciles_and_runs_the_hook_before_it_is_ready() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let committed = case.row(State::Pending, None, TimeDelta::zero()).await?;
    let absent = case.live().await?;

    case.recover(vec![listed(&committed, "committed")], &[])
        .await?;

    assert_eq!(case.state(&committed).await?, State::Live);
    assert_eq!(case.state(&absent).await?, State::Exited);
    assert_eq!(
        *case.settler.effects().hooked.lock().expect("hooks"),
        vec![(case.expected(), None)],
        "the hook runs once, while launches are still refused"
    );
    assert_eq!(case.published(), Some(case.expected()));
    Ok(())
}

#[tokio::test]
async fn exits_seen_during_recovery_apply_only_after_the_inventory_cut() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let ended = case.live().await?;
    let covered = case.live().await?;

    case.recover(
        vec![listed(&ended, "committed"), listed(&covered, "committed")],
        &[
            exited(&covered, EPOCH, SEQ, slot(&covered)),
            exited(&ended, EPOCH, SEQ + 1, slot(&ended)),
        ],
    )
    .await?;

    assert_eq!(case.state(&ended).await?, State::Exited);
    assert_eq!(
        case.state(&covered).await?,
        State::Live,
        "the inventory already covers this event"
    );
    assert_eq!(case.published(), Some(case.expected()));
    Ok(())
}

#[tokio::test]
async fn an_exit_event_settles_only_its_own_slot_epoch_and_sequence() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let row = case.live().await?;
    let pending = case.row(State::Pending, None, TimeDelta::zero()).await?;
    case.recover(
        vec![listed(&row, "committed"), listed(&pending, "prepared")],
        &[],
    )
    .await?;

    for ignored in [
        exited(&row, "epoch-OTHER", SEQ + 1, slot(&row)),
        exited(&row, EPOCH, SEQ, slot(&row)),
        exited(&row, EPOCH, SEQ + 1, "slot-reused".into()),
    ] {
        case.settler.observe(&ignored).await?;
        assert_eq!(case.state(&row).await?, State::Live, "{ignored:?}");
    }

    case.settler
        .observe(&exited(&row, EPOCH, SEQ + 2, slot(&row)))
        .await?;
    case.settler
        .observe(&exited(&pending, EPOCH, SEQ + 3, slot(&pending)))
        .await?;
    assert_eq!(case.state(&row).await?, State::Exited);
    assert_eq!(case.state(&pending).await?, State::Exited);
    assert_eq!(
        case.published(),
        Some(case.expected()),
        "an exit in sequence keeps launches admitted"
    );
    Ok(())
}

#[tokio::test]
async fn an_interrupted_stream_withdraws_readiness_until_the_next_recovery() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let row = case.live().await?;
    let inventory = vec![listed(&row, "committed")];
    case.recover(inventory.clone(), &[]).await?;
    assert_eq!(case.published(), Some(case.expected()));

    case.settler.interrupt();
    assert_eq!(case.published(), None);

    case.recover(inventory.clone(), &[]).await?;
    assert_eq!(case.published(), Some(case.expected()));

    let skipped = exited(&row, EPOCH, SEQ + 2, slot(&row));
    assert!(case.settler.observe(&skipped).await.is_err());
    assert_eq!(case.published(), None, "a skipped sequence number");
    assert_eq!(case.state(&row).await?, State::Live);

    case.recover(inventory, &[]).await?;
    assert_eq!(case.published(), Some(case.expected()));
    Ok(())
}

#[tokio::test]
async fn an_uncertain_recovery_never_becomes_ready() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let row = case.live().await?;
    let complete = listed(&row, "committed");
    let mut unidentified = complete.clone();
    unidentified["pgid"] = Value::Null;

    case.recover(vec![complete.clone()], &[]).await?;
    assert!(case.recover(vec![unidentified], &[]).await.is_err());
    assert_eq!(case.published(), None, "an incomplete inventory");

    case.recover(vec![complete.clone()], &[]).await?;
    let mut replaced = case.epochs();
    replaced.current_epoch = Some("epoch-NEW".into());
    assert!(
        case.settler
            .recover(&replaced, &inventory(vec![complete.clone()]), &[])
            .await
            .is_err()
    );
    assert_eq!(case.published(), None, "an inventory of a replaced host");

    case.recover(vec![complete.clone()], &[]).await?;
    *case.settler.effects().hook_fails.lock().expect("hook") = true;
    assert!(case.recover(vec![complete.clone()], &[]).await.is_err());
    assert_eq!(case.published(), None, "a failed hook");
    *case.settler.effects().hook_fails.lock().expect("hook") = false;

    case.recover(vec![complete.clone()], &[]).await?;
    case.fence.mark_lost();
    assert!(case.recover(vec![complete], &[]).await.is_err());
    assert_eq!(case.published(), None, "a lost write fence");
    // The hub reads through the same fence, so the check needs one that still holds.
    let held = WriteFence::new(case.fence.token(), case.fence.epoch());
    case.hub.pool.rebind_fence(held);
    assert_eq!(case.state(&row).await?, State::Live);
    Ok(())
}

#[tokio::test]
async fn a_gap_leaves_launches_in_progress_alone() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let prepared = case
        .row(State::Pending, None, TimeDelta::minutes(5))
        .await?;
    let young = case.row(State::Pending, None, TimeDelta::zero()).await?;
    let stale = case
        .row(State::Pending, None, TimeDelta::minutes(5))
        .await?;

    case.recover(vec![listed(&prepared, "prepared")], &[])
        .await?;

    assert_eq!(case.state(&prepared).await?, State::Pending);
    assert_eq!(case.state(&young).await?, State::Pending);
    assert_eq!(
        case.state(&stale).await?,
        State::Exited,
        "absent for longer than spawn_in_doubt"
    );
    assert!(
        case.settler
            .effects()
            .killed
            .lock()
            .expect("kills")
            .is_empty()
    );
    Ok(())
}

/// Time alone never ends a launch: the host's own list decides, however old the attempt is.
#[tokio::test]
async fn an_old_launch_in_doubt_goes_live_while_the_host_runs_its_child() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let row = case.row(State::Pending, None, TimeDelta::hours(5)).await?;

    case.recover(vec![listed(&row, "committed")], &[]).await?;

    let stored = case.hub.get(row.id).await?;
    assert_eq!(stored.state, State::Live);
    assert_eq!(stored.host_epoch.as_deref(), Some(EPOCH));
    assert!(
        case.settler
            .effects()
            .killed
            .lock()
            .expect("kills")
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn host_death_orphans_live_rows_and_reaps_their_processes() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let live = case.live().await?;
    let pending = case.row(State::Pending, None, TimeDelta::zero()).await?;
    let mut elsewhere = terminal();
    elsewhere.state = State::Live;
    elsewhere.host_epoch = Some(EPOCH.into());
    elsewhere.locator = Some(json!({"host_terminal_id": "slot-elsewhere"}));
    elsewhere.locator_key = Some(format!("native:{EPOCH}:slot-elsewhere"));
    case.hub.insert(&elsewhere).await?;
    case.recover(
        vec![listed(&live, "committed"), listed(&pending, "prepared")],
        &[],
    )
    .await?;

    case.settler.host_died().await?;

    assert_eq!(case.published(), None);
    assert_eq!(case.state(&live).await?, State::Orphaned);
    assert_eq!(case.state(&pending).await?, State::Pending);
    assert_eq!(case.state(&elsewhere).await?, State::Live);
    let effects = case.settler.effects();
    assert_eq!(*effects.interrupted.lock().expect("runs"), vec![live.id]);
    let mut reaped = effects.reaped.lock().expect("reaps").clone();
    reaped.sort();
    let mut expected = vec![live.id, pending.id];
    expected.sort();
    assert_eq!(reaped, expected);
    Ok(())
}

#[tokio::test]
async fn orphans_of_a_dead_host_exit_once_their_processes_are_gone() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let mut rows = Vec::new();
    for epoch in ["epoch-DEAD", "epoch-DEAD", "epoch-DEAD", "epoch-UNPROVEN"] {
        rows.push(
            case.row(State::Orphaned, Some(epoch), TimeDelta::zero())
                .await?,
        );
    }
    let [gone, running, unknown, unproven] = &rows[..] else {
        unreachable!("four rows")
    };
    let effects = case.settler.effects();
    effects.processes.lock().expect("processes").extend([
        (running.id, ProcessStatus::Alive),
        (unknown.id, ProcessStatus::Unknown),
    ]);
    let mut epochs = case.epochs();
    epochs.exited_epochs.insert("epoch-DEAD".into());

    case.settler.settle_orphans(&epochs).await?;

    assert_eq!(case.state(gone).await?, State::Exited);
    for row in [running, unknown, unproven] {
        assert_eq!(case.state(row).await?, State::Orphaned);
    }

    effects
        .processes
        .lock()
        .expect("processes")
        .remove(&running.id);
    case.settler.settle_orphans(&epochs).await?;

    assert_eq!(case.state(running).await?, State::Exited);
    assert_eq!(case.state(unknown).await?, State::Orphaned);
    assert_eq!(
        *effects.announced.lock().expect("announcements"),
        vec![(gone.id, State::Exited), (running.id, State::Exited)]
    );
    Ok(())
}

#[tokio::test]
async fn recovery_orphans_live_rows_only_of_epochs_recorded_as_exited() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let dead = case
        .row(State::Live, Some("epoch-DEAD"), TimeDelta::zero())
        .await?;
    let unproven = case
        .row(State::Live, Some("epoch-UNPROVEN"), TimeDelta::zero())
        .await?;
    let mut epochs = case.epochs();
    epochs.exited_epochs.insert("epoch-DEAD".into());

    case.settler
        .recover(&epochs, &inventory(vec![]), &[])
        .await?;

    assert_eq!(case.state(&dead).await?, State::Orphaned);
    assert_eq!(case.state(&unproven).await?, State::Live);
    assert_eq!(
        *case.settler.effects().interrupted.lock().expect("runs"),
        vec![dead.id]
    );
    Ok(())
}

#[tokio::test]
async fn each_committed_settlement_is_announced_once_and_a_rollback_never() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let spawned = case.row(State::Pending, None, TimeDelta::zero()).await?;
    let kept = case.live().await?;
    let absent = case.live().await?;
    let announced =
        || std::mem::take(&mut *case.settler.effects().announced.lock().expect("announced"));

    case.recover(
        vec![listed(&spawned, "committed"), listed(&kept, "committed")],
        &[],
    )
    .await?;
    assert_eq!(
        announced(),
        vec![(spawned.id, State::Live), (absent.id, State::Exited)]
    );

    let first = exited(&spawned, EPOCH, SEQ + 1, slot(&spawned));
    case.settler.observe(&first).await?;
    assert_eq!(announced(), vec![(spawned.id, State::Exited)]);
    case.settler
        .observe(&exited(&spawned, EPOCH, SEQ + 2, slot(&spawned)))
        .await?;
    assert_eq!(announced(), vec![], "a settled row changes no more");

    *case.settler.effects().run_fails.lock().expect("run") = true;
    let refused = case
        .settler
        .observe(&exited(&kept, EPOCH, SEQ + 3, slot(&kept)))
        .await;
    assert!(refused.is_err());
    assert_eq!(case.state(&kept).await?, State::Live);
    assert_eq!(announced(), vec![], "the settlement rolled back");

    *case.settler.effects().run_fails.lock().expect("run") = false;
    case.settler.host_died().await?;
    assert_eq!(announced(), vec![(kept.id, State::Orphaned)]);
    Ok(())
}

#[tokio::test]
async fn a_refused_broadcast_leaves_the_settlement_intact() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let unheard = case.live().await?;
    let heard = case.live().await?;
    case.recover(
        vec![listed(&unheard, "committed"), listed(&heard, "committed")],
        &[],
    )
    .await?;
    let lease = idle_lease();
    let connect = |publisher| {
        *case.settler.effects().broadcast.lock().expect("broadcast") =
            Some((Arc::clone(&lease), Published(publisher)));
    };

    let (refusing, receiver) = mpsc::unbounded_channel();
    drop(receiver);
    connect(refusing);
    case.settler
        .observe(&exited(&unheard, EPOCH, SEQ + 1, slot(&unheard)))
        .await?;
    assert_eq!(case.state(&unheard).await?, State::Exited);
    assert_eq!(case.published(), Some(case.expected()));

    let (accepting, mut events) = mpsc::unbounded_channel();
    connect(accepting);
    case.settler
        .observe(&exited(&heard, EPOCH, SEQ + 2, slot(&heard)))
        .await?;
    assert_eq!(case.state(&heard).await?, State::Exited);
    let event = events.try_recv()?;
    assert_eq!(event["type"], "terminal_event");
    assert_eq!(event["event"], "exited");
    assert_eq!(event["terminal_id"], json!(heard.id));
    assert_eq!(event["seq"], 2, "the refused event keeps its number");
    assert!(events.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn old_viewer_latches_of_this_machine_go_before_readiness() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let latches = json!({
        "ws:input-1": {"daemon_epoch": "dead"},
        "ws:input-2": "malformed",
        "wake:ws:turn": {"daemon_epoch": "dead"},
    });
    let kept = json!({"wake:ws:turn": {"daemon_epoch": "dead"}});
    let quarantined_at = DateTime::from_timestamp(1_700_000_000, 0);
    let store = async |machine| {
        let mut row = terminal();
        row.machine_id = machine;
        row.state = State::Exited;
        row.unresolved_writes = latches.clone();
        row.automatic_write_quarantined_at = quarantined_at;
        row.automatic_write_quarantine_action_key = Some("ws:input-1".into());
        case.hub.insert(&row).await?;
        anyhow::Ok(row.id)
    };
    let own = store(case.machine).await?;
    let foreign = store(Uuid::new_v4()).await?;
    let pool = case.hub.coordinator_pool()?;
    pool.rebind_fence(case.fence.clone());

    let mut stale = case.expected();
    stale.fence = WriteFence::new("replaced", 6);
    assert!(clear_viewer_latches(&pool, &stale).await.is_err());
    assert_eq!(case.hub.get(own).await?.unresolved_writes, latches);

    *case.settler.effects().sweep.lock().expect("sweep") = Some(pool);
    case.recover(vec![], &[]).await?;
    assert_eq!(case.published(), Some(case.expected()));
    let swept = case.hub.get(own).await?;
    assert_eq!(swept.unresolved_writes, kept);
    assert_eq!(swept.automatic_write_quarantined_at, quarantined_at);
    assert_eq!(case.hub.get(foreign).await?.unresolved_writes, latches);
    Ok(())
}
