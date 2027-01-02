//! Workspace events the installed model cannot take yet (#27712).
//!
//! The daemon can publish a change between reading a snapshot and sending it, so
//! an event can arrive before its workspace is installed. And once events were
//! lost, applying a later one would raise the model's watermark, and the snapshot
//! that repairs the loss would then look older than the model. Both kinds of event
//! wait here until the snapshot they belong on is installed.

use super::WORKSPACE_EVENT_BUFFER;
use crate::daemon::WorkspaceEvent;

#[derive(Debug, Default)]
pub(super) struct EventHold {
    kept: Vec<WorkspaceEvent>,
    repair: Repair,
    /// A replay or a repair changed the model outside `handle_live_event`, so
    /// the loop still has terminals to open and panes to attach.
    follow_up: bool,
}

/// What lost events still need before the model may follow events again.
#[derive(Debug, Default, PartialEq, Eq)]
enum Repair {
    #[default]
    None,
    /// Events were lost after every attach sent so far.
    Due,
    /// An attach may be sent, and any attach sent from now on repairs the loss.
    Attaching,
}

impl EventHold {
    /// Whether every event has to wait for the repairing snapshot.
    pub(super) fn holding(&self) -> bool {
        self.repair != Repair::None
    }

    /// Keep an event for its snapshot. One too many counts as lost events.
    pub(super) fn keep(&mut self, event: WorkspaceEvent) {
        if self.kept.len() < WORKSPACE_EVENT_BUFFER {
            self.kept.push(event);
        } else {
            self.events_lost();
        }
    }

    /// Only an attach sent after this one brings the lost changes back.
    pub(super) fn events_lost(&mut self) {
        self.kept.clear();
        self.repair = Repair::Due;
    }

    /// `true` once per loss: the caller sends the repairing attach.
    pub(super) fn start_repair(&mut self) -> bool {
        let due = self.repair == Repair::Due;
        if due {
            self.repair = Repair::Attaching;
        }
        due
    }

    /// An attach beside the loop was answered. A loss after it was sent stays due.
    pub(super) fn attached(&mut self) {
        if self.repair == Repair::Attaching {
            self.attached_inline();
        }
    }

    /// An attach was awaited inline: no event was read since it was sent, so its
    /// snapshot covers every loss seen so far.
    pub(super) fn attached_inline(&mut self) {
        self.follow_up |= self.holding();
        self.repair = Repair::None;
    }

    /// The kept events of the installed workspace, in the order they arrived.
    /// The events of another workspace stay for the attach that awaits them.
    pub(super) fn take_for(&mut self, workspace_id: &str) -> Vec<WorkspaceEvent> {
        if self.holding() {
            return Vec::new();
        }
        let (events, others) = std::mem::take(&mut self.kept)
            .into_iter()
            .partition::<Vec<_>, _>(|event| event.workspace_id == workspace_id);
        self.kept = others;
        self.follow_up |= !events.is_empty();
        events
    }

    pub(super) fn follow_up_due(&self) -> bool {
        self.follow_up
    }

    pub(super) fn follow_up_done(&mut self) {
        self.follow_up = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(workspace_id: &str, seq: u64) -> WorkspaceEvent {
        let mut event: WorkspaceEvent = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/terminal_ws_golden/workspace_event.json"
        ))
        .expect("workspace event fixture");
        event.workspace_id = workspace_id.into();
        event.seq = seq;
        event
    }

    #[test]
    fn a_snapshot_takes_only_its_own_events() {
        let mut hold = EventHold::default();
        hold.keep(event("a", 1));
        hold.keep(event("b", 2));
        hold.keep(event("a", 3));
        let seqs = |events: Vec<WorkspaceEvent>| -> Vec<u64> {
            events.iter().map(|event| event.seq).collect()
        };
        assert_eq!(seqs(hold.take_for("a")), [1, 3]);
        assert!(hold.follow_up_due());
        assert_eq!(seqs(hold.take_for("b")), [2]);
    }

    #[test]
    fn one_event_too_many_needs_an_attach_sent_after_it() {
        let mut hold = EventHold::default();
        for seq in 1..=WORKSPACE_EVENT_BUFFER as u64 {
            hold.keep(event("a", seq));
        }
        assert!(!hold.holding(), "the buffer holds its limit");

        hold.keep(event("a", 5_000));
        hold.attached();
        assert!(hold.holding(), "that attach was sent before the loss");
        assert!(
            hold.take_for("a").is_empty(),
            "lost events are not replayed"
        );

        assert!(hold.start_repair());
        assert!(!hold.start_repair(), "one attach per loss");
        hold.events_lost();
        hold.attached();
        assert!(
            hold.holding(),
            "a loss during the repair needs another attach"
        );

        assert!(hold.start_repair());
        hold.keep(event("a", 6_000));
        hold.attached();
        assert_eq!(hold.take_for("a").len(), 1);
        assert!(!hold.holding());
        assert!(hold.follow_up_due());
    }
}
