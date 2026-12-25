//! The seat of a thread on a shared Codex host, decided from the hub and the kernel.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::seat_search::{Seat, SeatOwner};
use gobby_sessions::hook_rows::HookRows;
use gobby_terminals::native_seat::SeatProbe;
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use uuid::Uuid;

use super::seat_processes::{ClearRollout, ClearScan, live_thread_processes};
use super::{HubClearSeat, StartLane};
use crate::codex_thread_seat::{
    CodexProcess, LastBound, PaneBinding, SeatHook, ThreadSeat, ThreadSeatFacts, ThreadSeatRequest,
    is_running, resolve,
};
use crate::hook_clear_seat::{ClearSeatOutcome, ClearSeatRequest, ClearSeatWitness};
use crate::hook_seat_owners::HubSeatOwners;
use crate::hook_startup_registration::HookStartupRegistration;
use crate::native_seat_repair::SystemProbe;

/// A pane record that cannot be read. It refuses the seat.
const UNREAD: DispatchError = DispatchError::SeamUnavailable;

/// One claimed hook of a thread on the shared host `host_pid`.
pub(in crate::front_door::hook_execution) struct ThreadHook<'a> {
    pub thread_id: &'a str,
    pub kind: SeatHook,
    pub host_pid: u32,
    pub clear: Option<ClearRollout<'a>>,
    pub scan: &'a ClearScan,
}

struct LiveSeatFacts<'a> {
    lane: &'a StartLane,
    rows: &'a HookRows<'a>,
    /// The thread's own row, or nil when it has none.
    own_row: Uuid,
    clear: Option<ClearRollout<'a>>,
    scan: &'a ClearScan,
}

impl ThreadSeatFacts for LiveSeatFacts<'_> {
    fn is_live(&self, seat: Seat) -> bool {
        is_running(seat)
    }

    fn processes(&self) -> BoxFut<'_, Option<Vec<CodexProcess>>> {
        Box::pin(live_thread_processes())
    }

    fn other_owner<'a>(
        &'a self,
        _thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        Box::pin(async move {
            HubSeatOwners::new(&self.lane.pool, self.lane.hub)
                .other_owner(self.own_row, seat.pid, seat.create_time)
                .await
        })
    }

    fn pane_binding<'a>(
        &'a self,
        _thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PaneBinding>, DispatchError>> {
        Box::pin(async move {
            // A TUI starts in the pane its environment names. One without the name is outside
            // every pane.
            let pane = match SystemProbe.environment_value(seat.pid, "GOBBY_TERMINAL_ID") {
                Ok(None) => return Ok(None),
                Ok(Some(pane)) => Uuid::parse_str(&pane).map_err(|_| UNREAD)?,
                Err(_) => return Err(UNREAD),
            };
            let client = self.lane.pool.get().await.map_err(|_| UNREAD)?;
            let row = client
                .query_opt(
                    "SELECT last_bound_session_id,
                            EXTRACT(EPOCH FROM created_at)::float8,
                            EXTRACT(EPOCH FROM updated_at)::float8
                     FROM terminals WHERE id = $1 AND machine_id = $2",
                    &[&pane, &self.lane.hub],
                )
                .await
                .map_err(|_| UNREAD)?
                .ok_or(UNREAD)?;
            let last: Option<Uuid> = row.try_get(0).map_err(|_| UNREAD)?;
            Ok(Some(PaneBinding {
                last: match last {
                    None => LastBound::Nobody,
                    Some(last) if last == self.own_row => LastBound::ThisThread,
                    Some(_) => LastBound::Another,
                },
                created: row.try_get(1).map_err(|_| UNREAD)?,
                changed: row.try_get(2).map_err(|_| UNREAD)?,
            }))
        })
    }

    fn proves_clear<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let Some(clear) = &self.clear else {
                return Ok(false);
            };
            let Some(capture) = self.scan.capture(clear.cwd).await else {
                return Ok(false);
            };
            let folders = self.lane.folders();
            let marks = HookStartupRegistration::new(&self.lane.pool, self.rows);
            let outcome = HubClearSeat::new(&self.lane.pool, self.lane.hub, folders.roots().into())
                .resolve(
                    ClearSeatRequest {
                        scope: EpochScope::Local,
                        machine_id: self.lane.hub,
                        source: SessionSource::Codex,
                        thread_id,
                        rollout_path: Some(clear.path),
                        cwd: Some(&capture.cwd),
                        witness: Some(ClearSeatWitness::SharedHost(seat)),
                        reported_predecessor: None,
                    },
                    &marks,
                    &capture.processes(),
                )
                .await?;
            Ok(matches!(outcome, ClearSeatOutcome::Verified { .. }))
        })
    }
}

impl StartLane {
    /// The TUI the hook's thread belongs to. A fact that cannot be read proves none.
    pub(in crate::front_door::hook_execution) async fn thread_seat(
        &self,
        rows: &HookRows<'_>,
        hook: ThreadHook<'_>,
    ) -> ThreadSeat {
        self.decide_thread_seat(rows, hook)
            .await
            .unwrap_or_else(|reason| {
                tracing::warn!(%reason, "The seat of a shared Codex host's thread cannot be read");
                ThreadSeat::Unproven
            })
    }

    async fn decide_thread_seat(
        &self,
        rows: &HookRows<'_>,
        hook: ThreadHook<'_>,
    ) -> Result<ThreadSeat, DispatchError> {
        let source = SessionSource::Codex.as_str();
        let own = rows
            .find_by_external_id_any_project(hook.thread_id, source, Some("terminal"), self.hub)
            .await
            .map_err(|_| DispatchError::SeamUnavailable)?
            .filter(|row| row.machine_id == self.hub);
        let recorded = own
            .as_ref()
            .and_then(|row| recorded_seat(row.terminal_context.as_ref()?));
        let facts = LiveSeatFacts {
            lane: self,
            rows,
            own_row: own.map_or(Uuid::nil(), |row| row.id),
            clear: hook.clear,
            scan: hook.scan,
        };
        let request = ThreadSeatRequest {
            thread_id: hook.thread_id,
            hook: hook.kind,
            host_pid: hook.host_pid,
            recorded,
        };
        resolve(request, &facts).await
    }
}

/// The TUI a row records, by a pid and a birth that are both readable.
fn recorded_seat(context: &Value) -> Option<Seat> {
    let pid = context.get("parent_pid")?;
    let birth = context.get("parent_create_time")?;
    Some(Seat {
        pid: match pid.as_str() {
            Some(text) => text.trim().parse().ok()?,
            None => u32::try_from(pid.as_u64()?).ok()?,
        },
        create_time: match birth.as_str() {
            Some(text) => text.trim().parse().ok()?,
            None => birth.as_f64()?,
        },
    })
    .filter(|seat| seat.pid != 0 && seat.create_time.is_finite())
}
