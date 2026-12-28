use super::Registry;
use tokio::sync::broadcast;
use uuid::Uuid;

/// A change in the focus aggregate across a terminal's live attachments.
#[derive(Clone, Copy, Debug)]
pub struct FocusChange {
    pub sequence: u64,
    pub terminal_id: Uuid,
    pub focused: bool,
}

/// The full focus aggregate and the last change included in it.
#[derive(Debug)]
pub struct FocusSnapshot {
    pub sequence: u64,
    pub terminals: Vec<Uuid>,
}

impl Registry {
    /// Subscribe before reading the snapshot. If the listener lags, refresh the snapshot.
    pub fn subscribe_focus(&self) -> broadcast::Receiver<FocusChange> {
        self.focus_changes.subscribe()
    }

    pub async fn focus_snapshot(&self) -> FocusSnapshot {
        let state = self.state.lock().await;
        let terminals = state
            .terminals
            .iter()
            .filter(|(_, terminal)| terminal.records.values().any(|r| !r.finalized && r.focused))
            .map(|(id, _)| *id)
            .collect();
        FocusSnapshot {
            sequence: state.focus_sequence,
            terminals,
        }
    }
}
