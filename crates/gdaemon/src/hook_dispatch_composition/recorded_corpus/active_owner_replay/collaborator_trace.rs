use std::{collections::VecDeque, fmt};

use serde::Deserialize;

use super::*;
use crate::hook_response_observers::NativeResponseObservers;

const EVENT_GROUPS: &[&str] = &[
    "after_agent",
    "after_tool",
    "before_agent",
    "before_tool",
    "before_tool_selection",
    "permission_denied",
    "permission_request",
    "post_compact",
    "post_model_switch",
    "post_tool_batch",
    "pre_compact",
    "pre_model_switch",
    "session_end",
    "stop",
    "stop_failure",
    "user_prompt_expansion",
];

pub(super) fn tracks(row: &Value) -> bool {
    row["kind"] != "collaborator_failure"
        && row.get("correct").unwrap_or(&row["expect"])["event_type"]
            .as_str()
            .is_some_and(|event| EVENT_GROUPS.contains(&event))
        && row["scenario"] != "node_session_missing_row"
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(super) struct RecordedCall {
    pub(super) collaborator: String,
    pub(super) method: String,
    pub(super) outcome: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Provenance {
    Native,
    Fixture,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ObservedCall {
    pub(super) collaborator: &'static str,
    pub(super) method: &'static str,
    pub(super) outcome: &'static str,
    pub(super) provenance: Provenance,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    Matched(usize),
    Unmapped(&'static str),
    Missing,
    OutcomeMismatch(usize),
    OrderMismatch(usize),
}

#[derive(Debug)]
pub(super) struct TraceReceipt {
    pub(super) expected: Vec<RecordedCall>,
    pub(super) observed: Vec<ObservedCall>,
    pub(super) evidence: Vec<Evidence>,
    pub(super) unexpected_native: Vec<usize>,
}

impl TraceReceipt {
    pub(super) fn compare(expected: &[Value], observed: Vec<ObservedCall>) -> Result<Self> {
        let expected = expected
            .iter()
            .map(|call| RecordedCall::deserialize(call).context("recorded collaborator call"))
            .collect::<Result<Vec<_>>>()?;
        let mut native = BTreeMap::<_, VecDeque<_>>::new();
        for (index, call) in observed.iter().enumerate() {
            if call.provenance == Provenance::Native {
                native
                    .entry((call.collaborator, call.method))
                    .or_default()
                    .push_back(index);
            }
        }
        let mut last = None;
        let mut evidence = Vec::with_capacity(expected.len());
        for call in &expected {
            let key = (call.collaborator.as_str(), call.method.as_str());
            let entry = if let Some(reason) = unmapped(key) {
                Evidence::Unmapped(reason)
            } else if let Some(index) = native.get_mut(&key).and_then(VecDeque::pop_front) {
                let in_order = last.is_none_or(|last| index > last);
                last = last.max(Some(index));
                if !in_order {
                    Evidence::OrderMismatch(index)
                } else if observed[index].outcome != call.outcome {
                    Evidence::OutcomeMismatch(index)
                } else {
                    Evidence::Matched(index)
                }
            } else {
                Evidence::Missing
            };
            evidence.push(entry);
        }
        let mut unexpected_native = native.into_values().flatten().collect::<Vec<_>>();
        unexpected_native.sort_unstable();
        Ok(Self {
            expected,
            observed,
            evidence,
            unexpected_native,
        })
    }

    pub(super) fn first_gap(&self) -> Option<usize> {
        self.evidence
            .iter()
            .position(|entry| !matches!(entry, Evidence::Matched(_)))
    }
}

fn unmapped(key: (&str, &str)) -> Option<&'static str> {
    match key {
        ("webhook_dispatcher", "config") => {
            Some("Python property access; native webhook settings are internal")
        }
        ("session_manager", "db") => {
            Some("Python database accessor; native owners use their pool directly")
        }
        ("get_machine_id", "__call__") => {
            Some("Python machine lookup; native dispatch receives admitted machine scope")
        }
        ("workflow_handler", "rule_engine") => {
            Some("Python attribute access; native pipeline receives its rule driver")
        }
        _ => None,
    }
}

impl fmt::Display for TraceReceipt {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "expected={} first_gap={:?} unexpected_native={:?}",
            self.expected.len(),
            self.first_gap(),
            self.unexpected_native
        )?;
        for (index, (call, evidence)) in self.expected.iter().zip(&self.evidence).enumerate() {
            match evidence {
                Evidence::Unmapped(reason) => write!(
                    out,
                    " [{index} unmapped {}.{}: {reason}]",
                    call.collaborator, call.method
                )?,
                _ => write!(
                    out,
                    " [{index} {}.{}={} {evidence:?}]",
                    call.collaborator, call.method, call.outcome
                )?,
            }
        }
        for (index, call) in self.observed.iter().enumerate() {
            let source = match call.provenance {
                Provenance::Native => "native",
                Provenance::Fixture => "fixture",
            };
            write!(
                out,
                " [{index} {source} {}.{}={}]",
                call.collaborator, call.method, call.outcome
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Recorder(Mutex<Vec<ObservedCall>>);

impl Recorder {
    fn record(
        &self,
        provenance: Provenance,
        collaborator: &'static str,
        method: &'static str,
        ok: bool,
    ) {
        self.0.lock().unwrap().push(ObservedCall {
            collaborator,
            method,
            outcome: if ok { "ok" } else { "error" },
            provenance,
        });
    }

    pub(super) fn take(&self) -> Vec<ObservedCall> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    pub(super) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

pub(super) struct ObservedWebhooks<W> {
    pub(super) inner: W,
    pub(super) trace: Option<Arc<Recorder>>,
}

impl<W: Webhooks> Webhooks for ObservedWebhooks<W> {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            let result = self.inner.blocking(event, deadline).await;
            if let Some(trace) = &self.trace {
                trace.record(
                    Provenance::Native,
                    "webhook_dispatcher",
                    "get_blocking_decision",
                    result.is_ok(),
                );
            }
            result
        })
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.inner.dispatch(event, response)
    }

    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        self.inner.close(timeout)
    }
}

pub(super) struct ObservedFixture<'a> {
    pub(super) inner: &'a ReplayPorts,
    pub(super) trace: &'a Recorder,
    pub(super) native_broadcaster: Option<&'a NativeResponseObservers<'a>>,
}

impl ResponseObservers for ObservedFixture<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.inner.enrich(event, response, workflow_context)
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let result = self.inner.broadcast(event, response).await;
            self.trace.record(
                Provenance::Fixture,
                "broadcaster",
                "broadcast_event",
                result.is_ok(),
            );
            result?;
            let Some(broadcaster) = self.native_broadcaster else {
                return Ok(());
            };
            let result = broadcaster.broadcast(event, response).await;
            self.trace.record(
                Provenance::Native,
                "broadcaster",
                "broadcast_event",
                result.is_ok(),
            );
            result
        })
    }
}

