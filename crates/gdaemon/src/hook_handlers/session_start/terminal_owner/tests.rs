use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_terminals::composer_ledger::{
    ComposerLedger, ComposerRead, Edit, EditSummary, HostEvent, InputEffect,
};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::Instant;

use super::native::{BoundComposer, SubmitStep, clear_submit, shares_controlling_tty};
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

const COMPOSER: Uuid = Uuid::from_u128(0xff);

#[derive(Default)]
struct ComposerFixture {
    ledger: AsyncMutex<ComposerLedger>,
    changed: Notify,
    records: AtomicUsize,
}

impl ComposerFixture {
    async fn begin_stream(&self, tracked: bool) {
        let id = if tracked {
            COMPOSER.to_string()
        } else {
            "other".into()
        };
        self.ledger.lock().await.record_spawn(&id, "epoch");
    }

    async fn input(&self, seq: u64, edit: Edit) {
        self.ledger.lock().await.observe_host_event(
            "epoch",
            seq,
            HostEvent::Input {
                terminal_id: &COMPOSER.to_string(),
                effect: InputEffect::Edit,
                interrupt: false,
                submit: Some(edit == Edit::Submit),
                edits: EditSummary::Known(&[edit]),
            },
            None,
            seq as f64,
        );
        self.changed.notify_waiters();
    }

    async fn clear(&self, bound: Option<BoundComposer>) {
        clear_submit(&self.ledger, &self.changed, bound, async |step| {
            self.records.fetch_add(1, Ordering::Relaxed);
            self.ledger
                .lock()
                .await
                .record_submit(&COMPOSER.to_string(), matches!(step, SubmitStep::Adopt));
            Ok(true)
        })
        .await
        .unwrap();
    }

    async fn read(&self) -> ComposerRead {
        self.ledger.lock().await.read(&COMPOSER.to_string())
    }
}

#[tokio::test(start_paused = true)]
async fn observed_enter_finishes_immediately_and_preserves_later_input() {
    let fixture = ComposerFixture::default();
    fixture.begin_stream(true).await;
    fixture.input(1, Edit::Insert(3)).await;
    fixture.input(2, Edit::Submit).await;
    fixture.input(3, Edit::Insert(2)).await;
    let start = Instant::now();
    fixture
        .clear(Some(BoundComposer {
            id: COMPOSER,
            native: true,
        }))
        .await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(fixture.records.load(Ordering::Relaxed), 1);
    assert!(matches!(fixture.read().await, ComposerRead::Draft { .. }));
}

#[tokio::test(start_paused = true)]
async fn native_clear_observes_enter_during_the_wait_for_tracked_and_new_seats() {
    for tracked in [true, false] {
        let fixture = Arc::new(ComposerFixture::default());
        fixture.begin_stream(tracked).await;
        let task = tokio::spawn({
            let fixture = fixture.clone();
            async move {
                fixture
                    .clear(Some(BoundComposer {
                        id: COMPOSER,
                        native: true,
                    }))
                    .await
            }
        });
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "native clear must await input");
        assert_eq!(
            fixture.records.load(Ordering::Relaxed),
            usize::from(!tracked)
        );
        fixture.input(1, Edit::Insert(3)).await;
        fixture.input(2, Edit::Submit).await;
        let enter = Instant::now();
        task.await.unwrap();
        assert_eq!(enter.elapsed(), Duration::ZERO);
        assert_eq!(fixture.read().await, ComposerRead::Empty);
    }
}

#[tokio::test(start_paused = true)]
async fn native_clear_times_out_without_credit_for_future_input() {
    let fixture = ComposerFixture::default();
    fixture.begin_stream(true).await;
    let start = Instant::now();
    fixture
        .clear(Some(BoundComposer {
            id: COMPOSER,
            native: true,
        }))
        .await;
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    fixture.input(1, Edit::Insert(3)).await;
    assert!(matches!(fixture.read().await, ComposerRead::Draft { .. }));
}

#[tokio::test(start_paused = true)]
async fn clear_without_native_stream_does_not_adopt_or_wait() {
    let fixture = ComposerFixture::default();
    fixture.begin_stream(false).await;
    let start = Instant::now();
    fixture.clear(None).await;
    assert_eq!(fixture.records.load(Ordering::Relaxed), 0);
    fixture
        .clear(Some(BoundComposer {
            id: COMPOSER,
            native: false,
        }))
        .await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(fixture.records.load(Ordering::Relaxed), 1);
    assert_eq!(
        fixture.read().await,
        ComposerRead::Blocked(gobby_terminals::composer_ledger::BlockReason::Untracked)
    );
}
