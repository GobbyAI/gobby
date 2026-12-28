//! Feeds the terminal settler from the composer feed's host event stream.
//!
//! The feed is the only subscriber. It forwards without waiting, so composer state never lags
//! behind the host while the settler works in the database.

use anyhow::{Result, ensure};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_core::process_identity::group::{GroupSignal, GroupSystem, signal_recorded_group_with};
use gobby_terminals::control::{HostEvent, Inventory};
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::host::EpochSnapshot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_terminals::repository::Terminal;
use gobby_terminals::settler::{HostEffects, Settler};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use super::TARGET;
use super::subscription::RETRY;

/// Events one stream holds for a busy settler; one more loses the stream.
pub(crate) const STREAM_EVENTS: usize = 1024;

/// Host events in sequence. The stream is lost when its sender is gone.
pub(crate) struct HostStream {
    pub epoch: String,
    pub events: mpsc::Receiver<HostEvent>,
}

/// The feed's side: opens a stream per subscription. The default forwards nothing.
#[derive(Default)]
pub(crate) struct HostForward {
    streams: Option<mpsc::UnboundedSender<HostStream>>,
    current: Option<(String, mpsc::Sender<HostEvent>)>,
}

impl HostForward {
    pub fn subscribed(&mut self, epoch: &str) {
        self.current = None;
        let Some(streams) = &self.streams else {
            return;
        };
        let (sender, events) = mpsc::channel(STREAM_EVENTS);
        let epoch = epoch.to_owned();
        let stream = HostStream {
            epoch: epoch.clone(),
            events,
        };
        if streams.send(stream).is_ok() {
            self.current = Some((epoch, sender));
        }
    }

    /// Forwards one event. A full stream is lost; the event then opens the next one.
    pub fn event(&mut self, event: &HostEvent) {
        let Some((epoch, sender)) = &self.current else {
            return;
        };
        if let Err(TrySendError::Full(event)) = sender.try_send(event.clone()) {
            let epoch = epoch.clone();
            self.subscribed(&epoch);
            if let Some((_, sender)) = &self.current {
                // The new stream is empty, so this can fail only once the settler has ended.
                let _ = sender.try_send(event);
            }
        }
    }

    pub fn lost(&mut self) {
        self.current = None;
    }
}

/// Both sides of the forwarding, for the daemon that owns the native host.
pub(crate) fn host_streams(
    mode: SupervisorMode,
) -> (HostForward, Option<mpsc::UnboundedReceiver<HostStream>>) {
    if mode != SupervisorMode::Owner {
        return (HostForward::default(), None);
    }
    let (streams, receiver) = mpsc::unbounded_channel();
    let forward = HostForward {
        streams: Some(streams),
        current: None,
    };
    (forward, Some(receiver))
}

/// What the settler reads of the host beside its events.
pub(crate) trait HostView: Sync {
    fn epochs(&self) -> impl Future<Output = Result<EpochSnapshot>> + Send;

    /// The host's terminals, read over a control connection of its own.
    fn inventory(&self) -> impl Future<Output = Result<Inventory>> + Send;
}

/// Recovers `settler` on every new stream and applies the events that follow, until the
/// feed ends. A failure withdraws readiness and lists again after the feed's retry pause.
pub(crate) async fn settle<E: HostEffects, V: HostView>(
    settler: &Settler<E>,
    view: &V,
    mut streams: mpsc::UnboundedReceiver<HostStream>,
) {
    // The host whose terminals may still be recorded as live.
    let mut known: Option<String> = None;
    let mut next = streams.recv().await;
    while let Some(mut stream) = next {
        // Only the newest stream still has a sender.
        while let Ok(newer) = streams.try_recv() {
            stream = newer;
        }
        settler.interrupt();
        if known.as_ref().is_some_and(|epoch| *epoch != stream.epoch) {
            bury(settler, view, &mut known).await;
        }
        known = Some(stream.epoch.clone());
        // A newer stream drops the running recovery before it can publish readiness.
        next = tokio::select! {
            biased;
            newer = streams.recv() => newer,
            () = follow_stream(settler, view, stream) => {
                settler.interrupt();
                next_stream(settler, view, &mut known, &mut streams).await
            }
        };
    }
    settler.interrupt();
}

/// Recovers on `stream` and applies its events until it is lost.
async fn follow_stream<E: HostEffects, V: HostView>(
    settler: &Settler<E>,
    view: &V,
    mut stream: HostStream,
) {
    let mut reported = false;
    while !stream.events.is_closed() {
        let failure = match recover(settler, view, &mut stream).await {
            Ok(()) => {
                reported = false;
                loop {
                    let Some(event) = stream.events.recv().await else {
                        return;
                    };
                    if let Err(error) = settler.observe(&event).await {
                        break error;
                    }
                }
            }
            Err(error) => error,
        };
        settler.interrupt();
        if !reported {
            tracing::warn!(target: TARGET, "Terminal settlement failed; listing the host again: {failure:#}");
            reported = true;
        }
        tokio::time::sleep(RETRY).await;
    }
}

async fn recover<E: HostEffects, V: HostView>(
    settler: &Settler<E>,
    view: &V,
    stream: &mut HostStream,
) -> Result<()> {
    let epochs = view.epochs().await?;
    let inventory = view.inventory().await?;
    ensure!(
        inventory.epoch == stream.epoch,
        "the host changed between its events and its inventory"
    );
    // Later events stay queued and follow in sequence.
    let mut replay = Vec::new();
    while let Ok(event) = stream.events.try_recv() {
        replay.push(event);
    }
    settler.recover(&epochs, &inventory, &replay).await
}

/// Waits for the next stream. A lost connection proves nothing about the host, so its
/// terminals are orphaned only once the supervisor has recorded its exit.
async fn next_stream<E: HostEffects, V: HostView>(
    settler: &Settler<E>,
    view: &V,
    known: &mut Option<String>,
    streams: &mut mpsc::UnboundedReceiver<HostStream>,
) -> Option<HostStream> {
    while known.is_some() {
        if let Ok(next) = tokio::time::timeout(RETRY, streams.recv()).await {
            return next;
        }
        bury(settler, view, known).await;
    }
    streams.recv().await
}

/// Settles the terminals of the `known` host if its exit is recorded, and then forgets it.
async fn bury<E: HostEffects, V: HostView>(
    settler: &Settler<E>,
    view: &V,
    known: &mut Option<String>,
) {
    let settled = async {
        let epochs = view.epochs().await?;
        let dead = known
            .as_ref()
            .is_some_and(|epoch| epochs.exited_epochs.contains(epoch));
        if dead {
            settler.host_died().await?;
        }
        anyhow::Ok(dead)
    };
    match settled.await {
        Ok(true) => *known = None,
        Ok(false) => {}
        Err(error) => {
            tracing::debug!(target: TARGET, "Terminals of a lost host are not settled yet: {error:#}");
        }
    }
}

/// Ends the process group `terminal` records, only while its leader is still that process.
/// `false` asks it to end, `true` kills it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn signal_recorded(
    system: &dyn GroupSystem,
    terminal: &Terminal,
    force: bool,
) -> GroupSignal {
    let Some((pgid, born)) = crate::run_terminal::recorded_group_identity(terminal) else {
        return GroupSignal::NotProven;
    };
    let same = |start| born.matches(&serde_json::json!(start));
    signal_recorded_group_with(system, pgid, &same, &[], force)
}

/// Asks the process group `terminal` records to end, and says whether it was signalled.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn reap_recorded(system: &dyn GroupSystem, terminal: &Terminal) -> bool {
    signal_recorded(system, terminal, false) == GroupSignal::Sent
}
