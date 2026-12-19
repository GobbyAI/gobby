use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::native::shares_controlling_tty;
use super::*;
use crate::hook_handlers::session_start::admission::StartRowKind;

const PID: u32 = 73;
const BIRTH: f64 = 1_700_000_000.25;

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Bind(Uuid, Uuid),
    Clear(Uuid),
    Scan(Uuid, Uuid, Uuid, u32),
    Expire(Uuid, Option<Uuid>),
    Submit(Uuid),
}

#[derive(Default)]
struct State {
    calls: Vec<Call>,
    outcomes: VecDeque<TerminalBindOutcome>,
    candidates: Vec<Uuid>,
    fail_expiry: Option<Uuid>,
}

#[derive(Clone)]
struct Store {
    state: Arc<Mutex<State>>,
    observed_birth: f64,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            observed_birth: BIRTH,
        }
    }
}

impl TerminalStore for Store {
    fn observe(&self, pid: u32) -> Option<ProcessObservation> {
        (pid == PID).then(|| ProcessObservation {
            birth: birth(self.observed_birth),
            tty: Some("/dev/ttys002".into()),
        })
    }

    fn bind_verified<'a>(
        &'a self,
        row: &'a StartRow,
        terminal: Uuid,
        _proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Bind(row.id, terminal));
            Ok(state
                .outcomes
                .pop_front()
                .unwrap_or(TerminalBindOutcome::Bound))
        })
    }

    fn clear_refused<'a>(
        &'a self,
        row: &'a StartRow,
        _candidate: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.state.lock().unwrap().calls.push(Call::Clear(row.id));
            Ok(())
        })
    }

    fn scan<'a>(
        &'a self,
        row: &'a StartRow,
        limit: u32,
    ) -> BoxFut<'a, Result<Vec<Candidate>, HandlerError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .calls
                .push(Call::Scan(row.id, row.machine_id, row.project_id, limit));
            Ok(state
                .candidates
                .iter()
                .map(|&id| Candidate {
                    id,
                    updated_at: chrono::Utc::now(),
                })
                .collect())
        })
    }

    fn expire_if_reused<'a>(
        &'a self,
        _row: &'a StartRow,
        candidate: Candidate,
        terminal: Option<Uuid>,
        _proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Expire(candidate.id, terminal));
            if state.fail_expiry == Some(candidate.id) {
                return Err(HandlerError::Handler {
                    message: "candidate unavailable".into(),
                });
            }
            Ok(())
        })
    }

    fn record_bound_submit<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.state.lock().unwrap().calls.push(Call::Submit(row.id));
            Ok(())
        })
    }
}

fn birth(created_at: f64) -> ProcessBirthIdentity {
    ProcessBirthIdentity {
        name: "fixture".into(),
        created_at,
    }
}

fn proof() -> LocalCliProof {
    LocalCliProof {
        pid: PID,
        birth: birth(BIRTH),
    }
}

fn row() -> StartRow {
    StartRow {
        id: Uuid::new_v4(),
        external_id: "fixture".into(),
        machine_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        source: gobby_workflows::event::SessionSource::Codex,
        kind: StartRowKind::Terminal,
        status: Some("active".into()),
    }
}

fn context(terminal: Uuid) -> Map<String, Value> {
    json!({"gobby_terminal_id": terminal, "parent_pid": PID})
        .as_object()
        .unwrap()
        .clone()
}

#[test]
fn tty_verification_uses_live_cli_and_shell_observations() {
    let cli = ProcessObservation {
        birth: birth(BIRTH),
        tty: Some("/dev/ttys002".into()),
    };
    let mut shell = ProcessObservation {
        birth: birth(BIRTH - 3.0),
        tty: Some("/dev/ttys002".into()),
    };
    assert!(shares_controlling_tty(&cli, &shell));
    shell.tty = Some("/dev/ttys055".into());
    assert!(!shares_controlling_tty(&cli, &shell));
    shell.tty = None;
    assert!(!shares_controlling_tty(&cli, &shell));
}

#[tokio::test]
async fn verified_bind_accepts_the_candidate() {
    let store = Store::default();
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    let row = row();
    let terminal = Uuid::new_v4();
    let result = owner
        .bind(&row, Some(&context(terminal)), TerminalBindAttempt::Initial)
        .await
        .unwrap();
    assert_eq!(result, TerminalBindOutcome::Bound);
    assert_eq!(
        store.state.lock().unwrap().calls,
        [Call::Bind(row.id, terminal)]
    );
}

#[tokio::test]
async fn absent_or_stale_process_proof_cleans_up_the_refused_candidate() {
    let row = row();
    let terminal = Uuid::new_v4();
    for caller in [None, Some(proof())] {
        let store = Store {
            observed_birth: BIRTH + 2.0,
            ..Store::default()
        };
        let owner = TerminalOwner::new(store.clone(), caller);
        let result = owner
            .bind(&row, Some(&context(terminal)), TerminalBindAttempt::Initial)
            .await
            .unwrap();
        assert_eq!(result, TerminalBindOutcome::NoCandidate);
        assert_eq!(store.state.lock().unwrap().calls, [Call::Clear(row.id)]);
    }
}

