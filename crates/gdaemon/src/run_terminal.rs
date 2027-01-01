//! The production [`RunTerminal`]: one run's native terminal, reached through the gterm
//! host when the host answers at the row's own epoch, and through the recorded process
//! group when it does not, as `terminate`, `_terminate_stale`, `_await_group_exit` and
//! `_snapshot` in `src/gobby/terminals/native_runtime.py` reach it.
//!
//! Dormant: the unhealthy sweep's ports bind it over [`GtermRunHost`], and the sweep binds
//! only where the agents family runs Native.
//!
//! Each call re-reads the terminal's row. A bound attempt the row no longer holds is
//! `OtherAttempt`, with no host or process effect. The host answers only when its control
//! connection opens and its inventory's epoch equals the row's `host_epoch`; a silent or
//! stale host is never trusted, not even its kill acknowledgement.
//!
//! present: the host's listing of the slot, else the recorded group (a live group is never
//! reported absent). capture: the host's full snapshot, as `snapshot_full` takes it
//! (`native_runtime.py:482-483`), retrying the host's transient refusals
//! (`native_runtime.py:71-73`); a silent host has no capture. stop: the host's kill, then
//! the group's exit proven before the deadline; else SIGTERM to a proven group, and SIGKILL
//! only on a later call to a group this value already sent SIGTERM to, with the same
//! identity. A kill acknowledgement alone is never `Confirmed`, and `Cancelled` is never
//! answered.
//!
//! The group fallback never reaches the host's own group: the host's pid is refused as a
//! pgid, and with no host pid known no group is checked or signalled.
//!
//! Failure codes: `presence_unproven`, `capture_unavailable`, `stop_unproven` (no usable
//! identity, one that differs, the host's group, or no host pid), `stop_unproven_group`
//! (members remain but the leader has exited or cannot be read: named difference P1, where
//! Python signals by pgid). Logs name the run id and the code only, never a pgid, an
//! argument, the environment or captured text.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_agents::capture::{
    CapturedOutput, HOST_DEADLINE, Held, RunTerminal, StopOutcome, TerminalIncarnation,
};
use gobby_agents::effects::EffectFailure;
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::group::{
    GroupSignal, GroupState, GroupSystem, recorded_group_with, signal_recorded_group_with,
};
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::{ControlClient, ControlError, Inventory, Snapshot};
use gobby_terminals::repository::{self, RepositoryError, Terminal};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use uuid::Uuid;

use crate::session_terminals::{Birth, SlotIdentity};

mod gterm_host;
pub use gterm_host::GtermRunHost;

/// `snapshot_full`'s mode and line limit (`native_runtime.py:482-483`).
const SNAPSHOT_MODE: &str = "text";
pub(crate) const SNAPSHOT_MAX_LINES: usize = 10_000;
/// The byte limit `snapshot` sends when its caller names none (`host_client.py:693`).
pub(crate) const SNAPSHOT_MAX_BYTES: usize = 262_144;
/// `SNAPSHOT_CAPTURE_ATTEMPTS`, `SNAPSHOT_CAPTURE_RETRY_SECONDS` and
/// `_TRANSIENT_CAPTURE_ERRORS` (`native_runtime.py:71-73`).
const SNAPSHOT_ATTEMPTS: usize = 5;
const SNAPSHOT_RETRY: Duration = Duration::from_millis(50);
const TRANSIENT_CAPTURE: [&str; 2] = ["capture_busy", "capture_invalidated"];
/// Host refusals that mean the slot holds no terminal, so there is no output.
const GONE: [&str; 2] = ["not_found", "terminal_gone"];
/// `GROUP_EXIT_MARGIN_SECONDS` and `GROUP_EXIT_POLL_SECONDS` (`native_runtime.py:75-76`):
/// the host's kill grace leaves the margin of the deadline for its SIGKILL and reap.
const GROUP_EXIT_MARGIN: Duration = Duration::from_secs(2);
const GROUP_EXIT_POLL: Duration = Duration::from_millis(50);
/// The grace a kill asks for in place of none (`native_runtime.py:728`, `or 50`).
const ZERO_GRACE_MS: u64 = 50;

