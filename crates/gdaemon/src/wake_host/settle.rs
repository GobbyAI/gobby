//! Feeds the terminal settler from the composer feed's host event stream.
//!
//! The feed is the only subscriber. It forwards without waiting, so composer state never lags
//! behind the host while the settler works in the database.

use anyhow::Result;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_core::process_identity::group::GroupSystem;
use gobby_terminals::control::{HostEvent, Inventory};
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::host::EpochSnapshot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_terminals::repository::Terminal;
use gobby_terminals::settler::{HostEffects, Settler};
use tokio::sync::mpsc;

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
}

impl HostForward {
    pub fn subscribed(&mut self, _epoch: &str) {}

    /// Forwards one event. A full stream is lost; the event then opens the next one.
    pub fn event(&mut self, _event: &HostEvent) {}

    pub fn lost(&mut self) {}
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
    _settler: &Settler<E>,
    _view: &V,
    _streams: mpsc::UnboundedReceiver<HostStream>,
) {
}

/// Ends the process group `terminal` records, only while its leader is still that process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn reap_recorded(_system: &dyn GroupSystem, _terminal: &Terminal) {}
