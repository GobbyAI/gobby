//! The terminal settler behind the composer feed's one host event stream.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::Transaction;
use gobby_core::process_identity::group::{GroupSystem, Signal};
use gobby_core::write_fence::WriteFence;
use gobby_terminals::control::{HostEvent, HostEventKind, Inventory};
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::host::EpochSnapshot;
use gobby_terminals::reconcile::{Effects, ProcessStatus};
use gobby_terminals::repository::{self, State, Terminal};
use gobby_terminals::settler::{HostEffects, Ready, Settler};
use serde_json::json;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::EPOCH;
use super::composer_feed::{connection, control_event, ledger, wait_cursor};
use crate::wake_host::settle::{
    HostForward, HostView, STREAM_EVENTS, host_streams, reap_recorded, settle,
};
use crate::wake_host::subscription::follow;
use crate::wake_host::tests::{Hub, LOCAL, PROJECT};

const DEPLOYMENT: &str = "hostsettlefixture1";
const SEQ: u64 = 8;
const BOUND: Duration = Duration::from_secs(5);

struct Host {
    /// The hook of the nth reconcile waits until this reaches n.
    released: watch::Sender<usize>,
    hooks: AtomicUsize,
    reaped: StdMutex<Vec<Uuid>>,
}

impl Effects for Host {
    async fn process_status(&self, _terminal: &Terminal) -> Result<ProcessStatus> {
        Ok(ProcessStatus::Dead)
    }

    async fn kill(&self, _host_epoch: &str, _host_terminal_id: &str) -> Result<bool> {
        Ok(true)
    }

    async fn settle_run(
        &self,
        _tx: &Transaction<'_>,
        _before: &Terminal,
        _after: &Terminal,
    ) -> Result<()> {
        Ok(())
    }
}

impl HostEffects for Host {
    async fn reconciled(&self, _ready: &Ready) -> Result<()> {
        let call = self.hooks.fetch_add(1, Ordering::SeqCst) + 1;
        let mut released = self.released.subscribe();
        released.wait_for(|calls| *calls >= call).await?;
        Ok(())
    }

    async fn reap(&self, terminal: &Terminal) {
        self.reaped.lock().expect("reaps").push(terminal.id);
    }
}

struct View {
    epochs: StdMutex<EpochSnapshot>,
    inventory: StdMutex<Inventory>,
    /// How many of the next lists fail.
    failures: AtomicUsize,
    lists: AtomicUsize,
}

impl HostView for View {
    async fn epochs(&self) -> Result<EpochSnapshot> {
        Ok(self.epochs.lock().expect("epochs").clone())
    }

    async fn inventory(&self) -> Result<Inventory> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let failed = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        ensure!(!failed, "injected list failure");
        Ok(self.inventory.lock().expect("inventory").clone())
    }
}

/// A settler of the owning daemon with one live terminal, listed at [`SEQ`].
struct Case {
    hub: Hub,
    settler: Arc<Settler<Host>>,
    view: Arc<View>,
    ready: watch::Receiver<Option<Ready>>,
    terminal: Uuid,
    job: JoinHandle<()>,
}

impl Drop for Case {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl Case {
    async fn new() -> Result<(Self, HostForward)> {
        Self::released(usize::MAX).await
    }

    async fn released(calls: usize) -> Result<(Self, HostForward)> {
        let hub = Hub::with(|_| None).await?;
        let terminal = Uuid::new_v4();
        hub.terminal(terminal, LOCAL, PROJECT, "live", None).await?;
        hub.pool
            .get()
            .await?
            .batch_execute(&format!(
                "UPDATE terminals SET process = jsonb_build_object(
                     'host_terminal_id', 'wake-{terminal}', 'pgid', 1234, 'start_time', 123.25)
                 WHERE id = '{terminal}';
                 INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
            ))
            .await?;
        let fence = WriteFence::new(DEPLOYMENT, 1);
        hub.pool.rebind_fence(fence.clone());
        let settler = Arc::new(Settler::new(
            Arc::clone(&hub.pool),
            LOCAL,
            fence,
            Duration::from_secs(30),
            Host {
                released: watch::Sender::new(calls),
                hooks: AtomicUsize::new(0),
                reaped: StdMutex::default(),
            },
        ));
        let slot = format!("wake-{terminal}");
        let view = Arc::new(View {
            epochs: StdMutex::new(EpochSnapshot {
                machine_id: LOCAL,
                current_epoch: Some(EPOCH.into()),
                exited_epochs: BTreeSet::new(),
            }),
            inventory: StdMutex::new(Inventory {
                epoch: EPOCH.into(),
                seq: SEQ,
                terminals: vec![json!({
                    "terminal_id": terminal.to_string(), "spawn_key": slot,
                    "host_terminal_id": slot, "commit_state": "committed",
                    "pgid": 1234, "start_time": 123.25,
                })],
            }),
            failures: AtomicUsize::new(0),
            lists: AtomicUsize::new(0),
        });
        let (forward, streams) = host_streams(SupervisorMode::Owner);
        let streams = streams.context("the owner settles host streams")?;
        let job = tokio::spawn({
            let (settler, view) = (Arc::clone(&settler), Arc::clone(&view));
            async move { settle(&settler, &*view, streams).await }
        });
        let ready = settler.ready();
        let case = Self {
            hub,
            settler,
            view,
            ready,
            terminal,
            job,
        };
        Ok((case, forward))
    }

