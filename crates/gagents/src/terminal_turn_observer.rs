//! Dormant observer for a turn interrupted through the terminal write seam.

use std::future::Future;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_terminals::turn_observer::TerminalTurnObserver;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::turn::TurnReducer;

pub struct ObservedTerminalSession {
    pub session_id: Uuid,
    pub source: String,
    pub active: bool,
}

pub type TerminalSessionLookup =
    Arc<dyn Fn(Uuid) -> BoxFut<'static, Option<ObservedTerminalSession>> + Send + Sync>;

pub struct MediatedInterruptObserver {
    _ingress: mpsc::Sender<()>,
}

impl TerminalTurnObserver for MediatedInterruptObserver {}

pub fn observer_channel(
    _lookup: TerminalSessionLookup,
    _reducer: Arc<dyn TurnReducer>,
) -> (MediatedInterruptObserver, impl Future<Output = ()> + Send) {
    let (sender, mut receiver) = mpsc::channel(64);
    let observer = MediatedInterruptObserver { _ingress: sender };
    (
        observer,
        async move { while receiver.recv().await.is_some() {} },
    )
}
