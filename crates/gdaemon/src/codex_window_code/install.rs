//! The serving daemon's window linker.

use std::sync::Arc;

use gobby_core::family::Extensions;
use gobby_sessions::status_sink_from;
use gobby_terminals::WorkspaceRead;
use gobby_terminals::family::{RouteLatch, SupervisorMode};

use super::WindowLinker;
use crate::front_door::hook_execution::lanes::{LaneHandles, LiveWindows, linked_submit};
use crate::native_seat_repair::{NativeSeatRepair, SystemProbe};
use crate::run_terminal::GtermRunHost;
use crate::wake_host::{NativeComposerLedger, TranscriptTurn};

/// Inserts the linker over the installed [`LaneHandles`] and this machine's gterm host. Without
/// the lane handles nothing is inserted, and no prompt brings a code.
pub(crate) fn install(extensions: &mut Extensions) {
    let Some(handles) = extensions.get::<LaneHandles>() else {
        tracing::warn!("Codex windows stay unlinked: no lane handles");
        return;
    };
    let pool = &handles.pool;
    let status = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let mut repair =
        NativeSeatRepair::new(Arc::clone(pool), handles.hub, status, Arc::new(SystemProbe));
    if let Some(workspaces) = extensions.get::<WorkspaceRead>() {
        repair = repair.announcing_labels(workspaces);
    }
    let host = GtermRunHost::new(Arc::clone(pool), handles.home.clone(), handles.hub);
    let turn = TranscriptTurn::new(
        Arc::clone(pool),
        handles.hub,
        handles.user_home.clone(),
        handles.config.clone(),
    );
    let mut linker = WindowLinker::new(
        repair,
        Arc::new(host),
        Arc::new(LiveWindows),
        Arc::new(turn),
    );
    // A daemon that only watches the terminal host leaves the composer ledger to its worker.
    let owns_terminals = extensions
        .get::<RouteLatch>()
        .is_some_and(|route| route.mode() == SupervisorMode::Owner);
    if owns_terminals && let Some(ledger) = extensions.get::<NativeComposerLedger>() {
        linker = linker.with_linked_submit(linked_submit(
            Arc::clone(pool),
            handles.hub,
            ledger,
            Arc::clone(&handles.attention),
        ));
    }
    extensions.insert(Arc::new(linker));
}