#[test]
fn replay_reports_native_collaborator_call_and_unmapped_python_accessor() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/handlers.json"))?;
    let case = corpus["cases"]
        .as_array()
        .context("recorded handler cases")?
        .iter()
        .find(|case| case["id"] == "claude-user-prompt-expansion")
        .context("recorded prompt expansion")?;
    let ReplayResult {
        summary: (_, _, details),
        collaborator_trace,
    } = replay_with_trace(case, &manifest, false)?;
    let receipt = collaborator_trace.context("recorded target trace receipt")?;
    assert!(
        details.contains("native webhook_dispatcher.get_blocking_decision=ok"),
        "the recorded blocking check requires a native outcome witness: {details}"
    );
    assert!(
        details.contains("unmapped webhook_dispatcher.config"),
        "Python configuration access must remain visible without native call credit: {details}"
    );
    assert_eq!(receipt.first_gap(), Some(0));
    assert_eq!(receipt.evidence.len(), 6);
    assert!(matches!(receipt.evidence[2], Evidence::Matched(_)));
    assert_eq!(receipt.evidence[3], Evidence::Missing);
    assert!(receipt.observed.iter().any(|call| {
        call.provenance == Provenance::Fixture && call.method == "broadcast_event"
    }));
    Ok(())
}

#[test]
fn trace_distinguishes_order_outcome_duplicates_and_fixture_calls() -> Result<()> {
    let expected = [
        json!({"collaborator":"webhook_dispatcher", "method":"config", "outcome":"ok"}),
        json!({"collaborator":"webhook_dispatcher", "method":"get_blocking_decision", "outcome":"ok"}),
        json!({"collaborator":"broadcaster", "method":"broadcast_event", "outcome":"ok"}),
        json!({"collaborator":"webhook_dispatcher", "method":"get_blocking_decision", "outcome":"ok"}),
        json!({"collaborator":"session_manager", "method":"get", "outcome":"ok"}),
    ];
    let call = |collaborator, method, outcome, provenance| ObservedCall {
        collaborator,
        method,
        outcome,
        provenance,
    };
    let observed = vec![
        call("broadcaster", "broadcast_event", "ok", Provenance::Native),
        call(
            "webhook_dispatcher",
            "get_blocking_decision",
            "error",
            Provenance::Native,
        ),
        call("session_manager", "get", "ok", Provenance::Fixture),
        call("session_manager", "update", "ok", Provenance::Native),
    ];
    let receipt = TraceReceipt::compare(&expected, observed)?;
    assert!(matches!(receipt.evidence[0], Evidence::Unmapped(_)));
    assert_eq!(
        receipt.evidence[1..],
        [
            Evidence::OutcomeMismatch(1),
            Evidence::OrderMismatch(0),
            Evidence::Missing,
            Evidence::Missing,
        ]
    );
    assert_eq!(receipt.expected.len(), 5);
    assert_eq!(receipt.expected[1], receipt.expected[3]);
    assert_eq!(receipt.unexpected_native, [3]);
    Ok(())
}