    /// Lets the hooks of the first `calls` reconciles finish.
    fn release(&self, calls: usize) {
        self.settler.effects().released.send_replace(calls);
    }

    async fn wait_ready(&mut self, ready: bool) -> Result<()> {
        tokio::time::timeout(BOUND, self.ready.wait_for(|now| now.is_some() == ready))
            .await
            .with_context(|| format!("readiness never became {ready}"))??;
        Ok(())
    }

    async fn row(&self) -> Result<Terminal> {
        let id = self.terminal;
        self.hub
            .pool
            .transaction(None, async |tx| {
                repository::get(tx, id).await?.context("terminal row")
            })
            .await
    }

    fn event(seq: u64, kind: HostEventKind) -> HostEvent {
        HostEvent {
            epoch: EPOCH.into(),
            seq,
            kind,
        }
    }

    fn exit(&self, seq: u64) -> HostEvent {
        Self::event(
            seq,
            HostEventKind::TerminalExited {
                terminal_id: self.terminal.to_string(),
                host_terminal_id: format!("wake-{}", self.terminal),
                exit_code: Some(0),
            },
        )
    }
}

async fn eventually(what: &str, done: impl Fn() -> bool) -> Result<()> {
    tokio::time::timeout(BOUND, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("never happened: {what}"))
}

#[tokio::test]
async fn the_ledger_advances_while_a_reconcile_waits_and_a_new_stream_voids_it() -> Result<()> {
    let (mut case, mut forward) = Case::released(0).await?;
    let ledger = Arc::new(Mutex::new(ledger()));
    let (mut client, host) = connection(
        json!({"epoch": EPOCH, "seq": 20, "gap": false, "composer_floor": 0}),
        Some(20),
        vec![control_event(EPOCH, 21, "terminal")],
    )
    .await?;
    let shared = Arc::clone(&ledger);
    let reader = tokio::spawn(async move {
        let _ = follow(&shared, &mut forward, &mut client).await;
        forward
    });

    wait_cursor(&ledger, EPOCH, 21).await?;
    let hooks = &case.settler.effects().hooks;
    eventually("the first reconcile", || hooks.load(Ordering::SeqCst) == 1).await?;
    assert!(case.ready.borrow().is_none());

    host.abort();
    let mut forward = tokio::time::timeout(BOUND, reader).await??;
    forward.subscribed(EPOCH);
    // Watched as a change, so readiness that the second reconcile withdraws again still shows.
    assert!(case.ready.borrow_and_update().is_none());
    case.release(1);
    let hooks = &case.settler.effects().hooks;
    eventually("the second reconcile", || hooks.load(Ordering::SeqCst) == 2).await?;
    assert!(
        !case.ready.has_changed()?,
        "the voided reconcile published readiness"
    );

    case.release(2);
    case.wait_ready(true).await?;
    Ok(())
}

#[tokio::test]
async fn an_exit_between_subscription_and_list_is_settled_before_ready() -> Result<()> {
    let (mut case, mut forward) = Case::new().await?;
    forward.subscribed(EPOCH);
    forward.event(&case.exit(SEQ + 1));

    case.wait_ready(true).await?;
    assert_eq!(case.row().await?.state, State::Exited);
    Ok(())
}

