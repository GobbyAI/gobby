use std::collections::VecDeque;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::{Value, json};

use super::ready;
use crate::pipeline::{
    DispatchError,
    receipt::{
        AgyTurnBudget, PreparedReceipt, ReceiptPreparation, ReceiptRequest,
        UnboundReceiptPreparation, prepare_delivery_receipt,
    },
};

const SESSION: &str = "48340b8a-c3d3-4ede-9df0-024537a50cc6";
const DELIVERY: &str = "live-9e11f752";

#[derive(Debug, PartialEq, Eq)]
struct RequestFacts {
    scope: EpochScope,
    session_id: String,
    envelope_id: String,
    agy_turn_budget: Option<AgyTurnBudget>,
    staged_effects: Value,
    skip_empty_receipt: bool,
}

impl From<ReceiptRequest<'_>> for RequestFacts {
    fn from(request: ReceiptRequest<'_>) -> Self {
        Self {
            scope: request.scope,
            session_id: request.session_id.into(),
            envelope_id: request.envelope_id.into(),
            agy_turn_budget: request.agy_turn_budget,
            staged_effects: serde_json::to_value(request.staged_effects).unwrap(),
            skip_empty_receipt: request.skip_empty_receipt,
        }
    }
}

type Outcome = Result<Option<PreparedReceipt>, DispatchError>;
struct Script(Mutex<VecDeque<(RequestFacts, Outcome)>>);

impl Script {
    fn new(steps: impl IntoIterator<Item = (RequestFacts, Outcome)>) -> Self {
        Self(Mutex::new(steps.into_iter().collect()))
    }

    fn remaining(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl ReceiptPreparation for Script {
    fn prepare<'a>(&'a self, request: ReceiptRequest<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            let (expected, outcome) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected receipt preparation");
            assert_eq!(RequestFacts::from(request), expected);
            outcome
        })
    }
}

fn request(effects: &StagedEffects) -> ReceiptRequest<'_> {
    ReceiptRequest {
        scope: EpochScope::Local,
        session_id: SESSION,
        envelope_id: DELIVERY,
        agy_turn_budget: Some(AgyTurnBudget::Continue),
        staged_effects: effects,
        skip_empty_receipt: true,
        finished_start: None,
    }
}

fn receipt(count: Option<u32>) -> PreparedReceipt {
    PreparedReceipt {
        receipt_id: "8f87d6f0-145d-4611-8651-161d2ff11e23".into(),
        original_envelope_id: DELIVERY.into(),
        delivery_generation: 3,
        force_continue_count: count,
    }
}

fn observe(request: ReceiptRequest<'_>, outcome: Outcome) -> (Option<PreparedReceipt>, usize) {
    let port = Script::new([(RequestFacts::from(request), outcome)]);
    let prepared = ready(prepare_delivery_receipt(&port, Some(request)));
    (prepared, port.remaining())
}

#[test]
fn receipt_count_supplied_is_forwarded_unchanged() {
    let effects = StagedEffects::default();
    let expected = receipt(Some(4));
    assert_eq!(
        observe(request(&effects), Ok(Some(expected.clone()))),
        (Some(expected), 0)
    );
}

#[test]
fn receipt_absent_count_preserves_prepared_identity() {
    let effects = StagedEffects::default();
    let expected = receipt(None);
    assert_eq!(
        observe(request(&effects), Ok(Some(expected.clone()))),
        (Some(expected), 0)
    );
}

#[test]
fn receipt_over_cap_count_is_forwarded_to_adapter_owner() {
    let effects = StagedEffects::default();
    let expected = receipt(Some(11));
    assert_eq!(
        observe(request(&effects), Ok(Some(expected.clone()))),
        (Some(expected), 0)
    );
}

#[test]
fn receipt_repeated_envelope_preserves_owner_identity_and_count() {
    let effects = StagedEffects::default();
    let request = request(&effects);
    let expected = receipt(Some(6));
    let port = Script::new([
        (RequestFacts::from(request), Ok(Some(expected.clone()))),
        (RequestFacts::from(request), Ok(Some(expected.clone()))),
    ]);
    let first = ready(prepare_delivery_receipt(&port, Some(request)));
    let second = ready(prepare_delivery_receipt(&port, Some(request)));
    assert_eq!(
        (first, second, port.remaining()),
        (Some(expected.clone()), Some(expected), 0)
    );
}

#[test]
fn receipt_prepares_staged_effects_without_execution_number() {
    let effects = StagedEffects {
        pending_message_ids: Some(json!(["message"])),
        ..Default::default()
    };
    let request = ReceiptRequest {
        agy_turn_budget: None,
        ..request(&effects)
    };
    let expected = receipt(None);
    assert_eq!(
        observe(request, Ok(Some(expected.clone()))),
        (Some(expected), 0)
    );
}

#[test]
fn receipt_owner_skip_continues_with_no_receipt() {
    let effects = StagedEffects::default();
    let request = ReceiptRequest {
        agy_turn_budget: None,
        ..request(&effects)
    };
    assert_eq!(observe(request, Ok(None)), (None, 0));
}

#[test]
fn receipt_port_error_continues_with_no_count() {
    let effects = StagedEffects::default();
    let error = DispatchError::ProjectUnavailable {
        reason: "synthetic receipt preparation failure".into(),
    };
    assert_eq!(observe(request(&effects), Err(error)), (None, 0));
}

struct ObservedUnbound {
    inner: UnboundReceiptPreparation,
    called: AtomicBool,
}

impl ReceiptPreparation for ObservedUnbound {
    fn prepare<'a>(&'a self, request: ReceiptRequest<'a>) -> BoxFut<'a, Outcome> {
        self.called.store(true, Ordering::Relaxed);
        self.inner.prepare(request)
    }
}

#[test]
fn receipt_unbound_port_continues_with_no_count() {
    let effects = StagedEffects::default();
    let port = ObservedUnbound {
        inner: UnboundReceiptPreparation,
        called: AtomicBool::new(false),
    };
    let prepared = ready(prepare_delivery_receipt(&port, Some(request(&effects))));
    assert_eq!(
        (prepared, port.called.load(Ordering::Relaxed)),
        (None, true)
    );
}

#[test]
fn receipt_missing_admission_session_or_delivery_born_passing() {
    let effects = StagedEffects::default();
    let request = request(&effects);
    let port = Script::new([]);
    let observed = [
        None,
        Some(ReceiptRequest {
            session_id: "",
            ..request
        }),
        Some(ReceiptRequest {
            envelope_id: "",
            ..request
        }),
    ]
    .map(|request| ready(prepare_delivery_receipt(&port, request)));
    assert_eq!((observed, port.remaining()), ([None, None, None], 0));
}
