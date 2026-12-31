//! Automatic native seat repair for local Codex and Claude terminal sessions.
//!
//! A Codex TUI resumed in place has no argv thread key. A Claude prompt can arrive after
//! its durable native binding was lost. Before an eligible hook runs, this owner rechecks
//! the saved seat or binds the one native pane whose shell runs the session's CLI in the
//! foreground. The kernel proves ownership. A refusal leaves ownership as it was and
//! lets the hook proceed.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::AutomaticTerminalRepair;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_terminals::WorkspaceRead;
use gobby_terminals::native_seat::{
    Foreground, ProbeError, SeatProbe, SeatSession, eligible, foreground_cli_check,
    inspect_foreground, recorded_cli, seat_context, single_candidate,
};
use gobby_terminals::repository::{self, RepositoryError, Terminal, session_binding};
use serde_json::{Map, Value};
use uuid::Uuid;

mod system_probe;
mod window_code;

pub use system_probe::SystemProbe;
pub(crate) use window_code::WindowClaim;

/// How a repair reached its binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairPath {
    /// The saved seat was verified with no scan, lock or write.
    Fast,
    /// The one proven candidate was bound under the session and terminal locks.
    Scanned,
}

/// Why a repair left the session unbound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a local terminal session in an owner status.
    Precondition,
    /// The recorded CLI does not own its terminal's foreground.
    NotOwned,
    /// The foreground process is not the session's CLI.
    CliMismatch,
    /// No single native pane proves the seat.
    NoUniqueCandidate,
    /// The session row changed before the lock.
    SessionChanged,
    /// The terminal row changed before the lock.
    TerminalChanged,
    /// The fresh OS proof under the locks differs from the scan's.
    PostLockProof,
    /// The pane's holder is live and its recorded process runs.
    LiveHolder,
    /// The pane's holder process could not be probed.
    HolderUnverifiable,
    /// Another live session claims the same CLI process.
    Competitor,
    /// A competing session's CLI identity cannot be read.
    CompetitorUnverifiable,
    /// The printed code is spent, replaced or past its lifetime.
    CodeEnded,
    /// The pane's thread has an open turn, or its hook arrived after the code was made.
    HolderBusy,
    /// The lease changed since the search for the code started.
    LeaseChanged,
}

/// The result of one repair attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOutcome {
    Bound {
        terminal: Uuid,
        path: RepairPath,
        /// The stale holder the bind replaced, if any.
        previous: Option<Uuid>,
    },
    Refused(Refusal),
}

#[cfg(test)]
pub(crate) type BeforeLock = Box<dyn Fn() -> BoxFut<'static, ()> + Send + Sync>;

/// The terminal domain's automatic seat repair, bound to the sessions owner.
pub struct NativeSeatRepair {
    pool: Arc<Pool>,
    machine: Uuid,
    status: StatusSink,
    probe: Arc<dyn SeatProbe>,
    workspaces: Option<Arc<WorkspaceRead>>,
    #[cfg(test)]
    before_lock: Option<BeforeLock>,
}

/// Why the locked transaction stopped. A refusal rolls back as an error does, but the
/// repair reports it as an outcome.
enum Abort {
    Refused(Refusal),
    Failed(RepositoryError),
}

impl From<TransactionError> for Abort {
    fn from(error: TransactionError) -> Self {
        Self::Failed(error.into())
    }
}

impl From<RepositoryError> for Abort {
    fn from(error: RepositoryError) -> Self {
        Self::Failed(error)
    }
}

/// The CLI and seat the scan proved, which the locked recheck must find again.
struct Proven {
    pid: u32,
    terminal: Terminal,
    context: Map<String, Value>,
}

