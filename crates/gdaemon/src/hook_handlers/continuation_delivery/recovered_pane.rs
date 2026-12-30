use gobby_core::process_identity::{process_birth_identity, table::terminal_facts};
use gobby_core::route_family::BoxFut;
use gobby_sessions::compact_continuation::SameTerminal;
use gobby_sessions::model::SessionRow;
use gobby_terminals::repository::{Backend, Ownership, State, Terminal};
use serde_json::Value;
use uuid::Uuid;

use super::{LocalCliProof, Verification, VerifiedLocalPane, verify_terminal};
use crate::terminal_tools::target_gate::same_binding;

/// A recovery target reconstructed from a bound row and rechecked against the kernel.
pub(crate) struct RecoveredLocalPane {
    terminal: Terminal,
    proof: LocalCliProof,
}

impl RecoveredLocalPane {
    pub(crate) async fn from_bound_rows(
        terminal: Terminal,
        session: &SessionRow,
        machine: Uuid,
    ) -> Option<Self> {
        if terminal.session_id != Some(session.id)
            || terminal.machine_id != machine
            || session.machine_id != machine
            || terminal.project_id != session.project_id
            || terminal.host_epoch.as_deref().is_none_or(str::is_empty)
        {
            return None;
        }
        let context = session.terminal_context.as_ref()?;
        let pid = u32::try_from(context.get("parent_pid")?.as_u64()?).ok()?;
        let started = context.get("parent_create_time")?.as_f64()?;
        if pid == 0 || !started.is_finite() || started <= 0.0 {
            return None;
        }
        let birth = tokio::task::spawn_blocking(move || process_birth_identity(pid))
            .await
            .ok()??;
        if birth.created_at != started {
            return None;
        }
        let pane = Self {
            terminal,
            proof: LocalCliProof { pid, birth },
        };
        pane.still_current(&pane.terminal).await.then_some(pane)
    }
}

impl VerifiedLocalPane for RecoveredLocalPane {
    fn terminal_id(&self) -> Uuid {
        self.terminal.id
    }

    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool> {
        Box::pin(async move {
            if terminal.state != State::Live
                || terminal.backend != Backend::Native
                || terminal.ownership != Ownership::Gobby
                || !same_binding(&self.terminal, terminal)
                || !matches!(
                    verify_terminal(&self.proof, terminal).await,
                    Verification::Verified
                )
            {
                return false;
            }
            let pid = self.proof.pid;
            let expected_birth = self.proof.birth.clone();
            tokio::task::spawn_blocking(move || {
                terminal_facts(pid).is_some_and(|facts| {
                    facts.tty.is_some()
                        && facts.pgid > 0
                        && facts.foreground_group == Some(facts.pgid)
                }) && process_birth_identity(pid).as_ref() == Some(&expected_birth)
            })
            .await
            .unwrap_or(false)
        })
    }
}

impl SameTerminal for RecoveredLocalPane {
    fn pid(&self) -> u32 {
        self.proof.pid
    }

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move {
            stored.get("parent_pid").and_then(Value::as_u64) == Some(u64::from(self.proof.pid))
                && stored.get("parent_create_time").and_then(Value::as_f64)
                    == Some(self.proof.birth.created_at)
                && self.still_current(&self.terminal).await
        })
    }
}
