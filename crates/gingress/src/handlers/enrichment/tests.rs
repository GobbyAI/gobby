use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::{ResponseEnricher, SessionRefRead};
use crate::pipeline::ordering::ResponseObservers;

struct Refs;

impl SessionRefRead for Refs {
    fn session_ref<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { (session_id == "s-1").then(|| "app#1".to_owned()) })
    }
}

fn event(
    kind: HookEventType,
    source: SessionSource,
    platform: Option<&str>,
    extra: Map<String, Value>,
) -> HookEvent {
    let mut metadata = extra;
    if let Some(platform) = platform {
        metadata.insert("_platform_session_id".into(), json!(platform));
    }
    HookEvent {
        event_type: kind,
        session_id: "ext-1".into(),
        source,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some("m-1".into()),
        cwd: None,
        user_id: None,
        project_id: Some("p-1".into()),
        task_id: None,
        workflow_id: None,
        metadata,
        lifecycle: Default::default(),
    }
}

fn enrich(enricher: &ResponseEnricher<&Refs>, event: &HookEvent) -> Value {
    let mut response = HookResponse::default();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(enricher.enrich(event, &mut response, &[]))
        .unwrap();
    Value::Object(response.metadata)
}

fn identity(platform: &str, first: bool, session_ref: Option<&str>) -> Value {
    let mut expected = json!({
        "session_id": platform,
        "_first_hook_for_session": first,
        "external_id": "ext-1",
        "machine_id": "m-1",
        "project_id": "p-1",
    });
    if let Some(reference) = session_ref {
        expected["session_ref"] = json!(reference);
    }
    expected
}

// Expected values are the output of Python's `EventEnricher.enrich` for the same inputs.
#[test]
fn enrich_copies_identity_and_truthy_terminal_keys() {
    let enricher = ResponseEnricher::new(&Refs);
    let terminal = Map::from_iter([
        ("terminal_tty".to_owned(), json!("/dev/ttys001")),
        ("terminal_parent_pid".to_owned(), json!(0)),
        ("terminal_term_program".to_owned(), json!("")),
        ("terminal_unlisted".to_owned(), json!("kept out")),
    ]);
    let start = event(
        HookEventType::SessionStart,
        SessionSource::Claude,
        Some("s-1"),
        terminal,
    );
    let mut expected = identity("s-1", true, Some("app#1"));
    expected["terminal_tty"] = json!("/dev/ttys001");
    assert_eq!(enrich(&enricher, &start), expected);
}

#[test]
fn first_hook_flag_is_per_session_and_source_on_context_events_only() {
    use HookEventType::{BeforeAgent, SessionEnd, SessionStart, Stop};
    use SessionSource::{Claude, Codex};

    let enricher = ResponseEnricher::new(&Refs);
    let deliver = |kind, source, platform| {
        enrich(&enricher, &event(kind, source, Some(platform), Map::new()))
    };
    assert_eq!(
        deliver(SessionStart, Claude, "s-1"),
        identity("s-1", true, Some("app#1"))
    );
    assert_eq!(
        deliver(BeforeAgent, Claude, "s-1"),
        identity("s-1", false, Some("app#1"))
    );
    // An ineligible event neither gets the flag nor consumes it.
    assert_eq!(deliver(Stop, Codex, "s-2"), identity("s-2", false, None));
    assert_eq!(
        deliver(SessionStart, Codex, "s-2"),
        identity("s-2", true, None)
    );
    assert_eq!(
        deliver(SessionStart, Codex, "s-1"),
        identity("s-1", true, Some("app#1"))
    );
    // Session end clears the key, so the next start is first again.
    assert_eq!(
        deliver(SessionEnd, Claude, "s-1"),
        identity("s-1", false, Some("app#1"))
    );
    assert_eq!(
        deliver(SessionStart, Claude, "s-1"),
        identity("s-1", true, Some("app#1"))
    );
}

#[test]
fn enrich_without_platform_session_copies_only_present_identity() {
    let enricher = ResponseEnricher::new(&Refs);
    let mut bare = event(
        HookEventType::BeforeAgent,
        SessionSource::Claude,
        None,
        Map::new(),
    );
    bare.session_id = String::new();
    bare.machine_id = None;
    bare.project_id = None;
    assert_eq!(enrich(&enricher, &bare), json!({}));

    bare.session_id = "ext-1".into();
    assert_eq!(enrich(&enricher, &bare), json!({"external_id": "ext-1"}));
}

// event_enrichment.py:136-138: the pass's contributors follow the handler's, in order, and an
// empty one adds nothing (HookResponse.add_context, events.py:307-314).
#[test]
fn enrich_appends_the_workflow_context_after_the_handlers() {
    let enricher = ResponseEnricher::new(&Refs);
    let event = event(
        HookEventType::BeforeTool,
        SessionSource::Claude,
        None,
        Map::new(),
    );
    let mut response = HookResponse::default();
    response.add_context(
        [("handler".to_owned(), "from the handler".to_owned())],
        false,
    );
    let workflow = [
        ("rule-a".to_owned(), "allowed with a note".to_owned()),
        ("rule-b".to_owned(), String::new()),
        ("rule-c".to_owned(), "a second note".to_owned()),
    ];
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(enricher.enrich(&event, &mut response, &workflow))
        .unwrap();
    assert_eq!(
        response.context_contributors(),
        [
            ("handler".to_owned(), "from the handler".to_owned()),
            ("rule-a".to_owned(), "allowed with a note".to_owned()),
            ("rule-c".to_owned(), "a second note".to_owned()),
        ]
    );
}