impl NativeSeatRepair {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        status: StatusSink,
        probe: Arc<dyn SeatProbe>,
    ) -> Self {
        Self {
            pool,
            machine,
            status,
            probe,
            workspaces: None,
            #[cfg(test)]
            before_lock: None,
        }
    }

    /// Announce the pane labels a rebind clears through `workspaces`.
    pub fn announcing_labels(mut self, workspaces: Arc<WorkspaceRead>) -> Self {
        self.workspaces = Some(workspaces);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_before_lock(mut self, hook: BeforeLock) -> Self {
        self.before_lock = Some(hook);
        self
    }

    /// Verify or repair the session's native seat.
    pub(crate) async fn outcome(&self, session: &SessionRow) -> Result<RepairOutcome, DomainError> {
        if session.session_type != "terminal"
            || session.machine_id != self.machine
            || !owner_status(session.status.as_deref())
        {
            return Ok(RepairOutcome::Refused(Refusal::Precondition));
        }
        let seat = seat_session(session);
        let probe = self.probe.as_ref();
        let Foreground::Owned { pid, .. } = inspect_foreground(probe, &seat.terminal_context)
        else {
            return Ok(RepairOutcome::Refused(Refusal::NotOwned));
        };
        if foreground_cli_check(probe, pid, &session.source).is_err() {
            return Ok(RepairOutcome::Refused(Refusal::CliMismatch));
        }
        if let Some(terminal) = self.saved_seat(&seat, pid).await? {
            return Ok(RepairOutcome::Bound {
                terminal,
                path: RepairPath::Fast,
                previous: None,
            });
        }
        let rows = self
            .read(async |tx| repository::list_reconcilable(tx, self.machine).await)
            .await?;
        let candidates = rows
            .into_iter()
            .filter(|row| eligible(row, &seat))
            .filter_map(|row| {
                let context = seat_context(probe, &seat, &row, pid)?;
                Some(Proven {
                    pid,
                    terminal: row,
                    context,
                })
            })
            .collect();
        let Some(proven) = single_candidate(candidates) else {
            return Ok(RepairOutcome::Refused(Refusal::NoUniqueCandidate));
        };
        #[cfg(test)]
        if let Some(hook) = &self.before_lock {
            hook().await;
        }
        let bound = self
            .pool
            .transaction(None, async |tx| {
                self.bind_locked(tx, session, &seat, &proven).await
            })
            .await;
        match bound {
            Ok(previous) => Ok(RepairOutcome::Bound {
                terminal: proven.terminal.id,
                path: RepairPath::Scanned,
                previous,
            }),
            Err(Abort::Refused(refusal)) => Ok(RepairOutcome::Refused(refusal)),
            Err(Abort::Failed(error)) => Err(internal(error)),
        }
    }

    /// The saved terminal when it still proves this session's seat; no lock and no write.
    async fn saved_seat(&self, seat: &SeatSession, pid: u32) -> Result<Option<Uuid>, DomainError> {
        let Some(id) = seat
            .terminal_context
            .get("gobby_terminal_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            return Ok(None);
        };
        let Some(row) = self.read(async |tx| repository::get(tx, id).await).await? else {
            return Ok(None);
        };
        let saved_epoch = seat
            .terminal_context
            .get("gobby_host_epoch")
            .and_then(Value::as_str);
        let verified = eligible(&row, seat)
            && row.session_id == Some(seat.id)
            && saved_epoch == row.host_epoch.as_deref()
            && seat_context(self.probe.as_ref(), seat, &row, pid).is_some();
        Ok(verified.then_some(row.id))
    }

    async fn read<T>(
        &self,
        read: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, RepositoryError>,
    ) -> Result<T, DomainError> {
        self.pool.transaction(None, read).await.map_err(internal)
    }

    /// The locked write path in one transaction; every refusal rolls it back.
    async fn bind_locked(
        &self,
        tx: &Transaction<'_>,
        session: &SessionRow,
        seat: &SeatSession,
        proven: &Proven,
    ) -> Result<Option<Uuid>, Abort> {
        let probe = self.probe.as_ref();
        let ids = [session.id];
        let locked = session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::ForUpdate)
            .await?
            .pop()
            .filter(|locked| unchanged(locked, session))
            .ok_or(Abort::Refused(Refusal::SessionChanged))?;
        let terminal =
            session_binding::lock_open_panes(tx, proven.terminal.id, session.id, self.machine)
                .await?
                .filter(|row| eligible(row, seat) && row.host_epoch == proven.terminal.host_epoch)
                .ok_or(Abort::Refused(Refusal::TerminalChanged))?;
        let previous = self.stale_holder(tx, terminal.id, session.id).await?;
        self.check_competitors(tx, session, proven).await?;
        let fresh = match inspect_foreground(probe, &seat.terminal_context) {
            Foreground::Owned { pid, .. } if pid == proven.pid => {
                foreground_cli_check(probe, pid, &session.source)
                    .ok()
                    .and_then(|()| seat_context(probe, seat, &terminal, pid))
            }
            _ => None,
        };
        if fresh.as_ref() != Some(&proven.context) {
            return Err(Abort::Refused(Refusal::PostLockProof));
        }
        let outcome = session_binding::bind_session(
            tx,
            terminal.id,
            session.id,
            session.project_id,
            previous,
        )
        .await?;
        if outcome == session_binding::BindOutcome::Refused {
            return Err(Abort::Refused(Refusal::LiveHolder));
        }
        session_binding::release_other_open_panes(tx, terminal.id, session.id, self.machine)
            .await?;
        let rows = HookRows::new(&self.pool, &self.status, None, self.machine);
        rows.backfill_terminal_context_in(tx, session.id, &proven.context, &locked)
            .await?
            .ok_or(Abort::Refused(Refusal::SessionChanged))?;
        self.announce_cleared(tx, outcome);
        Ok(previous)
    }

    /// The other session bound to the pane, once it no longer owns it: its status is not an
    /// owner status, or its recorded CLI has exited. A live or unreadable holder refuses.
    async fn stale_holder(
        &self,
        tx: &Transaction<'_>,
        terminal: Uuid,
        session: Uuid,
    ) -> Result<Option<Uuid>, Abort> {
        let Some(holder) = session_binding::bound_holder(tx, terminal, session).await? else {
            return Ok(None);
        };
        let recorded = holder
            .terminal_context
            .as_ref()
            .and_then(context_map)
            .and_then(|context| recorded_cli(&context));
        if owner_status(holder.status.as_deref())
            && let Some((pid, recorded_start)) = recorded
        {
            self.process_gone(pid, recorded_start)
                .map_err(Abort::Refused)?;
        }
        Ok(Some(holder.session_id))
    }

    /// Refuses while a holder's recorded process runs, or may run.
    fn process_gone(&self, pid: u32, recorded_start: f64) -> Result<(), Refusal> {
        match self.probe.start_time(pid) {
            Ok(start) if (start - recorded_start).abs() < 1.0 => Err(Refusal::LiveHolder),
            Err(ProbeError::Unreadable) => Err(Refusal::HolderUnverifiable),
            Ok(_) | Err(ProbeError::Gone) => Ok(()),
        }
    }

    /// Refuse when another live terminal session on this machine, in any project, records
    /// the same CLI process, or records it in a form that cannot be compared.
    async fn check_competitors(
        &self,
        tx: &Transaction<'_>,
        session: &SessionRow,
        proven: &Proven,
    ) -> Result<(), Abort> {
        let cli_start = proven
            .context
            .get("parent_create_time")
            .and_then(Value::as_f64)
            .ok_or(Abort::Refused(Refusal::PostLockProof))?;
        let rows = tx
            .query(
                "SELECT terminal_context->>'parent_create_time' FROM sessions
                 WHERE machine_id = $1 AND id <> $2 AND status = ANY($3)
                   AND session_type = 'terminal' AND terminal_context->>'parent_pid' = $4",
                &[
                    &session.machine_id,
                    &session.id,
                    &&TERMINAL_OWNER_STATUSES[..],
                    &proven.pid.to_string(),
                ],
            )
            .await?;
        for row in rows {
            let recorded: Option<String> = row.try_get(0).map_err(TransactionError::from)?;
            match recorded.and_then(|text| text.trim().parse::<f64>().ok()) {
                Some(start) if start.is_finite() => {
                    if (start - cli_start).abs() < 1.0 {
                        return Err(Abort::Refused(Refusal::Competitor));
                    }
                }
                _ => return Err(Abort::Refused(Refusal::CompetitorUnverifiable)),
            }
        }
        Ok(())
    }

    /// Announce the pane whose label the bind cleared once `tx` commits. The publish runs
    /// detached, as the SessionStart terminal store's does.
    fn announce_cleared(&self, tx: &Transaction<'_>, outcome: session_binding::BindOutcome) {
        let (
            Some(workspaces),
            session_binding::BindOutcome::Bound {
                cleared_pane: Some(pane),
            },
        ) = (&self.workspaces, outcome)
        else {
            return;
        };
        let workspaces = Arc::clone(workspaces);
        tx.after_commit(Box::new(move || {
            tokio::spawn(async move { workspaces.publish_pane_label(pane).await });
            Ok(())
        }));
    }
}

