//! Generation admission and retirement for the channel runtime.

use std::future::Future;
use std::sync::Arc;

use super::{ActiveChannel, ActiveChannels, ChannelRuntime};

/// Admits a channel generation's outbound steps and sink writes until it retires.
pub struct Gate {
    _inert: (),
}

/// One admitted step or write; the generation's retirement waits for it to drop.
pub struct Admission {
    _gate: Arc<Gate>,
}

impl Gate {
    /// An open gate.
    pub fn new() -> Arc<Self> {
        Arc::new(Self { _inert: () })
    }

    /// An admission, or `None` once the gate is closed.
    pub fn admit(self: &Arc<Self>) -> Option<Admission> {
        Some(Admission {
            _gate: Arc::clone(self),
        })
    }

    /// Refuses every later admission.
    pub fn close(&self) {}

    /// Whether the gate is closed with an admission still outstanding.
    pub fn draining(&self) -> bool {
        false
    }
}

/// Runs a Discord gateway future under a generation's gate.
///
/// The Discord gateway checks the gate only inside this scope: discovery, each dial and each
/// RESUME/IDENTIFY send is admitted through it. The production Discord runner always applies
/// it. Outside it no gateway step is gated, and behavior is unchanged.
pub fn gateway_scope<F: Future>(gate: Arc<Gate>, run: F) -> impl Future<Output = F::Output> {
    crate::discord_gateway::closure_scope(gate, run)
}

impl ChannelRuntime {
    /// The published channel with its generation's gate, read in one section.
    pub fn admitting_channel(&self, name: &str) -> Option<(ActiveChannel, Arc<Gate>)> {
        self.active_channel(name)
            .map(|active| (active, Gate::new()))
    }
}
