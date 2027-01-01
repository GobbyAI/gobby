//! The live client's side of the daemon-owned workspace (plan
//! gclient-workspaces 4.2): attach on every (re)connect, follow the panes
//! the daemon's events name, and open their terminals on demand.

use super::*;
use crate::daemon::{WorkspaceEvent, WorkspaceEventKind, WorkspaceSnapshot};

impl Workspace<LiveDaemon> {
    /// Attach the window's workspace (`attach_target`; absent fields leave
    /// the daemon to pick the local node's `default`) and take its snapshot
    /// as the model. Every reconnect re-attaches: the reader forgets the
    /// attachment with the socket, and the daemon may have restarted.
    pub async fn attach_live_workspace(&mut self) -> Result<(), DaemonError> {
        let project_id = self
            .attach
            .workspace
            .is_none()
            .then_some(self.attach.project_id.as_deref())
            .flatten();
        let snapshot = self
            .daemon
            .attach_workspace(
                self.attach.node.as_deref(),
                self.attach.workspace.as_deref(),
                project_id,
            )
            .await?;
        self.event_hold.attached_inline();
        self.install_workspace_snapshot(snapshot);
        Ok(())
    }

    /// Install the answer of an attach that ran beside the loop.
    pub(super) fn install_attached_workspace(&mut self, snapshot: WorkspaceSnapshot) {
        self.event_hold.attached();
        self.install_workspace_snapshot(snapshot);
    }

    /// Install a snapshot, then the events of its workspace that arrived before it.
    pub(super) fn install_workspace_snapshot(&mut self, snapshot: WorkspaceSnapshot) {
        let workspace_id = snapshot.workspace.id.clone();
        self.apply_workspace_snapshot(snapshot);
        for event in self.event_hold.take_for(&workspace_id) {
            self.apply_live_workspace_event(&event);
        }
    }

    /// Point the next attach at `target`; startup sets it from the flags.
    pub fn set_attach_target(&mut self, target: AttachTarget) {
        self.attach = target;
    }

    pub fn attach_target(&self) -> &AttachTarget {
        &self.attach
    }

    /// Apply a `workspace_event` and note where a pending placement landed;
    /// `true` when the model changed.
    pub(super) fn apply_live_workspace_event(&mut self, event: &WorkspaceEvent) -> bool {
        if !self.apply_workspace_event(event) {
            return false;
        }
        // A removed pane takes its terminal view with it, unless the accepted
        // model still shows that terminal in another pane.
        if event.kind == WorkspaceEventKind::PaneRemoved {
            for pane in &event.panes {
                let Some(terminal_id) = pane.terminal_id.as_deref() else {
                    continue;
                };
                let shown = self.workspace_model().is_some_and(|model| {
                    model
                        .panes()
                        .any(|pane| pane.terminal_id.as_deref() == Some(terminal_id))
                });
                if !shown {
                    self.drop_terminal_panes(terminal_id);
                }
            }
        }
        for pane in &event.panes {
            let Some(terminal_id) = pane.terminal_id.as_deref() else {
                continue;
            };
            if self.pending_placements.remove(terminal_id) {
                self.placed_panes
                    .push((pane.tab_id.clone(), pane.id.clone()));
            }
        }
        // Only an explicit select moves the view; a `focus_hints` event is
        // another window persisting its own focus (#23265).
        if event.kind == WorkspaceEventKind::FocusRequested {
            if let Some(tab) = event.tabs.first() {
                self.requested_focus = Some((tab.project_id.clone(), tab.id.clone()));
            }
        }
        true
    }

    /// `(project, tab)` of the select waiting to be shown.
    pub(super) fn take_requested_focus(&mut self) -> Option<(String, String)> {
        self.requested_focus.take()
    }

    /// Remember that `terminal_id`'s placement op is in flight, so the
    /// event that places it moves this window's focus there.
    pub(super) fn expect_placement(&mut self, terminal_id: &str) {
        self.pending_placements.insert(terminal_id.to_string());
    }

