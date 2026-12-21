//! RED 5151 rows for the shared-worker claim, one per branch of
//! session_claimant.py:411-516. Each row asserts the decision and the exact registry writes.

use std::{collections::VecDeque, sync::Mutex};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::SessionSource;
use serde_json::json;

use super::{
    SharedHostDecision, SharedHostInput, SharedHostPorts, ThreadHostRegistry, WorkerHost,
    decide_shared_host,
};
use crate::pipeline::DispatchError;
use crate::sessions::cli_claim::{
    ClaimRefusal, CliClaimStore, ProcessLiveness, StartupPin, TerminalOwner,
};
use crate::sessions::coordinator::StartupKey;
use crate::sessions::test_support::{EXTERNAL, HUB, ready};

const WORKER: WorkerHost = WorkerHost {
    pid: 5100,
    create_time: 1000.25,
};
const OTHER_WORKER: WorkerHost = WorkerHost {
    pid: 5200,
    create_time: 2000.5,
};
const SEAT: StartupPin = StartupPin {
    cli_pid: 5300,
    cli_create_time: 3000.75,
};

fn key(source: SessionSource) -> StartupKey<'static> {
    StartupKey {
        machine_id: HUB,
        source,
        external_id: EXTERNAL,
    }
}

fn seat_row() -> TerminalOwner {
    TerminalOwner {
        session_id: "40000000-0000-4000-8000-000000000010".into(),
        owner_pid: Some(SEAT.cli_pid),
        owner_create_time: Some(json!(SEAT.cli_create_time)),
    }
}

/// Scripted startup pins and live rows. Each read takes the next scripted answer, and the
/// last one repeats, so a row can script what the recheck after the write sees.
#[derive(Default)]
struct Store {
    pins: Mutex<VecDeque<Option<StartupPin>>>,
    rows: Mutex<VecDeque<Option<TerminalOwner>>>,
}

impl Store {
    fn new(
        pins: impl IntoIterator<Item = Option<StartupPin>>,
        rows: impl IntoIterator<Item = Option<TerminalOwner>>,
    ) -> Self {
        Self {
            pins: Mutex::new(pins.into_iter().collect()),
            rows: Mutex::new(rows.into_iter().collect()),
        }
    }
}

fn next<T: Clone>(queue: &Mutex<VecDeque<Option<T>>>) -> Option<T> {
    let mut queue = queue.lock().expect("scripted reads");
    if queue.len() > 1 {
        queue.pop_front().flatten()
    } else {
        queue.front().cloned().flatten()
    }
}

impl CliClaimStore for Store {
    fn live_terminal<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        let row = next(&self.rows);
        Box::pin(async move { Ok(row) })
    }

    fn startup_pin<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        let pin = next(&self.pins);
        Box::pin(async move { Ok(pin) })
    }

    fn own_expired_terminal<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        panic!("the shared-worker claim never revives a row")
    }

    fn take_over<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _row: &'a TerminalOwner,
        _cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        panic!("the shared-worker claim never takes a row over")
    }
}

/// Processes proven gone, by pid and the exact start time the decision passes. A process is
/// judged by both, so a row passes only if the decision hands over the recorded start time.
struct Liveness(&'static [(u32, f64)]);

impl ProcessLiveness for Liveness {
    fn is_dead(&self, pid: u32, create_time: Option<f64>) -> bool {
        self.0
            .iter()
            .any(|&(dead, time)| dead == pid && create_time == Some(time))
    }
}

const DEAD_SEAT: &[(u32, f64)] = &[(SEAT.cli_pid, SEAT.cli_create_time)];
const DEAD_OTHER: &[(u32, f64)] = &[(OTHER_WORKER.pid, OTHER_WORKER.create_time)];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Write {
    Register(WorkerHost, Option<WorkerHost>),
    Refresh(WorkerHost),
    Unregister(WorkerHost),
}

/// A registry holding `stored`, whose register and refresh answer as scripted.
struct Registry {
    stored: Option<WorkerHost>,
    wins: bool,
    writes: Mutex<Vec<Write>>,
}

impl Registry {
    fn holding(stored: Option<WorkerHost>) -> Self {
        Self {
            stored,
            wins: true,
            writes: Mutex::default(),
        }
    }

    fn losing(stored: Option<WorkerHost>) -> Self {
        Self {
            wins: false,
            ..Self::holding(stored)
        }
    }

    fn writes(&self) -> Vec<Write> {
        self.writes.lock().expect("registry writes").clone()
    }

    fn log(&self, write: Write) {
        self.writes.lock().expect("registry writes").push(write);
    }
}

impl ThreadHostRegistry for Registry {
    fn thread_host<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<WorkerHost>, DispatchError>> {
        Box::pin(async move { Ok(self.stored) })
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        host: WorkerHost,
        displaced: Option<WorkerHost>,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        self.log(Write::Register(host, displaced));
        Box::pin(async move { Ok(self.wins) })
    }

    fn refresh<'a>(
        &'a self,
        _key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        self.log(Write::Refresh(host));
        Box::pin(async move { Ok(self.wins) })
    }

    fn unregister<'a>(
        &'a self,
        _key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.log(Write::Unregister(host));
        Box::pin(async move { Ok(()) })
    }
}

