//! Admission for one Rust-managed worker generation.

use axum::http::{HeaderMap, Method, header::UPGRADE};
use gobby_core::recovery_step::RecoverySlot;
use serde_json::{Value, json};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdmissionState {
    #[default]
    Unbound,
    Pending,
    Sealed {
        complete: bool,
    },
    Open,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Admission {
    pub generation: u64,
    pub state: AdmissionState,
    pub failing_slot: Option<RecoverySlot>,
    pub incomplete_generations: u64,
    retired: bool,
}

impl Admission {
    fn is_open(self) -> bool {
        self.state == AdmissionState::Open
    }

    pub(crate) fn report(self) -> Value {
        let state = match self.state {
            AdmissionState::Unbound => "unbound",
            AdmissionState::Pending => "pending",
            AdmissionState::Sealed { .. } => "sealed",
            AdmissionState::Open => "open",
        };
        json!({
            "generation": self.generation,
            "state": state,
            "failing_slot": self.failing_slot.map(RecoverySlot::name),
            "incomplete_generations": self.incomplete_generations,
        })
    }
}

/// Read access to the generation seen by the front-door gate.
#[derive(Clone, Debug)]
pub struct AdmissionHandle(watch::Receiver<Admission>);

/// The requested generation ended before the waiter could observe it open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superseded;

impl AdmissionHandle {
    pub fn snapshot(&self) -> Admission {
        *self.0.borrow()
    }

    pub fn is_open(&self) -> bool {
        self.snapshot().is_open()
    }

    pub async fn wait_open(&self, generation: u64) -> Result<(), Superseded> {
        let mut rx = self.0.clone();
        let state = rx
            .wait_for(|state| state.generation != generation || state.retired || state.is_open())
            .await
            .map_err(|_| Superseded)?;
        if state.generation == generation && state.is_open() {
            Ok(())
        } else {
            Err(Superseded)
        }
    }
}

#[derive(Clone)]
pub struct AdmissionWriter(watch::Sender<Admission>);

impl AdmissionWriter {
    pub(crate) fn new() -> (Self, AdmissionHandle) {
        let (tx, rx) = watch::channel(Admission::default());
        (Self(tx), AdmissionHandle(rx))
    }

    pub(crate) fn handle(&self) -> AdmissionHandle {
        AdmissionHandle(self.0.subscribe())
    }

    pub(crate) fn reset(&self, generation: u64) {
        self.0.send_if_modified(|state| {
            if generation < state.generation {
                return false;
            }
            let retired = generation == state.generation
                && (state.retired || state.state != AdmissionState::Unbound);
            *state = Admission {
                generation,
                state: AdmissionState::Unbound,
                retired,
                ..*state
            };
            true
        });
    }

    pub(crate) fn bound(&self, generation: u64) {
        self.0.send_if_modified(|state| {
            if state.generation != generation
                || state.retired
                || state.state != AdmissionState::Unbound
            {
                return false;
            }
            state.state = AdmissionState::Pending;
            true
        });
    }

    pub(crate) fn carry_set(&self, generation: u64, complete: bool, cause: Option<RecoverySlot>) {
        let mut failure = None;
        self.0.send_if_modified(|state| {
            if state.generation != generation || state.state != AdmissionState::Pending {
                return false;
            }
            state.state = AdmissionState::Sealed { complete };
            if !complete {
                state.failing_slot = cause;
                state.incomplete_generations = state.incomplete_generations.saturating_add(1);
                failure = Some(*state);
            }
            true
        });
        if let Some(failure) = failure {
            tracing::error!(
                target: "gobby.lifecycle",
                generation,
                failing_slot = failure.failing_slot.map_or("unknown", RecoverySlot::name),
                incomplete_generations = failure.incomplete_generations,
                "worker admission sealed: hook replay barrier is incomplete"
            );
        }
    }

    /// Returns true only for the successful slot that opened the generation.
    pub(crate) fn slot_ok(&self, generation: u64, slot: RecoverySlot) -> bool {
        if !matches!(
            slot,
            RecoverySlot::DeadHandoffResume
                | RecoverySlot::WakeReplayOpen
                | RecoverySlot::CompletionSubscriberRecovery
                | RecoverySlot::PipelineRecovery
        ) {
            return false;
        }
        self.0.send_if_modified(|state| {
            if state.generation != generation
                || state.state != (AdmissionState::Sealed { complete: true })
            {
                return false;
            }
            state.state = AdmissionState::Open;
            state.failing_slot = None;
            state.incomplete_generations = 0;
            true
        })
    }
}

/// The single worker-leg predicate. Paths come from `Uri::path` before any decoding.
pub(crate) fn admit(
    handle: Option<&AdmissionHandle>,
    method: &Method,
    raw_path: &str,
    headers: &HeaderMap,
) -> Result<(), Admission> {
    let Some(snapshot) = handle.map(AdmissionHandle::snapshot) else {
        return Ok(());
    };
    if snapshot.is_open() {
        return Ok(());
    }
    if snapshot.state == AdmissionState::Unbound || headers.contains_key(UPGRADE) {
        return Err(snapshot);
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    if snapshot.state == AdmissionState::Pending
        && *method == Method::POST
        && raw_path == "/api/hooks/execute"
    {
        let mut marker = headers.get_all("x-gobby-hook-replay").iter();
        if marker.next().is_some_and(|value| value.as_bytes() == b"1") && marker.next().is_none() {
            return Ok(());
        }
    }
    Err(snapshot)
}
