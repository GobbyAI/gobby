//! Binds the pane that shows a thread's printed code.
//!
//! The screen only names the pane. The window in it is proven from the kernel as for a seat
//! repair, before the locks and again under them. A pane moves away from another live thread
//! only when that thread's own window is this one and it is in no turn.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{FenceCapture, Transaction, TransactionError};
use gobby_ingress::sessions::cli_claim::create_time_matches;
use gobby_ingress::sessions::seat_search::Seat;
use gobby_ingress::sessions::terminal_context::clear_process_identity;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_terminals::native_seat::{
    Foreground, SEAT_KEYS, eligible, foreground_cli_check, inspect_foreground, recorded_cli,
    seat_context, single_candidate,
};
use gobby_terminals::repository::{self, RepositoryError, Terminal, session_binding};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    Abort, NativeSeatRepair, Proven, Refusal, RepairOutcome, RepairPath, context_map, internal,
    owner_status, seat_session, unchanged,
};
use crate::codex_window_code::search::HostPane;
use crate::codex_window_code::{IssuedCode, WindowCodes};
use crate::wake_host::TurnProbe;

/// What a search proved, which the locked transaction must find again.
pub(crate) struct WindowClaim<'a> {
    pub codes: &'a WindowCodes,
    pub code: &'a IssuedCode,
    /// The one pane that shows the code.
    pub pane: &'a HostPane,
    /// The Codex windows of the thread's host.
    pub windows: &'a [Seat],
    pub turn: &'a dyn TurnProbe,
    /// The lease the search started under.
    pub searched_under: FenceCapture,
}

/// The claim's thread, window and pane as they were before the locks.
struct Found {
    session: SessionRow,
    window: Seat,
    proven: Proven,
    /// The other thread that holds the pane.
    holder: Option<Uuid>,
    /// The holder's transcript showed no open turn. It is never read under the locks.
    holder_idle: bool,
}

impl NativeSeatRepair {
    /// The lease a search starts under.
    pub(crate) fn capture_lease(&self) -> FenceCapture {
        self.pool.capture_fence()
    }

    /// Binds the claimed pane to the code's session and records its window there. A pane that
    /// moves from another thread leaves that thread without a recorded window.
    pub(crate) async fn bind_window(
        &self,
        claim: WindowClaim<'_>,
    ) -> Result<RepairOutcome, DomainError> {
        match self.find_and_bind(&claim).await {
            Ok(found) => Ok(RepairOutcome::Bound {
                terminal: found.proven.terminal.id,
                path: RepairPath::Scanned,
                previous: found.holder,
            }),
            Err(Abort::Refused(refusal)) => Ok(RepairOutcome::Refused(refusal)),
            Err(Abort::Failed(RepositoryError::Database(TransactionError::Stale(_)))) => {
                Ok(RepairOutcome::Refused(Refusal::LeaseChanged))
            }
            Err(Abort::Failed(error)) => Err(internal(error)),
        }
    }

    async fn find_and_bind(&self, claim: &WindowClaim<'_>) -> Result<Found, Abort> {
        let found = self.find_window(claim).await?;
        #[cfg(test)]
        if let Some(hook) = &self.before_lock {
            hook().await;
        }
        // Taken last, so the write runs under the lease of this moment, and only if the search
        // ran under it too.
        let lease = self.pool.capture_fence();
        if !lease.same_lease(&claim.searched_under) {
            return Err(Abort::Refused(Refusal::LeaseChanged));
        }
        let bind = self.pool.fenced_transaction(None, async |tx| {
            self.bind_window_locked(tx, claim, &found).await
        });
        lease.scope(bind).await?;
        Ok(found)
    }

    async fn find_window(&self, claim: &WindowClaim<'_>) -> Result<Found, Abort> {
        let owner = &claim.code.owner;
        let (session, terminals) = self
            .pool
            .transaction(None, async |tx| {
                let session = read_session(tx, owner.session).await?;
                let terminals = repository::list_reconcilable(tx, self.machine).await?;
                Ok::<_, Abort>((session, terminals))
            })
            .await?;
        let session = session
            .filter(|session| {
                owner_status(session.status.as_deref())
                    && session.session_type == "terminal"
                    && session.machine_id == self.machine
                    && session.external_id == owner.thread
            })
            .ok_or(Abort::Refused(Refusal::SessionChanged))?;
        let candidates = terminals
            .iter()
            .filter(|terminal| shown_by(terminal, claim.pane))
            .flat_map(|terminal| claim.windows.iter().map(move |window| (terminal, *window)))
            .filter_map(|(terminal, window)| {
                let proven = Proven {
                    pid: window.pid,
                    context: self.window_context(&session, terminal, window)?,
                    terminal: terminal.clone(),
                };
                Some((window, proven))
            })
            .collect();
        let (window, proven) =
            single_candidate(candidates).ok_or(Abort::Refused(Refusal::NoUniqueCandidate))?;
        let holder = other_holder(&proven.terminal, session.id);
        let mut holder_idle = false;
        if let Some(holder) = holder {
            let holder = self
                .pool
                .transaction(None, async |tx| read_session(tx, holder).await)
                .await?;
            if let Some(holder) = &holder
                && self.needs_idle_holder(claim, window, holder)?
            {
                holder_idle = claim.turn.turn_open(holder.id).await == Some(false);
                if !holder_idle {
                    return Err(Abort::Refused(Refusal::HolderBusy));
                }
            }
        }
        Ok(Found {
            session,
            window,
            proven,
            holder,
            holder_idle,
        })
    }

