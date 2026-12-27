//! The pane a hook reports is stored only when the hook's own attested CLI is proven to sit in
//! it. A CLI may inherit the pane variables of another seat, as a background session does.

use std::sync::Arc;

use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::model::SessionRow;
use gobby_terminals::native_seat::SeatProbe;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{LocalCliProof, NativeTerminalStore};

/// The kernel reads behind a pane proof, and the time all of them together may take.
#[derive(Clone)]
pub struct PaneProbe {}

impl PaneProbe {
    /// `probe` under the configured `hooks.terminal_probe_timeout_ms`.
    pub fn configured(_probe: Arc<dyn SeatProbe>, _active_values: &Map<String, Value>) -> Self {
        unimplemented!("#27487 step A")
    }
}

/// What the kernel says about one CLI and one reported pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneProof {
    /// The CLI and the pane's shell share a controlling terminal.
    Same,
    /// Both terminals were read, both processes are the recorded ones, and the terminals differ.
    Different,
    /// Anything else, a probe over its limit included. It changes neither pane key.
    Unreadable,
}

/// A proof and the facts it rests on, for the recheck inside the transaction that uses it.
pub struct ProbedPane {
    pub proof: PaneProof,
}

impl NativeTerminalStore {
    /// Proves the pane `reported` against `cli`, the hook's attested CLI, outside any
    /// transaction. `None` when `session` is bound to that pane already: nothing is probed.
    pub async fn probe_pane(
        &self,
        _probe: &PaneProbe,
        _session: Uuid,
        _reported: Uuid,
        _cli: Option<LocalCliProof>,
    ) -> anyhow::Result<Option<ProbedPane>> {
        unimplemented!("#27487 step A")
    }

    /// Merges `context` into the session in one transaction. The proof counts only while the row
    /// and the pane still are what was probed: `Same` stores and binds the pane, `Different`
    /// removes it from a row that names it, and otherwise neither pane key changes.
    pub async fn backfill_probed(
        &self,
        _session: Uuid,
        _scope: HookMutationScope,
        _context: &Map<String, Value>,
        _probed: ProbedPane,
    ) -> anyhow::Result<Option<SessionRow>> {
        unimplemented!("#27487 step A")
    }
}