    /// Record a placement whose op has replied with `pane_id`. The daemon can
    /// publish the placing event before that reply, so a pane the model
    /// already holds is placed now; otherwise its event is still expected.
    pub(super) fn expect_replied_placement(&mut self, terminal_id: &str, pane_id: &str) {
        let placed = self
            .workspace_model()
            .and_then(|model| model.pane(pane_id))
            .map(|pane| (pane.tab_id.clone(), pane.id.clone()));
        match placed {
            Some(placement) => self.placed_panes.push(placement),
            None => self.expect_placement(terminal_id),
        }
    }

    /// Forget a placement the daemon refused, so the event that later
    /// names the terminal is another window's placement, not this one's.
    pub(super) fn forget_placement(&mut self, terminal_id: &str) {
        self.pending_placements.remove(terminal_id);
    }

    /// `(tab, pane)` of every placement that landed since the last call.
    pub(super) fn take_placed_panes(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.placed_panes)
    }

    /// Hold `placements` for a later projection: they landed in tabs the
    /// shown bar does not carry.
    pub(super) fn hold_placed_panes(&mut self, placements: Vec<(String, String)>) {
        self.placed_panes = placements;
    }

    /// Open the terminal of every pane in the focused project's tabs that
    /// the roster has not delivered. A row the daemon does not serve yet
    /// stays unresolved: its slot renders empty until a later event or
    /// reconcile retries.
    pub(super) fn unresolved_terminal_ids(&self) -> Vec<String> {
        let Some(project) = self.project_id.as_deref() else {
            return Vec::new();
        };
        let Some(model) = &self.workspace_model else {
            return Vec::new();
        };
        model
            .panes()
            .filter(|pane| {
                model
                    .tab(&pane.tab_id)
                    .is_some_and(|tab| tab.project_id == project)
            })
            .filter_map(|pane| pane.terminal_id.clone())
            .filter(|terminal_id| self.pane_for_terminal(terminal_id).is_none())
            .collect()
    }

    /// Whether `terminal_id` is still unresolved in the selected project now.
    /// A read started earlier must not install into a pane that closed or a
    /// project that lost focus.
    pub(super) fn is_unresolved_terminal(&self, terminal_id: &str) -> bool {
        self.unresolved_terminal_ids()
            .iter()
            .any(|unresolved| unresolved == terminal_id)
    }

    pub(super) async fn open_unresolved_terminals(&mut self) {
        for terminal_id in self.unresolved_terminal_ids() {
            // Best effort: an unavailable row leaves the slot empty.
            let failure = self.open_live_terminal(&terminal_id).await.err();
            self.record_open(&terminal_id, failure.map(|error| error.to_string()));
        }
    }

    /// Records the outcome of the latest open of `terminal_id`: `failure` is
    /// the error text of a failed open, `None` for one that succeeded or is
    /// in flight. A failed open is not retried until a later event, so its
    /// split stops holding focus.
    pub(super) fn record_open(&mut self, terminal_id: &str, failure: Option<String>) {
        match failure {
            Some(text) => {
                self.open_failures.insert(terminal_id.to_string(), text);
            }
            None => {
                self.open_failures.remove(terminal_id);
            }
        }
    }

    pub(super) fn open_failed(&self, terminal_id: &str) -> bool {
        self.open_failure(terminal_id).is_some()
    }

    /// The error text the latest failed open of `terminal_id` returned.
    pub(super) fn open_failure(&self, terminal_id: &str) -> Option<&str> {
        self.open_failures.get(terminal_id).map(String::as_str)
    }

    /// Drops the failures of terminals that no pane names any more: a split
    /// that left the workspace has nothing left to wait on.
    pub(super) fn forget_vanished_open_failures(&mut self) {
        let Some(model) = self.workspace_model() else {
            return;
        };
        let named: HashSet<String> = model
            .panes()
            .filter_map(|pane| pane.terminal_id.clone())
            .collect();
        self.open_failures
            .retain(|terminal_id, _| named.contains(terminal_id));
    }
}
