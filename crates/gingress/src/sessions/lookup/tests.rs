use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::json;
use time::OffsetDateTime;

use super::*;

const HUB: &str = "21000000-0000-4000-8000-0000000000a1";
const NODE: &str = "21000000-0000-4000-8000-0000000000a2";
const OTHER: &str = "21000000-0000-4000-8000-0000000000a3";
const ID: &str = "precreated";

fn remote() -> EpochScope {
    EpochScope::Remote(NODE.parse().unwrap())
}

fn event(kind: HookEventType, claimed: Option<&str>) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "provider".into(),
        source: SessionSource::Grok,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: claimed.map(str::to_owned),
        data: Default::default(),
        metadata: Default::default(),
        cwd: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    }
}

fn row(machine: Option<&str>, session_type: &str) -> BindingRow {
    BindingRow {
        id: ID.into(),
        machine_id: machine.map(str::to_owned),
        project_id: "21000000-0000-4000-8000-0000000000b1".into(),
        source: "claude".into(),
        external_id: "fixture".into(),
        session_type: session_type.into(),
        terminal_context: Some(json!({"parent_pid": 42})),
    }
}

// Independently pin consumers of a validated row. The first test pins how the
// owner creates that proof; these fixtures isolate the later fences from it.
fn bound(machine: &str, session_type: &str, origin: BindingOrigin) -> BoundSession {
    BoundSession {
        row: row(Some(machine), session_type),
        origin,
    }
}

fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted terminal check unexpectedly pending"),
    }
}