    /// The seat context of `window`, when it holds the foreground of `terminal`'s pane.
    fn window_context(
        &self,
        session: &SessionRow,
        terminal: &Terminal,
        window: Seat,
    ) -> Option<Map<String, Value>> {
        let probe = self.probe.as_ref();
        let mut seat = seat_session(session);
        // The thread's own record may name an earlier window, so only this one is asked about.
        seat.terminal_context = Map::from_iter([
            ("parent_pid".to_owned(), Value::from(window.pid)),
            (
                "parent_create_time".to_owned(),
                Value::from(window.create_time),
            ),
        ]);
        let Foreground::Owned { pid, .. } = inspect_foreground(probe, &seat.terminal_context)
        else {
            return None;
        };
        foreground_cli_check(probe, pid, &session.source).ok()?;
        eligible(terminal, &seat)
            .then(|| seat_context(probe, &seat, terminal, pid))
            .flatten()
    }

    /// Whether `holder` gives its pane up only while its transcript shows no open turn: in a
    /// turn, its own agent may have put the code on this screen. A holder that runs elsewhere
    /// or sent a hook since the code keeps the pane. This reads no transcript and no row, so
    /// it can run again under the row locks.
    fn needs_idle_holder(
        &self,
        claim: &WindowClaim<'_>,
        window: Seat,
        holder: &SessionRow,
    ) -> Result<bool, Abort> {
        if !owner_status(holder.status.as_deref()) {
            return Ok(false);
        }
        let recorded = holder
            .terminal_context
            .as_ref()
            .and_then(context_map)
            .and_then(|context| recorded_cli(&context));
        if let Some((pid, start)) = recorded
            && !(pid == window.pid && create_time_matches(window.create_time, start))
        {
            return self
                .process_gone(pid, start)
                .map(|()| false)
                .map_err(Abort::Refused);
        }
        if claim.codes.hook_since(holder.id, claim.code.made) {
            return Err(Abort::Refused(Refusal::HolderBusy));
        }
        Ok(true)
    }

    /// Finds everything the search proved again under the row locks and binds the pane. The
    /// code is spent last, so its lifetime bounds the whole write.
    async fn bind_window_locked(
        &self,
        tx: &Transaction<'_>,
        claim: &WindowClaim<'_>,
        found: &Found,
    ) -> Result<(), Abort> {
        let Found {
            session, proven, ..
        } = found;
        let ids: Vec<Uuid> = [session.id].into_iter().chain(found.holder).collect();
        let locked =
            session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::ForUpdate).await?;
        let own = locked
            .iter()
            .find(|row| row.id == session.id && unchanged(row, session))
            .ok_or(Abort::Refused(Refusal::SessionChanged))?;
        let terminal =
            session_binding::lock_open_panes(tx, proven.terminal.id, session.id, self.machine)
                .await?
                .filter(|terminal| {
                    eligible(terminal, &seat_session(own))
                        && shown_by(terminal, claim.pane)
                        && other_holder(terminal, session.id) == found.holder
                })
                .ok_or(Abort::Refused(Refusal::TerminalChanged))?;
        let rows = HookRows::new(&self.pool, &self.status, None, self.machine);
        for holder in locked.iter().filter(|row| row.id != session.id) {
            if self.needs_idle_holder(claim, found.window, holder)? && !found.holder_idle {
                return Err(Abort::Refused(Refusal::HolderBusy));
            }
            rows.replace_terminal_context_in(tx, holder.id, &without_window(holder))
                .await?;
        }
        self.check_competitors(tx, session, proven).await?;
        if self.window_context(own, &terminal, found.window).as_ref() != Some(&proven.context) {
            return Err(Abort::Refused(Refusal::PostLockProof));
        }
        let outcome = session_binding::bind_session(
            tx,
            terminal.id,
            session.id,
            session.project_id,
            found.holder,
        )
        .await?;
        if outcome == session_binding::BindOutcome::Refused {
            return Err(Abort::Refused(Refusal::TerminalChanged));
        }
        session_binding::release_other_open_panes(tx, terminal.id, session.id, self.machine)
            .await?;
        let mut context = without_window(own);
        context.extend(
            proven
                .context
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        rows.replace_terminal_context_in(tx, session.id, &context)
            .await?
            .ok_or(Abort::Refused(Refusal::SessionChanged))?;
        if !claim.codes.spend(claim.code) {
            return Err(Abort::Refused(Refusal::CodeEnded));
        }
        self.announce_cleared(tx, outcome);
        Ok(())
    }
}

async fn read_session(tx: &Transaction<'_>, id: Uuid) -> Result<Option<SessionRow>, Abort> {
    let mut rows = session_rows(tx, SessionSelector::SessionIds(&[id]), RowLock::None).await?;
    Ok(rows.pop())
}

/// Whether `terminal` is the row of the host's `pane`.
fn shown_by(terminal: &Terminal, pane: &HostPane) -> bool {
    let id = terminal
        .locator
        .as_ref()
        .and_then(|locator| locator.get("host_terminal_id"))
        .and_then(Value::as_str);
    id == Some(pane.host_terminal_id.as_str())
        && terminal.host_epoch.as_deref() == Some(pane.host_epoch.as_str())
}

fn other_holder(terminal: &Terminal, session: Uuid) -> Option<Uuid> {
    terminal.session_id.filter(|holder| *holder != session)
}

/// The row's terminal context without anything that names a window or its pane.
fn without_window(row: &SessionRow) -> Map<String, Value> {
    let mut context = row
        .terminal_context
        .as_ref()
        .and_then(context_map)
        .unwrap_or_default();
    clear_process_identity(&mut context);
    for key in SEAT_KEYS {
        context.remove(key);
    }
    context
}
