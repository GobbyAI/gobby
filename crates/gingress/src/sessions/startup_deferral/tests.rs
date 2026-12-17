use std::sync::Mutex;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    StartupMarkWriter, is_cli_startup, record_deferred_startup, session_start_should_defer,
};
use crate::pipeline::DispatchError;
use crate::sessions::coordinator::StartupKey;
use crate::sessions::test_support::{EXTERNAL, HUB, OTHER, event, ready};

fn start() -> HookEvent {
    event(HookEventType::SessionStart, SessionSource::Claude)
}

fn defers(
    event: &HookEvent,
    has_row: bool,
    session_source: Option<&str>,
    reported_source: Option<&str>,
) -> bool {
    ready(Box::pin(session_start_should_defer(
        event,
        EpochScope::Local,
        has_row,
        session_source,
        reported_source,
    )))
}

#[test]
fn a_fresh_startup_with_no_row_defers() {
    let start = start();
    for source in [None, Some("startup"), Some("new"), Some("")] {
        assert!(defers(&start, false, source, None), "{source:?} defers");
    }
}

#[test]
fn a_row_or_another_source_does_not_defer() {
    let start = start();
    // Control: the same start with no row defers, so the refusals below are not a dead stub.
    assert!(defers(&start, false, Some("startup"), None));
    assert!(
        !defers(&start, true, Some("startup"), None),
        "an existing or expired row takes the register path"
    );
    for source in ["resume", "compact", "clear"] {
        assert!(!defers(&start, false, Some(source), None), "{source}");
    }
}

#[test]
fn an_acp_child_does_not_defer() {
    let mut start = start();
    start
        .data
        .insert("terminal_context".into(), json!({"gobby_acp_child": "0"}));
    assert!(defers(&start, false, Some("startup"), None), "control");
    start
        .data
        .insert("terminal_context".into(), json!({"gobby_acp_child": "1"}));
    assert!(!defers(&start, false, Some("startup"), None));
}

#[test]
fn a_compaction_resolved_to_startup_defers_but_is_no_cli_startup() {
    let start = start();
    assert!(defers(&start, false, Some("startup"), Some("compact")));
    assert!(!is_cli_startup(&start, Some("compact")));
}

#[test]
fn only_the_cli_s_own_startup_counts() {
    let start = start();
    for reported in [None, Some("startup"), Some("new"), Some("")] {
        assert!(is_cli_startup(&start, reported), "{reported:?}");
    }
    assert!(!is_cli_startup(&start, Some("resume")));
    let mut synthetic = start.clone();
    synthetic
        .metadata
        .insert("_synthetic_session_start".into(), Value::Bool(true));
    assert!(!is_cli_startup(&synthetic, None));
}

/// Records each key it is asked to write, then answers as scripted.
struct Marks {
    written: Mutex<Vec<(String, SessionSource, String)>>,
    fails: bool,
}

impl Marks {
    fn new(fails: bool) -> Self {
        Self {
            written: Mutex::default(),
            fails,
        }
    }

    fn written(&self) -> Vec<(String, SessionSource, String)> {
        self.written.lock().unwrap().clone()
    }
}

impl StartupMarkWriter for Marks {
    fn record_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.written.lock().unwrap().push((
            key.machine_id.to_owned(),
            key.source,
            key.external_id.to_owned(),
        ));
        let fails = self.fails;
        Box::pin(async move {
            if fails {
                Err(DispatchError::SeamUnavailable)
            } else {
                Ok(())
            }
        })
    }
}

fn record(marks: &Marks, event: &HookEvent, scope: EpochScope, hub: &str, reported: Option<&str>) {
    ready(record_deferred_startup(marks, event, scope, hub, reported));
}

#[test]
fn a_local_cli_startup_marks_the_hub_machine_s_key() {
    let marks = Marks::new(false);
    // The event names another machine; the mark is keyed as registration reads it.
    record(&marks, &start(), EpochScope::Local, HUB, None);
    assert_eq!(
        marks.written(),
        vec![(HUB.to_owned(), SessionSource::Claude, EXTERNAL.to_owned())]
    );
    assert_ne!(HUB, OTHER);
}

#[test]
fn no_mark_without_a_local_cli_startup_and_its_ids() {
    let marks = Marks::new(false);
    let mut synthetic = start();
    synthetic
        .metadata
        .insert("_synthetic_session_start".into(), Value::Bool(true));
    record(&marks, &synthetic, EpochScope::Local, HUB, None);
    record(&marks, &start(), EpochScope::Local, HUB, Some("compact"));
    let mut unnamed = start();
    unnamed.session_id.clear();
    record(&marks, &unnamed, EpochScope::Local, HUB, None);
    record(&marks, &start(), EpochScope::Local, "", None);
    let node = EpochScope::Remote(Uuid::parse_str(OTHER).unwrap());
    record(&marks, &start(), node, HUB, None);
    // Another hook kind, with the start's default source and ids, is no startup.
    let activity = event(HookEventType::BeforeAgent, SessionSource::Claude);
    assert!(!is_cli_startup(&activity, None));
    record(&marks, &activity, EpochScope::Local, HUB, None);
    assert!(marks.written().is_empty());
    // The one admissible call in this row writes: the refusals above are not a dead writer.
    record(&marks, &start(), EpochScope::Local, HUB, Some("new"));
    assert_eq!(marks.written().len(), 1);
}

#[test]
fn a_failed_mark_write_does_not_fail_the_start() {
    let marks = Marks::new(true);
    record(&marks, &start(), EpochScope::Local, HUB, None);
    assert_eq!(
        marks.written().len(),
        1,
        "the write was attempted and its error absorbed"
    );
}