impl AutomaticTerminalRepair for NativeSeatRepair {
    fn repair<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, DomainError>> {
        Box::pin(async move {
            Ok(match self.outcome(session).await? {
                RepairOutcome::Bound { .. } => None,
                RepairOutcome::Refused(refusal) => Some(format!("{refusal:?}")),
            })
        })
    }
}

fn owner_status(status: Option<&str>) -> bool {
    status.is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
}

/// Whether the locked row is still the session the scan proved, as Python rechecks it.
fn unchanged(locked: &SessionRow, session: &SessionRow) -> bool {
    owner_status(locked.status.as_deref())
        && locked.session_type == "terminal"
        && locked.machine_id == session.machine_id
        && locked.project_id == session.project_id
        && locked.source == session.source
        && locked.external_id == session.external_id
        && locked.terminal_context == session.terminal_context
}

fn seat_session(session: &SessionRow) -> SeatSession {
    SeatSession {
        id: session.id,
        machine_id: session.machine_id,
        project_id: session.project_id,
        source: session.source.clone(),
        external_id: session.external_id.clone(),
        status: session.status.clone(),
        session_type: session.session_type.clone(),
        terminal_context: session
            .terminal_context
            .as_ref()
            .and_then(context_map)
            .unwrap_or_default(),
    }
}

/// A stored terminal context as an object: stored as one, or as the JSON text of one.
fn context_map(stored: &Value) -> Option<Map<String, Value>> {
    match stored {
        Value::Object(context) => Some(context.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}

fn internal(error: RepositoryError) -> DomainError {
    tracing::error!("native seat repair failed");
    DomainError::internal(error)
}

#[cfg(test)]
mod tests;