#[tokio::test]
async fn missing_or_non_integer_parent_pid_cleans_up_without_retry() {
    let row = row();
    let terminal = Uuid::new_v4();
    for parent in [None, Some(json!("73")), Some(json!(73.0))] {
        let store = Store::default();
        let owner = TerminalOwner::new(store.clone(), Some(proof()));
        let mut current = context(terminal);
        match parent {
            None => {
                current.remove("parent_pid");
            }
            Some(value) => {
                current.insert("parent_pid".into(), value);
            }
        }
        let result = owner
            .bind(&row, Some(&current), TerminalBindAttempt::Initial)
            .await
            .unwrap();
        assert_eq!(result, TerminalBindOutcome::NoCandidate);
        assert_eq!(store.state.lock().unwrap().calls, [Call::Clear(row.id)]);
    }
}

#[tokio::test]
async fn unverifiable_terminal_row_cleans_up_after_the_guarded_bind() {
    let store = Store::default();
    store
        .state
        .lock()
        .unwrap()
        .outcomes
        .push_back(TerminalBindOutcome::NoCandidate);
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    let row = row();
    let terminal = Uuid::new_v4();
    let result = owner
        .bind(&row, Some(&context(terminal)), TerminalBindAttempt::Initial)
        .await
        .unwrap();
    assert_eq!(result, TerminalBindOutcome::NoCandidate);
    assert_eq!(
        store.state.lock().unwrap().calls,
        [Call::Bind(row.id, terminal), Call::Clear(row.id)]
    );
}

#[tokio::test]
async fn held_terminal_remains_distinct_and_can_retry_after_expiry() {
    let store = Store::default();
    let row = row();
    let stale = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let current = context(terminal);
    {
        let mut state = store.state.lock().unwrap();
        state.outcomes.push_back(TerminalBindOutcome::HeldByAnother);
        state.candidates.push(stale);
    }
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    let initial = owner
        .bind(&row, Some(&current), TerminalBindAttempt::Initial)
        .await
        .unwrap();
    assert_eq!(initial, TerminalBindOutcome::HeldByAnother);
    owner
        .expire_stale(&row, Some(&current), initial)
        .await
        .unwrap();
    let retry = owner
        .bind(&row, Some(&current), TerminalBindAttempt::RetryAfterExpiry)
        .await
        .unwrap();
    assert_eq!(retry, TerminalBindOutcome::Bound);
    assert_eq!(
        store.state.lock().unwrap().calls,
        [
            Call::Bind(row.id, terminal),
            Call::Scan(row.id, row.machine_id, row.project_id, 200),
            Call::Expire(stale, Some(terminal)),
            Call::Bind(row.id, terminal),
        ]
    );
}

#[tokio::test]
async fn expiry_without_terminal_id_still_uses_verified_process_and_continues_after_error() {
    let row = row();
    let store = Store::default();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    {
        let mut state = store.state.lock().unwrap();
        state.candidates.extend([first, second]);
        state.fail_expiry = Some(first);
    }
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    owner
        .expire_stale(&row, None, TerminalBindOutcome::NoCandidate)
        .await
        .unwrap();
    assert_eq!(
        store.state.lock().unwrap().calls,
        [
            Call::Scan(row.id, row.machine_id, row.project_id, 200),
            Call::Expire(first, None),
            Call::Expire(second, None),
        ]
    );
}

#[tokio::test]
async fn expiry_does_not_scan_without_current_process_proof() {
    let row = row();
    let store = Store::default();
    let current = context(Uuid::new_v4());
    let owner = TerminalOwner::new(store.clone(), None);
    owner
        .expire_stale(&row, Some(&current), TerminalBindOutcome::NoCandidate)
        .await
        .unwrap();
    assert!(store.state.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn refused_terminal_id_is_not_a_reuse_authority() {
    let row = row();
    let store = Store::default();
    let candidate = Uuid::new_v4();
    let mut current = context(Uuid::new_v4());
    current.insert("tty".into(), json!("/dev/ttys055"));
    store.state.lock().unwrap().candidates.push(candidate);
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    owner
        .expire_stale(&row, Some(&current), TerminalBindOutcome::NoCandidate)
        .await
        .unwrap();
    assert_eq!(
        store.state.lock().unwrap().calls,
        [
            Call::Scan(row.id, row.machine_id, row.project_id, 200),
            Call::Expire(candidate, None),
        ]
    );
}

#[tokio::test]
async fn clear_submit_resolves_the_admitted_row() {
    let row = row();
    let store = Store::default();
    let owner = TerminalOwner::new(store.clone(), Some(proof()));
    owner.record_clear_submit(&row).await.unwrap();
    assert_eq!(store.state.lock().unwrap().calls, [Call::Submit(row.id)]);
}