#[test]
fn lookups_bind_machine_owned_rows_only() {
    let ordinary = BindingOrigin::Ordinary;
    let native = BindingOrigin::NativeChild;
    let cases = [
        (
            "local explicit",
            HookEventType::SessionStart,
            EpochScope::Local,
            HUB,
            Some(NODE),
            Some(row(Some(HUB), "terminal")),
            ordinary,
            true,
        ),
        (
            "node hint",
            HookEventType::SessionStart,
            remote(),
            HUB,
            Some(HUB),
            Some(row(Some(NODE), "terminal")),
            ordinary,
            true,
        ),
        (
            "node cached",
            HookEventType::BeforeTool,
            remote(),
            HUB,
            None,
            Some(row(Some(NODE), "terminal")),
            ordinary,
            true,
        ),
        (
            "local exact",
            HookEventType::BeforeTool,
            EpochScope::Local,
            HUB,
            None,
            Some(row(Some(HUB), "terminal")),
            ordinary,
            true,
        ),
        (
            "node native child",
            HookEventType::Stop,
            remote(),
            HUB,
            Some(OTHER),
            Some(row(Some(NODE), "terminal")),
            native,
            true,
        ),
        (
            "foreign explicit",
            HookEventType::SessionStart,
            remote(),
            HUB,
            Some(OTHER),
            Some(row(Some(OTHER), "terminal")),
            ordinary,
            false,
        ),
        (
            "foreign cache",
            HookEventType::BeforeTool,
            remote(),
            HUB,
            Some(HUB),
            Some(row(Some(HUB), "terminal")),
            ordinary,
            false,
        ),
        (
            "foreign recovered",
            HookEventType::SessionEnd,
            EpochScope::Local,
            HUB,
            Some(NODE),
            Some(row(Some(NODE), "terminal")),
            native,
            false,
        ),
        (
            "absent owner",
            HookEventType::BeforeTool,
            remote(),
            HUB,
            Some(NODE),
            Some(row(None, "terminal")),
            ordinary,
            false,
        ),
        (
            "empty owner and hub",
            HookEventType::BeforeTool,
            EpochScope::Local,
            "",
            Some(HUB),
            Some(row(Some(""), "terminal")),
            ordinary,
            false,
        ),
        (
            "absent row",
            HookEventType::BeforeTool,
            remote(),
            HUB,
            Some(NODE),
            None,
            ordinary,
            false,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, kind, scope, hub, claimed, candidate, origin, accepted) in cases {
        let mut event = event(kind, claimed);
        event
            .metadata
            .insert("_platform_session_id".into(), json!("unvalidated"));
        event
            .metadata
            .insert("_native_subagent_binding".into(), json!(true));
        event
            .metadata
            .insert("_platform_session_machine".into(), json!("unvalidated"));
        event.metadata.insert("untouched".into(), json!(42));
        let binding = bind_lookup_row(&mut event, scope, hub, candidate.clone(), origin);
        actual.push((
            name,
            binding.map(|value| (value.row, value.origin)),
            event.metadata,
        ));
        let mut expected_metadata = serde_json::Map::new();
        expected_metadata.insert("untouched".into(), json!(42));
        if accepted {
            expected_metadata.insert("_platform_session_id".into(), json!(ID));
            let machine = candidate.as_ref().and_then(|row| row.machine_id.clone());
            expected_metadata.insert("_platform_session_machine".into(), json!(machine));
            if origin == native {
                expected_metadata.insert("_native_subagent_binding".into(), json!(true));
            }
        }
        expected.push((
            name,
            candidate.filter(|_| accepted).map(|row| (row, origin)),
            expected_metadata,
        ));
    }
    assert_eq!(actual, expected);
}

#[test]
fn node_session_start_without_precreated_row_refuses() {
    let own = bound(NODE, "terminal", BindingOrigin::Ordinary);
    let foreign = bound(OTHER, "terminal", BindingOrigin::Ordinary);
    let local = bound(HUB, "terminal", BindingOrigin::Ordinary);
    let cases = [
        ("absent", None),
        ("foreign", Some(&foreign)),
        ("hub", Some(&local)),
        ("owned", Some(&own)),
    ];
    let refusal = Err((
        "machine_ownership_mismatch",
        format!("Session provider belongs to machine {NODE}, not current machine {HUB}"),
        "provider".to_owned(),
        NODE.to_owned(),
        HUB.to_owned(),
    ));
    let actual: Vec<_> = cases
        .into_iter()
        .map(|(name, existing)| {
            let outcome =
                registration_disposition("provider", remote(), HUB, existing).map_err(|error| {
                    (
                        error.error_code(),
                        error.to_string(),
                        error.external_id,
                        error.owner_machine_id,
                        error.current_machine_id,
                    )
                });
            (name, outcome)
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("absent", refusal.clone()),
            ("foreign", refusal.clone()),
            ("hub", refusal),
            ("owned", Ok(RegistrationDisposition::Existing))
        ]
    );
}

#[test]
fn local_session_start_registration_remains_permitted() {
    assert_eq!(
        registration_disposition("provider", EpochScope::Local, HUB, None),
        Ok(RegistrationDisposition::RegisterLocal)
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Alive(BindingRow),
    Sender(String, BindingRow),
}

struct Checks {
    alive: bool,
    sender: bool,
    calls: Mutex<Vec<Call>>,
}

impl Checks {
    fn new(alive: bool, sender: bool) -> Self {
        Self {
            alive,
            sender,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn into_calls(self) -> Vec<Call> {
        self.calls.into_inner().unwrap()
    }
}

impl TerminalChecks for Checks {
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
        self.calls.lock().unwrap().push(Call::Alive(row.clone()));
        Box::pin(async { self.alive })
    }
    fn sender_belongs_to_seat<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Sender(event.session_id.clone(), row.clone()));
        Box::pin(async { self.sender })
    }
}

#[test]
fn native_subagent_terminal_hooks_skip_writes() {
    let binding = bound(HUB, "terminal", BindingOrigin::NativeChild);
    let mut actual = Vec::new();
    for kind in [HookEventType::Stop, HookEventType::SessionEnd] {
        let event = event(kind, Some(NODE));
        let checks = Checks::new(true, false);
        let decision = ready(terminal_disposition(
            &event,
            EpochScope::Local,
            HUB,
            Some(&binding),
            &checks,
        ));
        actual.push((kind, decision, checks.into_calls()));
    }
    assert_eq!(
        actual,
        vec![
            (
                HookEventType::Stop,
                TerminalDisposition::SkipNativeChild,
                vec![]
            ),
            (
                HookEventType::SessionEnd,
                TerminalDisposition::SkipNativeChild,
                vec![]
            )
        ]
    );
}

#[test]
fn live_bound_cli_session_end_skips_writes() {
    let binding = bound(HUB, "terminal", BindingOrigin::Ordinary);
    let cases = [
        ("live backend", true, false),
        ("seat sender", true, true),
        ("dead seat", false, false),
    ];
    let mut actual = Vec::new();
    for (name, alive, sender) in cases {
        let event = event(HookEventType::SessionEnd, Some(NODE));
        let checks = Checks::new(alive, sender);
        let decision = ready(terminal_disposition(
            &event,
            EpochScope::Local,
            HUB,
            Some(&binding),
            &checks,
        ));
        actual.push((name, decision, checks.into_calls()));
    }
    let expected = vec![
        (
            "live backend",
            TerminalDisposition::SkipLiveCli,
            vec![
                Call::Alive(binding.row.clone()),
                Call::Sender("provider".into(), binding.row.clone()),
            ],
        ),
        (
            "seat sender",
            TerminalDisposition::Continue,
            vec![
                Call::Alive(binding.row.clone()),
                Call::Sender("provider".into(), binding.row.clone()),
            ],
        ),
        (
            "dead seat",
            TerminalDisposition::Continue,
            vec![Call::Alive(binding.row.clone())],
        ),
    ];
    assert_eq!(actual, expected);
}

#[test]
fn ineligible_terminal_hooks_do_not_inspect_processes() {
    let local = bound(HUB, "terminal", BindingOrigin::Ordinary);
    let remote_row = bound(NODE, "terminal", BindingOrigin::Ordinary);
    let web_chat = bound(HUB, "web_chat", BindingOrigin::Ordinary);
    let child = bound(HUB, "terminal", BindingOrigin::NativeChild);
    let foreign_child = bound(OTHER, "terminal", BindingOrigin::NativeChild);
    let cases = [
        (
            "ordinary stop",
            HookEventType::Stop,
            None,
            EpochScope::Local,
            Some(&local),
        ),
        (
            "compact",
            HookEventType::SessionEnd,
            Some("compact"),
            EpochScope::Local,
            Some(&local),
        ),
        (
            "remote terminal",
            HookEventType::SessionEnd,
            None,
            remote(),
            Some(&remote_row),
        ),
        (
            "foreign row",
            HookEventType::SessionEnd,
            None,
            remote(),
            Some(&local),
        ),
        (
            "foreign child",
            HookEventType::Stop,
            None,
            remote(),
            Some(&foreign_child),
        ),
        (
            "web chat",
            HookEventType::SessionEnd,
            None,
            EpochScope::Local,
            Some(&web_chat),
        ),
        (
            "missing binding",
            HookEventType::SessionEnd,
            None,
            EpochScope::Local,
            None,
        ),
        (
            "child before tool",
            HookEventType::BeforeTool,
            None,
            EpochScope::Local,
            Some(&child),
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, kind, reason, scope, binding) in cases {
        let mut event = event(kind, Some(HUB));
        if let Some(reason) = reason {
            event.data.insert("reason".into(), json!(reason));
        }
        event
            .metadata
            .insert("_native_subagent_binding".into(), json!(true));
        let checks = Checks::new(true, false);
        let decision = ready(terminal_disposition(&event, scope, HUB, binding, &checks));
        actual.push((name, decision, checks.into_calls()));
        expected.push((name, TerminalDisposition::Continue, vec![]));
    }
    assert_eq!(actual, expected);
}