const PRESENCE_UNPROVEN: &str = "presence_unproven";
const CAPTURE_UNAVAILABLE: &str = "capture_unavailable";
const STOP_UNPROVEN: &str = "stop_unproven";
const STOP_UNPROVEN_GROUP: &str = "stop_unproven_group";

type StopResult = Result<Held<StopOutcome>, EffectFailure>;
/// A terminal attempt: its id and generation.
type AttemptKey = (Uuid, i32);

/// The gterm host as a run's terminal reaches it: one authenticated control connection a
/// call, so the listing and the effect reach the same host epoch.
pub trait RunHost: Send + Sync {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>>;
    /// The host's pid, as its supervisor last proved it (`HostInfo::pid`), or `None` when
    /// none is known. The host leads its own group (`gterminals/src/host.rs`, where the
    /// spawn sets `process_group(0)`; a launchd job leads its own session), so its pid is
    /// its pgid and a recorded group with that pgid is refused, never signalled. `None`
    /// fails closed: no group is checked or signalled.
    fn pid(&self) -> Option<u32>;
}

/// One authenticated control connection to the gterm host.
pub trait RunHostControl: Send {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>>;
    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        max_bytes: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>>;
    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>>;
}

impl<S> RunHostControl for ControlClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(ControlClient::list(self))
    }

    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        max_bytes: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(ControlClient::snapshot(
            self,
            host_terminal_id,
            mode,
            max_bytes,
            max_lines,
        ))
    }

    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(ControlClient::kill_reporting(
            self,
            host_terminal_id,
            grace_ms,
        ))
    }
}

/// Every run terminal of this daemon. The daemon builds one and every port shares it, so
/// the in-flight stops and the record of groups sent SIGTERM are process-wide. Neither is
/// persisted: after a restart a stop sends SIGTERM again.
pub struct RunTerminals {
    pool: Arc<Pool>,
    host: Arc<dyn RunHost>,
    groups: Arc<dyn GroupSystem>,
    /// The stop in flight for each attempt; its entry leaves when the stop settles.
    stops: Mutex<HashMap<AttemptKey, watch::Receiver<Option<StopResult>>>>,
    /// The group each attempt's last stop sent SIGTERM to, by pgid and leader birth. An
    /// entry leaves when its group is proven dead or a later stop of the attempt reads
    /// another identity; an attempt never stopped again keeps its entry, which is one small
    /// key a terminal attempt, gone at restart like `stops`.
    terms: Mutex<HashMap<AttemptKey, (i64, Birth)>>,
}

impl RunTerminals {
    pub fn new(pool: Arc<Pool>, host: Arc<dyn RunHost>, groups: Arc<dyn GroupSystem>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            host,
            groups,
            stops: Mutex::new(HashMap::new()),
            terms: Mutex::new(HashMap::new()),
        })
    }

    /// The terminal `terminal_id` of run `run_id`.
    pub fn terminal(self: &Arc<Self>, run_id: Uuid, terminal_id: Uuid) -> RunTerminalPort {
        RunTerminalPort {
            terminals: Arc::clone(self),
            run_id,
            terminal_id,
        }
    }

    /// Runs `stop` unless a stop for `key` is in flight, whose outcome is answered instead.
    async fn once(&self, key: AttemptKey, stop: impl Future<Output = StopResult>) -> StopResult {
        loop {
            let role = {
                let mut stops = lock(&self.stops);
                match stops.get(&key) {
                    Some(running) => Err(running.clone()),
                    None => {
                        let (settled, running) = watch::channel(None);
                        stops.insert(key, running.clone());
                        Ok((settled, running))
                    }
                }
            };
            match role {
                Ok((settled, running)) => {
                    let _entry = InFlight {
                        stops: &self.stops,
                        key,
                        running,
                    };
                    let outcome = stop.await;
                    // Until `_entry` drops, a caller arriving now waits on `running` and is
                    // answered this settled outcome; one arriving after starts its own stop.
                    settled.send_replace(Some(outcome.clone()));
                    return outcome;
                }
                // A stop dropped before it settled leaves the next caller to run its own.
                Err(mut running) => {
                    if let Ok(settled) = running.wait_for(Option::is_some).await
                        && let Some(outcome) = settled.clone()
                    {
                        return outcome;
                    }
                }
            }
        }
    }
}