fn decide(
    source: SessionSource,
    start: bool,
    host: Option<WorkerHost>,
    store: &Store,
    dead: &'static [(u32, f64)],
    registry: &Registry,
) -> SharedHostDecision {
    let liveness = Liveness(dead);
    ready(decide_shared_host(
        SharedHostInput {
            key: key(source),
            start,
            host,
        },
        SharedHostPorts {
            store,
            liveness: &liveness,
            registry,
        },
    ))
    .expect("the fixture ports never fail")
}

fn quiet() -> Store {
    Store::new([None], [None])
}

const MISMATCH: SharedHostDecision = SharedHostDecision::Refused(ClaimRefusal::ClaimantMismatch);
const UNVERIFIED: SharedHostDecision =
    SharedHostDecision::Refused(ClaimRefusal::ClaimantUnverified);

/// :436-437. Only a Codex thread has a shared worker, and a peer with no start time names
/// no process.
#[test]
fn a_non_codex_source_or_an_unnamed_worker_is_unverified() {
    for (source, host) in [
        (SessionSource::Claude, Some(WORKER)),
        (SessionSource::Codex, None),
    ] {
        let registry = Registry::holding(None);
        assert_eq!(
            decide(source, true, host, &quiet(), &[], &registry),
            UNVERIFIED
        );
        assert_eq!(registry.writes(), []);
    }
}

/// :439-442. A live CLI's pin refuses the worker's child before any registry write. A dead
/// pin does not.
#[test]
fn a_live_cli_pin_refuses_the_worker_and_a_dead_one_does_not() {
    let registry = Registry::holding(None);
    let pinned = Store::new([Some(SEAT)], [None]);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &pinned,
            &[],
            &registry
        ),
        MISMATCH
    );
    assert_eq!(registry.writes(), []);

    let registry = Registry::holding(None);
    let dead_pin = Store::new([Some(SEAT)], [None]);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &dead_pin,
            DEAD_SEAT,
            &registry
        ),
        SharedHostDecision::Registered(WORKER)
    );
    assert_eq!(registry.writes(), [Write::Register(WORKER, None)]);
}

/// :472-473, :497-516. A start on a thread with no host and no live row registers it.
#[test]
fn a_start_on_an_unregistered_thread_registers_its_worker() {
    let registry = Registry::holding(None);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        SharedHostDecision::Registered(WORKER)
    );
    assert_eq!(registry.writes(), [Write::Register(WORKER, None)]);
}

/// :455-462. A live row the thread was never registered for refuses the worker's child, for
/// a start and any other hook alike, with no write.
#[test]
fn a_live_row_never_registered_to_a_worker_is_refused() {
    for start in [true, false] {
        let registry = Registry::holding(None);
        let seated = Store::new([None], [Some(seat_row())]);
        assert_eq!(
            decide(
                SessionSource::Codex,
                start,
                Some(WORKER),
                &seated,
                &[],
                &registry
            ),
            MISMATCH,
            "start {start}"
        );
        assert_eq!(registry.writes(), [], "start {start}");
    }
}

/// :463-470. Another live host keeps the thread: any hook is refused with no write.
#[test]
fn another_live_worker_keeps_the_thread() {
    for start in [true, false] {
        let registry = Registry::holding(Some(OTHER_WORKER));
        assert_eq!(
            decide(
                SessionSource::Codex,
                start,
                Some(WORKER),
                &quiet(),
                &[],
                &registry
            ),
            MISMATCH,
            "start {start}"
        );
        assert_eq!(registry.writes(), [], "start {start}");
    }
}

