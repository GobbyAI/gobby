//! Compaction routes that overlap on one manager: no scan holds another route back, and a hold
//! that arrives during a scan survives it.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::sync::oneshot;

use super::super::ready;
use super::{event, scan};
use crate::pipeline::{
    DispatchError,
    compaction::{
        BoundaryQuery, BoundaryScan, CompactionOwnership, CompactionReader, CompactionRoute,
    },
};

type Answer = Option<BoundaryScan>;

/// A reader whose scans answer, in the order they start, only once the row sends each answer.
#[derive(Default)]
struct GatedReader {
    answers: Mutex<VecDeque<oneshot::Receiver<Answer>>>,
    queries: Mutex<Vec<BoundaryQuery>>,
}

impl GatedReader {
    /// The sender that answers the next scan not yet given one.
    fn gate(&self) -> oneshot::Sender<Answer> {
        let (sender, answer) = oneshot::channel();
        self.answers.lock().unwrap().push_back(answer);
        sender
    }

    /// The next scan answers `answer` at once.
    fn answers(&self, answer: Answer) {
        self.gate().send(answer).expect("the reader holds the gate");
    }

    fn queries(&self) -> Vec<BoundaryQuery> {
        self.queries.lock().unwrap().clone()
    }
}

impl CompactionReader for GatedReader {
    fn scan<'a>(
        &'a self,
        _event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        self.queries.lock().unwrap().push(query);
        let answer = self.answers.lock().unwrap().pop_front();
        Box::pin(async move {
            Ok(answer
                .expect("unexpected read")
                .await
                .expect("the row answers the scan"))
        })
    }
}

fn pending<T>(future: &mut BoxFut<'_, T>) -> bool {
    matches!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    )
}

fn held() -> Result<CompactionRoute, DispatchError> {
    Ok(CompactionRoute {
        held: true,
        replays: vec![],
    })
}

#[test]
fn a_session_routes_while_another_session_scans() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    let slow = reader.gate();
    let mut first = event(HookEventType::SessionStart, "slow");
    let mut scanning = manager.route(&mut first, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the first session's scan is open");

    reader.answers(scan("other", false));
    let mut other = event(HookEventType::SessionStart, "other");
    other.session_id = "other".into();
    assert_eq!(
        ready(manager.route(&mut other, EpochScope::Local, clock, &reader)),
        held()
    );

    slow.send(scan("old", false)).expect("the scan still waits");
    assert_eq!(ready(scanning), held());
}

#[test]
fn a_hold_taken_during_a_settling_scan_stays_held() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    reader.answers(scan("old", false));
    let mut older = event(HookEventType::SessionStart, "older");
    assert_eq!(
        ready(manager.route(&mut older, EpochScope::Local, clock, &reader)),
        held()
    );

    let boundary = reader.gate();
    let mut settling = event(HookEventType::BeforeAgent, "settling");
    let mut scanning = manager.route(&mut settling, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the settling scan is open");
    let mut newer = event(HookEventType::SessionStart, "newer");
    let later = clock + Duration::seconds(1);
    assert_eq!(
        ready(manager.route(&mut newer, EpochScope::Local, later, &reader)),
        held()
    );

    boundary
        .send(scan("first", true))
        .expect("the scan still waits");
    assert_eq!(ready(scanning), Ok(CompactionRoute::default()));
    assert_eq!(settling.metadata["_compaction_hold_open"], json!(true));

    reader.answers(scan("second", true));
    let mut next = event(HookEventType::BeforeAgent, "next");
    let route = ready(manager.route(&mut next, EpochScope::Local, later, &reader))
        .expect("the newer hold settles");
    let replayed: Vec<_> = route
        .replays
        .iter()
        .map(|event| event.data["trigger"].clone())
        .collect();
    assert_eq!(replayed, [json!("newer")]);
    let since_old = BoundaryQuery::After(Some("old".into()));
    assert_eq!(
        reader.queries(),
        [BoundaryQuery::Newest, since_old.clone(), since_old]
    );
}

#[test]
fn a_hold_received_at_the_settling_holds_own_instant_stays_held() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    reader.answers(scan("old", false));
    let mut older = event(HookEventType::SessionStart, "older");
    assert_eq!(
        ready(manager.route(&mut older, EpochScope::Local, clock, &reader)),
        held()
    );

    let boundary = reader.gate();
    let mut settling = event(HookEventType::BeforeAgent, "settling");
    let mut scanning = manager.route(&mut settling, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the settling scan is open");
    let mut newer = event(HookEventType::SessionStart, "newer");
    assert_eq!(
        ready(manager.route(&mut newer, EpochScope::Local, clock, &reader)),
        held()
    );

    boundary
        .send(scan("first", true))
        .expect("the scan still waits");
    assert_eq!(ready(scanning), Ok(CompactionRoute::default()));
    assert_eq!(settling.metadata["_compaction_hold_open"], json!(true));
}

