use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::*;
use crate::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};

const MACHINE: &str = "21000000-0000-4000-8000-0000000000a1";
const CHILD: &str = "21000000-0000-4000-8000-0000000000a2";
const EXPECTED: &str = "21000000-0000-4000-8000-0000000000a3";
const ORIGINAL: &str = "21000000-0000-4000-8000-0000000000a4";

fn event(kind: HookEventType, terminal_context: Value) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "provider".into(),
        source: SessionSource::Codex,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: Some(MACHINE.into()),
        data: [("terminal_context".into(), terminal_context)]
            .into_iter()
            .collect(),
        metadata: Default::default(),
        cwd: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    }
}

fn bind(event: &mut HookEvent) -> BoundSession {
    bind_lookup_row(
        event,
        EpochScope::Local,
        MACHINE,
        Some(BindingRow {
            id: CHILD.into(),
            machine_id: Some(MACHINE.into()),
            project_id: "21000000-0000-4000-8000-0000000000b1".into(),
            source: "claude".into(),
            external_id: "fixture".into(),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .unwrap()
}

fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted run owner unexpectedly pending"),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Call {
    Read(String),
    Finalize(String, String, String),
}

struct Owner {
    run: Result<Option<ManagedRunState>, DispatchError>,
    finalization: Result<(), FinalizationFailure>,
    calls: Mutex<Vec<Call>>,
}

impl Owner {
    fn new(
        run: Result<Option<ManagedRunState>, DispatchError>,
        finalization: Result<(), FinalizationFailure>,
    ) -> Self {
        Self {
            run,
            finalization,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(self) -> Vec<Call> {
        self.calls.into_inner().unwrap()
    }
}

impl ManagedRunOwner for Owner {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
        self.calls.lock().unwrap().push(Call::Read(run_id.into()));
        Box::pin(async { self.run.clone() })
    }

    fn finalize_resume<'a>(
        &'a self,
        original: &'a str,
        successor: &'a str,
        child: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
        self.calls.lock().unwrap().push(Call::Finalize(
            original.into(),
            successor.into(),
            child.into(),
        ));
        Box::pin(async { self.finalization })
    }
}

#[test]
fn managed_run_gate_fences_missing_and_stale_identity() {
    let cases = [
        ("absent", Value::Null, ManagedDisposition::SkipAmbiguous),
        ("empty object", json!({}), ManagedDisposition::SkipAmbiguous),
        (
            "nondict",
            json!([EXPECTED]),
            ManagedDisposition::SkipAmbiguous,
        ),
        (
            "nonstring",
            json!({"gobby_agent_run_id": 42}),
            ManagedDisposition::SkipAmbiguous,
        ),
        (
            "empty",
            json!({"gobby_agent_run_id": ""}),
            ManagedDisposition::SkipAmbiguous,
        ),
        (
            "invalid",
            json!({"gobby_agent_run_id": "not-a-uuid"}),
            ManagedDisposition::SkipAmbiguous,
        ),
        (
            "unhyphenated",
            json!({"gobby_agent_run_id": EXPECTED.replace('-', "")}),
            ManagedDisposition::SkipAmbiguous,
        ),
        (
            "stale",
            json!({"gobby_agent_run_id": ORIGINAL}),
            ManagedDisposition::SkipStale,
        ),
        (
            "case mismatch",
            json!({"gobby_agent_run_id": EXPECTED.to_uppercase()}),
            ManagedDisposition::SkipStale,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for kind in [
        HookEventType::Stop,
        HookEventType::SessionEnd,
        HookEventType::AfterAgent,
    ] {
        for (name, context, disposition) in &cases {
            let mut event = event(kind, context.clone());
            let session = bind(&mut event);
            let owner = Owner::new(Ok(Some(ManagedRunState::Durable)), Ok(()));
            let result = ready(managed_run_gate(
                &event,
                Some(ManagedIdentity {
                    session: &session,
                    expected_run_id: EXPECTED,
                }),
                &owner,
            ));
            actual.push((kind, *name, result, owner.calls()));
            expected.push((kind, *name, Ok(*disposition), vec![]));
        }
    }
    assert_eq!(actual, expected);
}

#[test]
fn unmanaged_and_nongated_hooks_bypass_run_owner() {
    let cases = [
        ("no bound row", HookEventType::SessionEnd, None),
        ("no durable expected ID", HookEventType::Stop, Some("")),
        ("ordinary tool", HookEventType::BeforeTool, Some(EXPECTED)),
        ("start", HookEventType::SessionStart, Some(EXPECTED)),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, kind, run_id) in cases {
        let mut event = event(kind, Value::Null);
        let session = bind(&mut event);
        let owner = Owner::new(Ok(Some(ManagedRunState::Durable)), Ok(()));
        let result = ready(managed_run_gate(
            &event,
            run_id.map(|id| ManagedIdentity {
                session: &session,
                expected_run_id: id,
            }),
            &owner,
        ));
        actual.push((name, result, owner.calls()));
        expected.push((name, Ok(ManagedDisposition::ContinueUnmanaged), vec![]));
    }
    assert_eq!(actual, expected);
}

fn retry(reason: &str) -> Result<ManagedDisposition, DispatchError> {
    Err(DispatchError::ManagedRunRetryable {
        reason: reason.to_owned(),
    })
}

#[test]
fn managed_run_gate_retries_finalize_before_accepting() {
    let provisional = |original_run_id: Option<&str>| {
        Some(ManagedRunState::Provisional {
            original_run_id: original_run_id.map(str::to_owned),
        })
    };
    let cases = [
        (
            "durable",
            Ok(Some(ManagedRunState::Durable)),
            Ok(()),
            Ok(ManagedDisposition::ContinueManaged),
            false,
        ),
        (
            "missing run",
            Ok(None),
            Ok(()),
            retry("managed hook run is not durable yet"),
            false,
        ),
        (
            "read unavailable",
            Err(DispatchError::SeamUnavailable),
            Ok(()),
            Err(DispatchError::SeamUnavailable),
            false,
        ),
        (
            "missing original",
            Ok(provisional(None)),
            Ok(()),
            retry("provisional resume is missing its original run identity"),
            false,
        ),
        (
            "malformed original",
            Ok(provisional(Some("broken"))),
            Ok(()),
            retry("provisional resume is missing its original run identity"),
            false,
        ),
        (
            "finalized",
            Ok(provisional(Some(ORIGINAL))),
            Ok(()),
            Ok(ManagedDisposition::ContinueManaged),
            true,
        ),
        (
            "failed finalization",
            Ok(provisional(Some(ORIGINAL))),
            Err(FinalizationFailure {
                error_class: "RuntimeError",
            }),
            retry("provisional resume finalization failed: RuntimeError"),
            true,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, run, finalization, disposition, finalized) in cases {
        let mut event = event(
            HookEventType::SessionEnd,
            json!({"gobby_agent_run_id": EXPECTED}),
        );
        let session = bind(&mut event);
        let owner = Owner::new(run, finalization);
        let result = ready(managed_run_gate(
            &event,
            Some(ManagedIdentity {
                session: &session,
                expected_run_id: EXPECTED,
            }),
            &owner,
        ));
        actual.push((name, result, owner.calls()));
        let mut calls = vec![Call::Read(EXPECTED.into())];
        if finalized {
            calls.push(Call::Finalize(
                ORIGINAL.into(),
                EXPECTED.into(),
                CHILD.into(),
            ));
        }
        expected.push((name, disposition, calls));
    }
    assert_eq!(actual, expected);
}