#[tokio::test]
async fn a_lost_or_overfull_stream_withdraws_readiness_until_the_next_recovery() -> Result<()> {
    let (mut case, mut forward) = Case::new().await?;
    forward.subscribed(EPOCH);
    case.wait_ready(true).await?;

    forward.lost();
    case.wait_ready(false).await?;
    forward.subscribed(EPOCH);
    case.wait_ready(true).await?;

    // The settler cannot run between these sends, so the last one finds the stream full.
    let last = SEQ + 1 + u64::try_from(STREAM_EVENTS)?;
    case.view.inventory.lock().expect("inventory").seq = last;
    let effects = case.settler.effects();
    let hooks = effects.hooks.load(Ordering::SeqCst);
    case.release(hooks);
    for seq in SEQ + 1..=last {
        forward.event(&Case::event(seq, HostEventKind::HostUpgradeFailed));
    }
    eventually("the replacement reconcile", || {
        effects.hooks.load(Ordering::SeqCst) > hooks
    })
    .await?;
    assert!(case.ready.borrow().is_none(), "the overflow kept readiness");
    case.release(usize::MAX);
    case.wait_ready(true).await?;

    forward.event(&case.exit(last + 1));
    tokio::time::timeout(BOUND, async {
        while case.row().await?.state != State::Exited {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the stream after the overflow settles exits")?
}

#[tokio::test]
async fn a_failed_list_is_retried_on_the_same_stream() -> Result<()> {
    let (mut case, mut forward) = Case::new().await?;
    case.view.failures.store(1, Ordering::SeqCst);
    forward.subscribed(EPOCH);

    case.wait_ready(true).await?;
    assert_eq!(case.view.lists.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn a_disconnect_without_a_recorded_host_exit_orphans_nothing() -> Result<()> {
    let (mut case, mut forward) = Case::new().await?;
    forward.subscribed(EPOCH);
    case.wait_ready(true).await?;

    forward.lost();
    case.wait_ready(false).await?;
    // Longer than two of the feed's retry pauses.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(case.row().await?.state, State::Live);
    let effects = case.settler.effects();
    assert!(effects.reaped.lock().expect("reaps").is_empty());
    Ok(())
}

#[tokio::test]
async fn a_recorded_host_exit_orphans_its_live_terminals() -> Result<()> {
    let (mut case, mut forward) = Case::new().await?;
    forward.subscribed(EPOCH);
    case.wait_ready(true).await?;

    {
        let mut epochs = case.view.epochs.lock().expect("epochs");
        epochs.current_epoch = None;
        epochs.exited_epochs.insert(EPOCH.into());
    }
    forward.lost();
    let effects = case.settler.effects();
    eventually("the reap", || {
        !effects.reaped.lock().expect("reaps").is_empty()
    })
    .await?;
    assert_eq!(case.row().await?.state, State::Orphaned);
    assert_eq!(*effects.reaped.lock().expect("reaps"), vec![case.terminal]);
    assert!(case.ready.borrow().is_none());
    Ok(())
}

/// A process table whose group leader started at `born`.
struct Table {
    born: f64,
    sent: StdMutex<Vec<(u32, Signal)>>,
}

impl GroupSystem for Table {
    fn start_time(&self, _pid: u32) -> Option<f64> {
        Some(self.born)
    }

    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()> {
        if signal != Signal::Probe {
            self.sent.lock().expect("signals").push((pgid, signal));
        }
        Ok(())
    }

    fn own_lineage(&self) -> Vec<u32> {
        Vec::new()
    }
}

#[tokio::test]
async fn a_reap_signals_the_recorded_process_and_never_a_reused_id() -> Result<()> {
    let (case, _forward) = Case::new().await?;
    let row = case.row().await?;
    for (born, signalled) in [(999.0, false), (123.25, true)] {
        let table = Table {
            born,
            sent: StdMutex::default(),
        };
        reap_recorded(&table, &row);
        let sent = table.sent.lock().expect("signals");
        assert_eq!(!sent.is_empty(), signalled, "leader born {born}");
        assert!(sent.iter().all(|(pgid, _)| *pgid == 1234));
    }
    Ok(())
}

#[test]
fn only_the_owner_of_the_native_host_settles_its_streams() {
    assert!(host_streams(SupervisorMode::Owner).1.is_some());
    assert!(host_streams(SupervisorMode::Observer).1.is_none());
}
