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

#[cfg(unix)]
#[test]
fn guarded_session_transcript_settles_only_local_regular_files() {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_sessions::transcripts::raw_read::TranscriptRoots;
    use uuid::Uuid;

    use crate::pipeline::compaction::SessionTranscriptReader;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove isolated transcript directory");
        }
    }

    struct CountedReader<'a> {
        reader: SessionTranscriptReader<'a>,
        calls: AtomicUsize,
    }

    impl CompactionReader for CountedReader<'_> {
        fn scan<'a>(
            &'a self,
            event: &'a HookEvent,
            query: BoundaryQuery,
        ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.reader.scan(event, query)
        }
    }

    #[derive(Debug, PartialEq)]
    struct Observation {
        initially_held: bool,
        replays: Vec<(HookEventType, bool)>,
        hold_open: bool,
        repeat_was_empty: bool,
        owner_calls: usize,
    }

    let directory = std::env::temp_dir().join(format!(
        "hook-1-guarded-{}-{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    fs::create_dir(&directory).unwrap();
    let fixture = Fixture(directory);
    let roots = TranscriptRoots {
        transcript_roots: std::slice::from_ref(&fixture.0),
        archive_dir: &fixture.0,
    };
    let regular = fixture.0.join("regular.jsonl");
    let target = fixture.0.join("target.jsonl");
    let link = fixture.0.join("link.jsonl");
    let baseline = b"{\"subtype\":\"compact_boundary\",\"uuid\":\"old\",\"timestamp\":\"1970-01-01T00:00:00Z\"}\n";
    let appended = b"{\"subtype\":\"compact_boundary\",\"uuid\":\"new\",\"timestamp\":\"1970-01-01T00:00:01Z\"}\n";
    fs::write(&regular, baseline).unwrap();
    fs::write(&target, baseline).unwrap();
    symlink(&target, &link).unwrap();

    let local_machine = Uuid::from_u128(3);
    let cases = [
        ("regular", EpochScope::Local, &regular, Some(&regular)),
        ("final symlink", EpochScope::Local, &link, Some(&target)),
        (
            "remote same path",
            EpochScope::Remote(Uuid::from_u128(4)),
            &regular,
            None,
        ),
    ];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut actual = Vec::new();
    for (label, scope, path, append_to) in cases {
        let row = transcript_session_row(local_machine, path);
        let reader = CountedReader {
            reader: SessionTranscriptReader::new(&row, local_machine, &roots),
            calls: AtomicUsize::new(0),
        };
        let mut manager = CompactionOwnership::default();
        let hook = |kind, trigger| {
            let mut hook = event(kind, trigger);
            hook.data.insert("transcript_path".into(), json!(path));
            hook
        };
        let clock = OffsetDateTime::UNIX_EPOCH;
        let mut start = hook(HookEventType::SessionStart, "compact");
        let mut settle = hook(HookEventType::BeforeAgent, "settle");
        let mut repeat = hook(HookEventType::BeforeAgent, "repeat");
        let result: Result<Observation, DispatchError> = runtime.block_on(async {
            let start = manager.route(&mut start, scope, clock, &reader).await?;
            if let Some(path) = append_to {
                fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .unwrap()
                    .write_all(appended)
                    .unwrap();
            }
            let settle_route = manager
                .route(&mut settle, scope, clock + Duration::seconds(1), &reader)
                .await?;
            let repeat_route = manager
                .route(&mut repeat, scope, clock + Duration::seconds(2), &reader)
                .await?;
            Ok(Observation {
                initially_held: start.held,
                replays: settle_route
                    .replays
                    .into_iter()
                    .map(|replay| {
                        (
                            replay.event_type,
                            replay.metadata.get("_compaction_settled") == Some(&json!(true)),
                        )
                    })
                    .collect(),
                hold_open: settle.metadata.get("_compaction_hold_open") == Some(&json!(true)),
                repeat_was_empty: repeat_route == CompactionRoute::default(),
                owner_calls: reader.calls.load(Ordering::Relaxed),
            })
        });
        actual.push((label, result));
    }

    let waiting = |owner_calls| Observation {
        initially_held: true,
        replays: vec![],
        hold_open: true,
        repeat_was_empty: true,
        owner_calls,
    };
    assert_eq!(
        actual,
        [
            (
                "regular",
                Ok(Observation {
                    initially_held: true,
                    replays: vec![(HookEventType::SessionStart, true)],
                    hold_open: false,
                    repeat_was_empty: true,
                    owner_calls: 2,
                }),
            ),
            ("final symlink", Ok(waiting(3))),
            ("remote same path", Ok(waiting(0))),
        ]
    );
}

#[cfg(unix)]
fn transcript_session_row(
    machine_id: uuid::Uuid,
    path: &std::path::Path,
) -> gobby_sessions::model::SessionRow {
    use chrono::{DateTime, Utc};
    use gobby_sessions::model::SessionRow;
    use uuid::Uuid;

    SessionRow {
        id: Uuid::from_u128(1),
        external_id: "main".to_owned(),
        machine_id,
        source: "claude".to_owned(),
        project_id: Uuid::from_u128(2),
        status: None,
        transcript_path: Some(path.to_str().unwrap().to_owned()),
        summary_path: None,
        summary_markdown: None,
        handoff_markdown: None,
        summary_source_context_hash: None,
        summary_generation_mode: None,
        summary_generated_at: None,
        git_branch: None,
        parent_session_id: None,
        transcript_processed: None,
        transcript_processing_failure_count: 0,
        transcript_processing_last_error_code: None,
        transcript_processing_last_error: None,
        transcript_processing_last_failed_at: None,
        reasoning_effort: None,
        agent_depth: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        agent_run_id: None,
        context_injected: None,
        original_prompt: None,
        usage_input_tokens: None,
        usage_output_tokens: None,
        usage_cache_creation_tokens: None,
        usage_cache_read_tokens: None,
        context_window: None,
        context_used_tokens: None,
        context_usage_ratio: None,
        context_usage_source: None,
        context_usage_confidence: None,
        context_usage_updated_at: None,
        last_prompt_input_tokens: None,
        last_prompt_uncached_input_tokens: None,
        last_prompt_cache_read_tokens: None,
        last_prompt_cache_creation_tokens: None,
        last_completion_output_tokens: None,
        terminal_context: None,
        seq_num: None,
        model: None,
        is_local: true,
        had_edits: None,
        chat_mode: None,
        message_count: None,
        turn_count: None,
        tool_call_count: None,
        last_assistant_content: None,
        approved_tools_json: None,
        session_type: "terminal".to_owned(),
        sandbox_enabled: None,
        sandbox_policy_hash: None,
        created_at: DateTime::<Utc>::UNIX_EPOCH,
        updated_at: DateTime::<Utc>::UNIX_EPOCH,
        last_activity: DateTime::<Utc>::UNIX_EPOCH,
        workspace_path: None,
        workspace_generation: 0,
        startup_claim_generation: 0,
        startup_claim_owner: None,
        startup_claim_state: "none".to_owned(),
        status_line: None,
        project_name: None,
    }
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
