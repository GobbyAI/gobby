use std::collections::VecDeque;
use std::sync::Mutex;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::{manager_cases, ready};
use crate::pipeline::{
    DispatchError,
    compaction::{
        BoundaryQuery, BoundaryScan, CompactionOwnership, CompactionReader, CompactionRoute,
    },
};

struct Reader(Mutex<VecDeque<(BoundaryQuery, Option<BoundaryScan>)>>);

impl Reader {
    fn new(steps: impl IntoIterator<Item = (BoundaryQuery, Option<BoundaryScan>)>) -> Self {
        Self(Mutex::new(steps.into_iter().collect()))
    }

    fn finished(&self) {
        assert!(self.0.lock().unwrap().is_empty(), "unconsumed reader calls");
    }
}

impl CompactionReader for Reader {
    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.session_id, "main");
            assert_eq!(
                event.data["transcript_path"],
                json!("/synthetic/main.jsonl")
            );
            let mut calls = self.0.lock().unwrap();
            let (expected, _) = calls.front().expect("unexpected read");
            assert_eq!(&query, expected);
            Ok(calls.pop_front().unwrap().1)
        })
    }
}

fn event(kind: HookEventType, trigger: &str) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "main".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: json!({"trigger":trigger, "source":"compact", "transcript_path":"/synthetic/main.jsonl"}).as_object().unwrap().clone(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

fn scan(newest: &str, fresh: bool) -> Option<BoundaryScan> {
    Some(BoundaryScan {
        newest: Some(newest.into()),
        fresh,
    })
}

#[test]
fn compaction_lifecycle_holds_then_replays_before_settling_event() {
    use HookEventType::*;
    let cases = manager_cases();
    let expected = &cases["compaction"];
    let mut held_kinds = Vec::new();
    let mut manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = Reader::new([
        (BoundaryQuery::Newest, scan("old", false)),
        (BoundaryQuery::After(Some("old".into())), scan("new", true)),
    ]);
    for (kind, trigger) in [
        (PreCompact, "auto"),
        (SessionStart, "first"),
        (SessionStart, "latest"),
        (PostCompact, "auto"),
    ] {
        let mut delivery = event(kind, trigger);
        let actual = ready(manager.route(&mut delivery, EpochScope::Local, clock, &reader));
        assert_eq!(
            actual,
            Ok(CompactionRoute {
                held: true,
                replays: vec![]
            })
        );
        if actual.unwrap().held {
            held_kinds.push(kind.as_str());
        }
    }
    held_kinds.dedup();
    assert_eq!(json!(held_kinds), expected["held"]);
    let mut settling = event(BeforeAgent, "settling");
    let route = ready(manager.route(&mut settling, EpochScope::Local, clock, &reader)).unwrap();
    assert_eq!(json!(route.held), expected["settling_held"]);
    let kinds: Vec<_> = route
        .replays
        .iter()
        .map(|e| e.event_type.as_str())
        .collect();
    assert_eq!(json!(kinds), expected["replayed"]);
    assert_eq!(route.replays[1].data["trigger"], json!("latest"));
    let marks: Vec<_> = route
        .replays
        .iter()
        .map(|e| e.metadata.get("_compaction_settled").cloned())
        .collect();
    assert_eq!(json!(marks), expected["replay_marked"]);
    assert!(!settling.metadata.contains_key("_compaction_hold_open"));
    reader.finished();
}

#[test]
fn compaction_manual_precompact_routes_once_and_suppresses_held_pre() {
    use HookEventType::*;
    let mut manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = Reader::new([
        (BoundaryQuery::Newest, scan("old", false)),
        (BoundaryQuery::After(Some("old".into())), scan("new", true)),
    ]);
    let mut auto = event(PreCompact, "auto");
    assert!(
        ready(manager.route(&mut auto, EpochScope::Local, clock, &reader))
            .unwrap()
            .held
    );
    let mut manual = event(PreCompact, "manual");
    assert_eq!(
        ready(manager.route(&mut manual, EpochScope::Local, clock, &reader)),
        Ok(CompactionRoute::default())
    );
    let mut start = event(SessionStart, "compact");
    assert!(
        ready(manager.route(&mut start, EpochScope::Local, clock, &reader))
            .unwrap()
            .held
    );
    let mut settling = event(AfterTool, "settling");
    let route = ready(manager.route(&mut settling, EpochScope::Local, clock, &reader)).unwrap();
    assert_eq!(
        route
            .replays
            .iter()
            .map(|e| e.event_type)
            .collect::<Vec<_>>(),
        vec![SessionStart]
    );
    reader.finished();
}

#[test]
fn compaction_unknown_baseline_retries_unreadable_and_floors_millisecond() {
    let mut manager = CompactionOwnership::default();
    let start_at = OffsetDateTime::UNIX_EPOCH + Duration::microseconds(1_234);
    let since = OffsetDateTime::UNIX_EPOCH + Duration::milliseconds(1);
    let reader = Reader::new([
        (BoundaryQuery::Newest, None),
        (BoundaryQuery::Since(since), None),
        (BoundaryQuery::Since(since), scan("new", true)),
    ]);
    let mut start = event(HookEventType::SessionStart, "compact");
    assert!(
        ready(manager.route(&mut start, EpochScope::Local, start_at, &reader))
            .unwrap()
            .held
    );
    let mut settling = event(HookEventType::BeforeAgent, "settle");
    assert_eq!(
        ready(manager.route(&mut settling, EpochScope::Local, start_at, &reader)),
        Ok(CompactionRoute::default())
    );
    assert_eq!(settling.metadata["_compaction_hold_open"], json!(true));
    let mut retry = event(HookEventType::AfterTool, "retry");
    let result = ready(manager.route(
        &mut retry,
        EpochScope::Local,
        start_at + Duration::seconds(121),
        &reader,
    ))
    .unwrap();
    assert_eq!(result.replays.len(), 1);
    reader.finished();
}

#[test]
fn compaction_grace_restarts_on_start_and_readable_empty_expires() {
    let mut manager = CompactionOwnership::default();
    let start_at = OffsetDateTime::UNIX_EPOCH;
    let reader = Reader::new([
        (BoundaryQuery::Newest, scan("old", false)),
        (BoundaryQuery::After(Some("old".into())), scan("old", false)),
        (BoundaryQuery::After(Some("old".into())), scan("old", false)),
    ]);
    let mut pre = event(HookEventType::PreCompact, "auto");
    assert!(
        ready(manager.route(&mut pre, EpochScope::Local, start_at, &reader))
            .unwrap()
            .held
    );
    let mut start = event(HookEventType::SessionStart, "compact");
    assert!(
        ready(manager.route(
            &mut start,
            EpochScope::Local,
            start_at + Duration::seconds(100),
            &reader
        ))
        .unwrap()
        .held
    );
    let mut settling = event(HookEventType::BeforeAgent, "settle");
    assert_eq!(
        ready(manager.route(
            &mut settling,
            EpochScope::Local,
            start_at + Duration::seconds(121),
            &reader
        )),
        Ok(CompactionRoute::default())
    );
    assert_eq!(settling.metadata["_compaction_hold_open"], json!(true));
    let mut expired = event(HookEventType::BeforeAgent, "expired");
    assert_eq!(
        ready(manager.route(
            &mut expired,
            EpochScope::Local,
            start_at + Duration::seconds(220),
            &reader
        )),
        Ok(CompactionRoute::default())
    );
    assert!(!expired.metadata.contains_key("_compaction_hold_open"));
    let mut no_more = event(HookEventType::BeforeAgent, "later");
    assert_eq!(
        ready(manager.route(
            &mut no_more,
            EpochScope::Local,
            start_at + Duration::seconds(221),
            &reader
        )),
        Ok(CompactionRoute::default())
    );
    reader.finished();
}

#[test]
fn compaction_remote_same_path_never_reads_hub_transcript() {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_file(&self.0).expect("remove isolated transcript fixture");
        }
    }
    let path = std::env::temp_dir().join(format!(
        "hook-1-remote-compaction-{}.jsonl",
        std::process::id()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let fixture = Fixture(path);
    file.write_all(b"{\"subtype\":\"compact_boundary\",\"uuid\":\"new\",\"timestamp\":\"1970-01-01T00:00:00Z\"}\n").unwrap();
    drop(file);
    let mut manager = CompactionOwnership::default();
    let clock = OffsetDateTime::UNIX_EPOCH;
    let reader = Reader::new([]);
    let remote = EpochScope::Remote("c2b817b1-c444-4748-aa6d-c817ffa76a9e".parse().unwrap());
    let mut start = event(HookEventType::SessionStart, "compact");
    start
        .data
        .insert("transcript_path".into(), json!(fixture.0));
    let mut settle = event(HookEventType::BeforeAgent, "settle");
    settle
        .data
        .insert("transcript_path".into(), json!(fixture.0));
    assert!(
        ready(manager.route(&mut start, remote, clock, &reader))
            .unwrap()
            .held
    );
    assert_eq!(
        ready(manager.route(&mut settle, remote, clock, &reader)),
        Ok(CompactionRoute::default())
    );
    assert_eq!(settle.metadata["_compaction_hold_open"], json!(true));
    reader.finished();
}

#[test]
fn unbound_compaction_reader_reports_typed_unavailable() {
    let delivery = event(HookEventType::SessionStart, "compact");
    assert_eq!(
        ready(
            crate::pipeline::compaction::UnboundCompactionReader
                .scan(&delivery, BoundaryQuery::Newest)
        ),
        Err(DispatchError::SeamUnavailable)
    );
}

fn raw_boundary(id: &str, stamp: Option<&str>) -> std::io::Result<Vec<u8>> {
    Ok(
        serde_json::to_vec(&json!({"subtype":"compact_boundary", "uuid":id, "timestamp":stamp}))
            .unwrap(),
    )
}

#[test]
fn reverse_boundary_scan_respects_write_order_and_known_stop() {
    let lines = [
        Ok(b"not json compact_boundary".to_vec()),
        raw_boundary("newest", Some("1970-01-01T00:00:00Z")),
        raw_boundary("new", Some("1970-01-01T00:00:01Z")),
        raw_boundary("old", None),
        Err(std::io::Error::other("must stop before this read")),
    ];
    assert_eq!(
        crate::pipeline::compaction::scan_boundary_records(
            lines,
            BoundaryQuery::After(Some("old".into()))
        ),
        Ok(scan("newest", true))
    );
}

#[test]
fn reverse_boundary_scan_counts_equal_millisecond_and_malformed_timestamp() {
    let since = OffsetDateTime::UNIX_EPOCH + Duration::milliseconds(1);
    let lines = [
        raw_boundary("unparseable", Some("not a timestamp")),
        raw_boundary("tie", Some("1970-01-01T00:00:00.001Z")),
        raw_boundary("before", Some("1970-01-01T00:00:00Z")),
        Err(std::io::Error::other("must stop at before timestamp")),
    ];
    assert_eq!(
        crate::pipeline::compaction::scan_boundary_records(lines, BoundaryQuery::Since(since)),
        Ok(scan("unparseable", true))
    );
    let tied_only = [
        raw_boundary("tie", Some("1970-01-01T00:00:00.001Z")),
        raw_boundary("prior", Some("1970-01-01T00:00:00Z")),
    ];
    assert_eq!(
        crate::pipeline::compaction::scan_boundary_records(tied_only, BoundaryQuery::Since(since)),
        Ok(scan("tie", true))
    );
}

#[test]
fn reverse_boundary_scan_unreadable_does_not_report_empty_readable() {
    let lines = [Err(std::io::Error::other("synthetic read failure"))];
    assert_eq!(
        crate::pipeline::compaction::scan_boundary_records(lines, BoundaryQuery::Newest),
        Ok(None)
    );
}