#[test]
fn first_holds_that_race_on_the_baseline_both_survive() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    let slow = reader.gate();
    let mut pre = event(HookEventType::PreCompact, "auto");
    let mut scanning = manager.route(&mut pre, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the first baseline scan is open");

    reader.answers(scan("old", false));
    let mut post = event(HookEventType::PostCompact, "auto");
    assert_eq!(
        ready(manager.route(&mut post, EpochScope::Local, clock, &reader)),
        held()
    );
    slow.send(scan("old", false)).expect("the scan still waits");
    assert_eq!(ready(scanning), held());

    reader.answers(scan("new", true));
    let mut settling = event(HookEventType::BeforeAgent, "settling");
    let route = ready(manager.route(&mut settling, EpochScope::Local, clock, &reader))
        .expect("both holds settle");
    let kinds: Vec<_> = route.replays.iter().map(|event| event.event_type).collect();
    assert_eq!(
        kinds,
        [HookEventType::PreCompact, HookEventType::PostCompact]
    );
}

/// The earliest hook's baseline stays, as if its scan had held the others back: a later scan
/// can already see the boundary the session has yet to settle.
#[test]
fn a_slow_first_baseline_outranks_a_later_scan_of_the_new_boundary() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    let slow = reader.gate();
    let mut pre = event(HookEventType::PreCompact, "auto");
    let mut scanning = manager.route(&mut pre, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the first baseline scan is open");

    reader.answers(scan("new", false));
    let mut post = event(HookEventType::PostCompact, "auto");
    let later = clock + Duration::seconds(1);
    assert_eq!(
        ready(manager.route(&mut post, EpochScope::Local, later, &reader)),
        held()
    );
    slow.send(scan("old", false)).expect("the scan still waits");
    assert_eq!(ready(scanning), held());

    reader.answers(scan("new", true));
    let mut settling = event(HookEventType::BeforeAgent, "settling");
    let route = ready(manager.route(&mut settling, EpochScope::Local, later, &reader))
        .expect("both holds settle");
    assert_eq!(
        reader.queries(),
        [
            BoundaryQuery::Newest,
            BoundaryQuery::Newest,
            BoundaryQuery::After(Some("old".into()))
        ],
        "the settle looks past the first hook's baseline"
    );
    let kinds: Vec<_> = route.replays.iter().map(|event| event.event_type).collect();
    assert_eq!(
        kinds,
        [HookEventType::PreCompact, HookEventType::PostCompact]
    );
}

#[test]
fn a_late_first_hold_never_shortens_a_newer_holds_grace() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    let slow = reader.gate();
    let mut pre = event(HookEventType::PreCompact, "auto");
    let mut scanning = manager.route(&mut pre, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the first baseline scan is open");

    reader.answers(scan("old", false));
    let mut post = event(HookEventType::PostCompact, "auto");
    let newer = clock + Duration::seconds(60);
    assert_eq!(
        ready(manager.route(&mut post, EpochScope::Local, newer, &reader)),
        held()
    );
    slow.send(scan("old", false)).expect("the scan still waits");
    assert_eq!(ready(scanning), held());

    // Past the older hold's 120 seconds and inside the newer one's.
    reader.answers(scan("old", false));
    let mut waiting = event(HookEventType::BeforeAgent, "waiting");
    let within = clock + Duration::seconds(130);
    assert_eq!(
        ready(manager.route(&mut waiting, EpochScope::Local, within, &reader)),
        Ok(CompactionRoute::default())
    );
    assert_eq!(
        waiting.metadata.get("_compaction_hold_open"),
        Some(&json!(true))
    );
}

/// A manual PreCompact skips the automatic one held before the next settle, never the one a
/// settle under way already owns.
#[test]
fn a_manual_pre_compact_during_a_settling_scan_counts_for_the_next_settle() {
    let manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = GatedReader::default();
    reader.answers(scan("old", false));
    let mut older = event(HookEventType::PreCompact, "auto");
    assert_eq!(
        ready(manager.route(&mut older, EpochScope::Local, clock, &reader)),
        held()
    );

    let boundary = reader.gate();
    let mut settling = event(HookEventType::BeforeAgent, "settling");
    let mut scanning = manager.route(&mut settling, EpochScope::Local, clock, &reader);
    assert!(pending(&mut scanning), "the settling scan is open");
    let mut manual = event(HookEventType::PreCompact, "manual");
    assert_eq!(
        ready(manager.route(&mut manual, EpochScope::Local, clock, &reader)),
        Ok(CompactionRoute::default())
    );
    boundary
        .send(scan("first", true))
        .expect("the scan still waits");
    let route = ready(scanning).expect("the older hold settles");
    let kinds: Vec<_> = route.replays.iter().map(|event| event.event_type).collect();
    assert_eq!(kinds, [HookEventType::PreCompact]);

    for kind in [HookEventType::PreCompact, HookEventType::SessionStart] {
        let mut next = event(kind, "auto");
        assert_eq!(
            ready(manager.route(&mut next, EpochScope::Local, clock, &reader)),
            held()
        );
    }
    reader.answers(scan("second", true));
    let mut last = event(HookEventType::BeforeAgent, "last");
    let route = ready(manager.route(&mut last, EpochScope::Local, clock, &reader))
        .expect("the next holds settle");
    let kinds: Vec<_> = route.replays.iter().map(|event| event.event_type).collect();
    assert_eq!(
        kinds,
        [HookEventType::SessionStart],
        "the manual run skips the automatic one held after it"
    );
}