/// An in-flight stop's entry, removed when its stop settles or is dropped.
struct InFlight<'a> {
    stops: &'a Mutex<HashMap<AttemptKey, watch::Receiver<Option<StopResult>>>>,
    key: AttemptKey,
    running: watch::Receiver<Option<StopResult>>,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut stops = lock(self.stops);
        if stops
            .get(&self.key)
            .is_some_and(|entry| entry.same_channel(&self.running))
        {
            stops.remove(&self.key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failure(code: &str) -> EffectFailure {
    EffectFailure {
        code: code.to_owned(),
        stage: None,
    }
}

/// What the row records of the terminal's slot and process group.
struct Record {
    generation: i32,
    /// The slot and process the host must list, when the row records all of them.
    slot: Option<SlotIdentity>,
    /// The recorded group: its pgid and its leader's birth.
    group: Option<(i64, Birth)>,
}

impl Record {
    fn of(row: &Terminal) -> Self {
        let slot = recorded_slot(row);
        Self {
            generation: row.attempt_generation,
            group: slot
                .as_ref()
                .map(|slot| (slot.pgid, slot.born))
                .or_else(|| recorded_group_identity(row)),
            slot,
        }
    }
}

pub(crate) fn recorded_group_identity(row: &Terminal) -> Option<(i64, Birth)> {
    let process = row.process.as_ref()?;
    let pgid = process.get("pgid")?.as_i64()?;
    let born = Birth::durable(process.get("start_time")?)?;
    Some((pgid, born))
}

pub(crate) fn recorded_slot(row: &Terminal) -> Option<SlotIdentity> {
    let (pgid, born) = recorded_group_identity(row)?;
    Some(SlotIdentity {
        epoch: row.host_epoch.clone()?,
        slot: row
            .locator
            .as_ref()?
            .get("host_terminal_id")?
            .as_str()?
            .to_owned(),
        terminal: row.id.to_string(),
        pgid,
        born,
    })
}

/// The row, read again for one call.
enum Read {
    Row(Record),
    OtherAttempt,
    Missing,
}

/// What the host said of the slot.
enum Listing {
    /// Exactly one committed entry is this slot and process; the connection stays open.
    Listed(Box<dyn RunHostControl>),
    /// A well-formed inventory at the row's epoch names neither the slot nor the terminal.
    Absent,
    /// The inventory cannot be read as proof either way.
    Unproven,
    /// The host did not answer at the row's epoch, or the row names no slot to look for.
    Silent,
}

/// The grace the host's kill gets: the deadline less the margin for its SIGKILL and reap.
fn grace_ms(deadline: Duration) -> u64 {
    let grace = deadline.saturating_sub(GROUP_EXIT_MARGIN).as_millis();
    match u64::try_from(grace).unwrap_or(u64::MAX) {
        0 => ZERO_GRACE_MS,
        grace => grace,
    }
}

/// The slot's text snapshot, asked for again while the host refuses it as transient. The
/// caller bounds the whole wait.
pub(crate) async fn settled_snapshot(
    control: &mut dyn RunHostControl,
    host_terminal_id: &str,
    max_bytes: usize,
    max_lines: usize,
) -> Result<Snapshot, ControlError> {
    settled_snapshot_in(
        control,
        host_terminal_id,
        SNAPSHOT_MODE,
        max_bytes,
        max_lines,
    )
    .await
}

/// [`settled_snapshot`] in the named host mode.
pub(crate) async fn settled_snapshot_in(
    control: &mut dyn RunHostControl,
    host_terminal_id: &str,
    mode: &str,
    max_bytes: usize,
    max_lines: usize,
) -> Result<Snapshot, ControlError> {
    let mut attempt = 1;
    loop {
        match control
            .snapshot(host_terminal_id, mode, max_bytes, max_lines)
            .await
        {
            Err(ControlError::Host { error, .. })
                if attempt < SNAPSHOT_ATTEMPTS && TRANSIENT_CAPTURE.contains(&error.as_str()) =>
            {
                attempt += 1;
                sleep(SNAPSHOT_RETRY).await;
            }
            reply => return reply,
        }
    }
}

/// Whether the host refused because the slot holds no terminal.
pub(crate) fn slot_is_gone(error: &ControlError) -> bool {
    matches!(error, ControlError::Host { error, .. } if GONE.contains(&error.as_str()))
}

fn captured(snapshot: Snapshot) -> CapturedOutput {
    CapturedOutput {
        text: snapshot.text,
        truncated: snapshot.truncated,
        dropped_bytes: snapshot.dropped_bytes,
        total_bytes: snapshot.total_bytes,
    }
}

/// One run's terminal, as [`RunTerminals::terminal`] names it.
pub struct RunTerminalPort {
    terminals: Arc<RunTerminals>,
    run_id: Uuid,
    terminal_id: Uuid,
}

impl RunTerminalPort {
    async fn read(
        &self,
        bound: Option<&TerminalIncarnation>,
        expected: Option<&Terminal>,
    ) -> Option<Read> {
        let id = self.terminal_id;
        let row = self
            .terminals
            .pool
            .transaction(None, async |tx| -> Result<_, RepositoryError> {
                repository::get(tx, id).await
            })
            .await
            .ok()?;
        Some(match row {
            None => Read::Missing,
            // The run names a terminal; only the terminal's own row says whose it is.
            Some(row) if row.agent_run_id != Some(self.run_id) => Read::OtherAttempt,
            Some(row)
                if bound
                    .is_some_and(|bound| bound.attempt_generation != row.attempt_generation) =>
            {
                Read::OtherAttempt
            }
            Some(row)
                if expected.is_some_and(|expected| {
                    expected.id != row.id
                        || expected.machine_id != row.machine_id
                        || expected.project_id != row.project_id
                        || expected.session_id != row.session_id
                        || expected.agent_run_id != row.agent_run_id
                        || expected.locator != row.locator
                        || expected.locator_key != row.locator_key
                        || expected.host_epoch != row.host_epoch
                }) =>
            {
                Read::OtherAttempt
            }
            Some(row) => Read::Row(Record::of(&row)),
        })
    }

    async fn listing(&self, slot: Option<&SlotIdentity>, end: Instant) -> Listing {
        let Some(slot) = slot else {
            return Listing::Silent;
        };
        let Ok(Ok(mut control)) = timeout_at(end, self.terminals.host.open()).await else {
            return Listing::Silent;
        };
        let Ok(Ok(inventory)) = timeout_at(end, control.list()).await else {
            return Listing::Silent;
        };
        if inventory.epoch != slot.epoch {
            Listing::Silent
        } else if slot.listed_by(&inventory) {
            Listing::Listed(control)
        } else if slot.proven_absent(&inventory) {
            Listing::Absent
        } else {
            Listing::Unproven
        }
    }

    fn group_state(&self, group: Option<(i64, Birth)>) -> GroupState {
        // The host leads its own group, so its pid is refused as a pgid; with no host pid
        // known, no group can be told apart from the host's.
        let (Some((pgid, born)), Some(host)) = (group, self.terminals.host.pid()) else {
            return GroupState::Unprovable;
        };
        recorded_group_with(
            &*self.terminals.groups,
            pgid,
            &|start| born.matches(&json!(start)),
            &[host],
        )
    }

    async fn present_now(
        &self,
        bound: Option<&TerminalIncarnation>,
    ) -> Result<Held<bool>, EffectFailure> {
        let record = match self.read(bound, None).await {
            Some(Read::Row(record)) => record,
            Some(Read::OtherAttempt) => return Ok(Held::OtherAttempt),
            Some(Read::Missing) | None => return Err(failure(PRESENCE_UNPROVEN)),
        };
        let end = Instant::now() + HOST_DEADLINE;
        let state = match self.listing(record.slot.as_ref(), end).await {
            Listing::Listed(_) => return Ok(Held::Attempt(true)),
            Listing::Unproven => return Err(failure(PRESENCE_UNPROVEN)),
            Listing::Absent | Listing::Silent => self.group_state(record.group),
        };
        match state {
            GroupState::Alive => Ok(Held::Attempt(true)),
            GroupState::Dead => Ok(Held::Attempt(false)),
            GroupState::Unprovable => Err(failure(PRESENCE_UNPROVEN)),
        }
    }

    async fn capture_now(
        &self,
        bound: Option<&TerminalIncarnation>,
        expected: Option<&Terminal>,
        max_lines: usize,
    ) -> Result<Held<Option<CapturedOutput>>, EffectFailure> {
        let record = match self.read(bound, expected).await {
            Some(Read::Row(record)) => record,
            Some(Read::OtherAttempt) => return Ok(Held::OtherAttempt),
            Some(Read::Missing) | None => return Err(failure(CAPTURE_UNAVAILABLE)),
        };
        let end = Instant::now() + HOST_DEADLINE;
        let mut control = match self.listing(record.slot.as_ref(), end).await {
            Listing::Listed(control) => control,
            Listing::Absent => return Ok(Held::Attempt(None)),
            Listing::Unproven | Listing::Silent => return Err(failure(CAPTURE_UNAVAILABLE)),
        };
        let Some(slot) = record.slot.as_ref() else {
            return Err(failure(CAPTURE_UNAVAILABLE));
        };
        let capture = settled_snapshot(
            control.as_mut(),
            &slot.slot,
            SNAPSHOT_MAX_BYTES,
            max_lines.min(SNAPSHOT_MAX_LINES),
        );
        match timeout_at(end, capture).await {
            Ok(Ok(snapshot)) => Ok(Held::Attempt(Some(captured(snapshot)))),
            Ok(Err(error)) if slot_is_gone(&error) => Ok(Held::Attempt(None)),
            Ok(Err(_)) | Err(_) => Err(failure(CAPTURE_UNAVAILABLE)),
        }
    }

    pub(crate) async fn capture_tail(
        &self,
        expected: &Terminal,
        max_lines: usize,
    ) -> Result<Held<Option<CapturedOutput>>, EffectFailure> {
        let bound = TerminalIncarnation::from(expected);
        self.capture_now(Some(&bound), Some(expected), max_lines)
            .await
    }

    async fn stop_now(
        &self,
        bound: Option<&TerminalIncarnation>,
        deadline: Duration,
    ) -> StopResult {
        let end = Instant::now() + deadline;
        let record = match self.read(bound, None).await {
            Some(Read::Row(record)) => record,
            Some(Read::OtherAttempt) => return Ok(Held::OtherAttempt),
            Some(Read::Missing) | None => return Err(failure(STOP_UNPROVEN)),
        };
        let key = (self.terminal_id, record.generation);
        self.terminals
            .once(key, self.stop_record(record, key, deadline, end))
            .await
    }

    async fn stop_record(
        &self,
        record: Record,
        key: AttemptKey,
        deadline: Duration,
        end: Instant,
    ) -> StopResult {
        match self.listing(record.slot.as_ref(), end).await {
            Listing::Listed(control) => {
                Ok(self.stop_by_host(control, &record, deadline, end).await)
            }
            Listing::Unproven => Err(failure(STOP_UNPROVEN)),
            Listing::Absent | Listing::Silent => self.stop_by_group(record.group, key, end).await,
        }
    }

    /// The host's kill, then the slot gone from its inventory and the group proven dead.
    async fn stop_by_host(
        &self,
        mut control: Box<dyn RunHostControl>,
        record: &Record,
        deadline: Duration,
        end: Instant,
    ) -> Held<StopOutcome> {
        let Some(slot) = record.slot.as_ref() else {
            return Held::Attempt(StopOutcome::Uncertain);
        };
        // The answer proves nothing: the inventory and the group decide.
        let _ = timeout_at(end, control.kill_reporting(&slot.slot, grace_ms(deadline))).await;
        let proven = wait_for_host_absence(control.as_mut(), slot, end, || {
            self.group_state(record.group) == GroupState::Dead
        })
        .await;
        if proven {
            Held::Attempt(StopOutcome::Confirmed)
        } else {
            Held::Attempt(StopOutcome::Uncertain)
        }
    }

    /// SIGTERM to a proven group, or SIGKILL to one this value already sent SIGTERM to,
    /// then the group proven dead.
    async fn stop_by_group(
        &self,
        group: Option<(i64, Birth)>,
        key: AttemptKey,
        end: Instant,
    ) -> StopResult {
        let (Some((pgid, born)), Some(host)) = (group, self.terminals.host.pid()) else {
            return Err(failure(STOP_UNPROVEN));
        };
        let force = {
            let mut terms = lock(&self.terminals.terms);
            match terms.get(&key) {
                Some(sent) if *sent == (pgid, born) => true,
                Some(_) => {
                    terms.remove(&key);
                    false
                }
                None => false,
            }
        };
        let signalled = signal_recorded_group_with(
            &*self.terminals.groups,
            pgid,
            &|start| born.matches(&json!(start)),
            &[host],
            force,
        );
        match signalled {
            GroupSignal::Dead => {
                lock(&self.terminals.terms).remove(&key);
                return Ok(Held::Attempt(StopOutcome::Confirmed));
            }
            GroupSignal::Denied => return Ok(Held::Attempt(StopOutcome::Uncertain)),
            GroupSignal::LeaderGone => return Err(failure(STOP_UNPROVEN_GROUP)),
            GroupSignal::NotProven => return Err(failure(STOP_UNPROVEN)),
            GroupSignal::Sent => {
                if !force {
                    lock(&self.terminals.terms).insert(key, (pgid, born));
                }
            }
        }
        loop {
            if self.group_state(Some((pgid, born))) == GroupState::Dead {
                lock(&self.terminals.terms).remove(&key);
                return Ok(Held::Attempt(StopOutcome::Confirmed));
            }
            if !wait_poll(end).await {
                return Ok(Held::Attempt(StopOutcome::Uncertain));
            }
        }
    }

    /// Logs a failure by run id and delivery stage.
    fn logged<T>(&self, result: Result<T, EffectFailure>) -> Result<T, EffectFailure> {
        if let Err(failed) = &result {
            tracing::warn!(run_id = %self.run_id, stage = ?failed.stage, "run terminal effect not proven");
        }
        result
    }
}

/// Confirms that both the recorded process group and the in-epoch slot are gone.
pub(crate) async fn wait_for_host_absence(
    control: &mut dyn RunHostControl,
    slot: &SlotIdentity,
    end: Instant,
    group_dead: impl Fn() -> bool,
) -> bool {
    loop {
        if group_dead()
            && matches!(
                timeout_at(end, control.list()).await,
                Ok(Ok(inventory)) if slot.proven_absent(&inventory)
            )
        {
            return true;
        }
        if !wait_poll(end).await {
            return false;
        }
    }
}

/// Waits one poll, cut short at `end`; false once `end` has passed.
async fn wait_poll(end: Instant) -> bool {
    let now = Instant::now();
    if now >= end {
        return false;
    }
    sleep_until((now + GROUP_EXIT_POLL).min(end)).await;
    true
}

impl RunTerminal for RunTerminalPort {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move { self.logged(self.present_now(bound).await) })
    }

    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(
            async move { self.logged(self.capture_now(bound, None, SNAPSHOT_MAX_LINES).await) },
        )
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move { self.logged(self.stop_now(bound, deadline).await) })
    }
}

#[cfg(test)]
mod tests;