/// :470, :497-498. Only a start displaces a host proven dead, and its write names the host
/// it displaces.
#[test]
fn a_start_displaces_a_dead_worker() {
    let registry = Registry::holding(Some(OTHER_WORKER));
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &quiet(),
            DEAD_OTHER,
            &registry
        ),
        SharedHostDecision::Registered(WORKER)
    );
    assert_eq!(
        registry.writes(),
        [Write::Register(WORKER, Some(OTHER_WORKER))]
    );
}

/// :470-471 (T5, Python parity). A hook other than a start against a dead host runs with
/// the host: no registry write, no refresh of the dead host's entry, and no settlement.
#[test]
fn a_non_start_against_a_dead_worker_runs_without_a_write() {
    let registry = Registry::holding(Some(OTHER_WORKER));
    assert_eq!(
        decide(
            SessionSource::Codex,
            false,
            Some(WORKER),
            &quiet(),
            DEAD_OTHER,
            &registry
        ),
        SharedHostDecision::Host(WORKER)
    );
    assert_eq!(registry.writes(), []);
}

/// :446-454, :499-500. The registered worker is matched at the stored start time's
/// precision. Its start refreshes the stored entry and does not register again, and any
/// other hook of its writes nothing.
#[test]
fn the_registered_worker_refreshes_its_own_entry_on_a_start() {
    let stored = WorkerHost {
        create_time: WORKER.create_time + 0.4,
        ..WORKER
    };
    let registry = Registry::holding(Some(stored));
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        SharedHostDecision::Registered(stored)
    );
    assert_eq!(registry.writes(), [Write::Refresh(stored)]);

    let registry = Registry::holding(Some(stored));
    assert_eq!(
        decide(
            SessionSource::Codex,
            false,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        SharedHostDecision::Host(stored)
    );
    assert_eq!(registry.writes(), []);
}

/// :499-505. A register that loses its compare-and-swap, or a refresh whose entry was
/// dropped meanwhile, is refused.
#[test]
fn a_lost_register_or_refresh_is_refused() {
    let registry = Registry::losing(None);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        MISMATCH
    );
    assert_eq!(registry.writes(), [Write::Register(WORKER, None)]);

    let registry = Registry::losing(Some(WORKER));
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        MISMATCH
    );
    assert_eq!(registry.writes(), [Write::Refresh(WORKER)]);
}

/// :506-515. A CLI that pinned the thread between the checks and the write takes it: the
/// registration is withdrawn and the start refused.
#[test]
fn a_pin_that_lands_during_the_write_withdraws_the_registration() {
    let registry = Registry::holding(None);
    let raced = Store::new([None, Some(SEAT)], [None]);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &raced,
            &[],
            &registry
        ),
        MISMATCH
    );
    assert_eq!(
        registry.writes(),
        [Write::Register(WORKER, None), Write::Unregister(WORKER)]
    );
}

/// :509-515. A seat's row that appears during the write on a new thread withdraws the
/// registration. On a thread the worker already held, a live row does not.
#[test]
fn a_row_that_lands_during_the_write_withdraws_only_a_new_registration() {
    let registry = Registry::holding(None);
    let raced = Store::new([None], [None, Some(seat_row())]);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &raced,
            &[],
            &registry
        ),
        MISMATCH
    );
    assert_eq!(
        registry.writes(),
        [Write::Register(WORKER, None), Write::Unregister(WORKER)]
    );

    let registry = Registry::holding(Some(WORKER));
    let seated = Store::new([None], [Some(seat_row())]);
    assert_eq!(
        decide(
            SessionSource::Codex,
            true,
            Some(WORKER),
            &seated,
            &[],
            &registry
        ),
        SharedHostDecision::Registered(WORKER)
    );
    assert_eq!(registry.writes(), [Write::Refresh(WORKER)]);
}

/// :471. A hook other than a start, on a thread with no host and no live row, runs with
/// its worker and registers nothing.
#[test]
fn a_non_start_on_an_unregistered_thread_writes_nothing() {
    let registry = Registry::holding(None);
    assert_eq!(
        decide(
            SessionSource::Codex,
            false,
            Some(WORKER),
            &quiet(),
            &[],
            &registry
        ),
        SharedHostDecision::Host(WORKER)
    );
    assert_eq!(registry.writes(), []);
}
