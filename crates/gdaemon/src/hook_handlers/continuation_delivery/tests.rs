use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{PoolSettings, TransactionError},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_terminals::{
    leases::Registry,
    repository::{Backend, Ownership},
    write::{Kind, Origin, Runtime, Runtimes, Step, WriteFailure},
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::SessionSource;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use super::super::compact_continuation::ContinuationError;
use super::*;

mod compact_controls;

const SESSION: Uuid = Uuid::from_u128(1);
const PROMPT: &str = "Read your compact handoff and continue.";
const COMMAND: &str = "/compact exact fixture guidance";

#[derive(Debug, PartialEq, Eq)]
enum Operation {
    Acknowledge,
    Drain,
    Enter,
    Paste,
}

#[derive(Clone, Copy)]
struct PromptHook {
    text: &'static str,
    order: u64,
}

struct Script {
    pane_live: bool,
    lose_pane_after_paste: bool,
    status: &'static str,
    generation: i64,
    turn_unreadable: bool,
    newer_on_second_read: bool,
    reads: usize,
    has_wait: bool,
    wait_after_drain: bool,
    composer: ComposerRead,
    enter_result: TerminalWrite,
    confirm_from_enter: bool,
    submit_order: u64,
    hook_on_paste: Option<PromptHook>,
    hook_on_submit: Option<PromptHook>,
    observed_hook: Option<(PromptHook, i64)>,
    operations: Vec<Operation>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            pane_live: true,
            lose_pane_after_paste: false,
            status: "awaiting_handoff",
            generation: 0,
            turn_unreadable: false,
            newer_on_second_read: false,
            reads: 0,
            has_wait: false,
            wait_after_drain: false,
            composer: ComposerRead::Empty,
            enter_result: TerminalWrite::Delivered,
            confirm_from_enter: false,
            submit_order: 1,
            hook_on_paste: None,
            hook_on_submit: None,
            observed_hook: None,
            operations: Vec::new(),
        }
    }
}

struct TestHost {
    script: Mutex<Script>,
    lock: Arc<AsyncMutex<()>>,
    pasted: Notify,
}

impl TestHost {
    fn new(script: Script) -> Self {
        Self {
            script: Mutex::new(script),
            lock: Arc::new(AsyncMutex::new(())),
            pasted: Notify::new(),
        }
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        self.script.lock().expect("test script lock")
    }
}

impl ContinuationHost for &TestHost {
    fn turn<'a>(&'a self, target: &'a Target) -> BoxFut<'a, Effect<Option<TurnState>>> {
        Box::pin(async move {
            let mut script = self.script();
            if script.turn_unreadable {
                return Err(ContinuationError::Unavailable("fixture turn read"));
            }
            script.reads += 1;
            if script.newer_on_second_read && script.reads == 2 {
                script.generation += 1;
            }
            Ok(
                (script.pane_live && target.session_id == SESSION).then(|| TurnState {
                    status: script.status.into(),
                    generation: script.generation,
                    has_input_or_approval_wait: script.has_wait,
                }),
            )
        })
    }

    fn acquire<'a>(
        &'a self,
        target: &'a Target,
        baseline: Option<i64>,
    ) -> BoxFut<'a, Effect<Option<Box<dyn ComposerAttempt + 'a>>>> {
        Box::pin(async move {
            let lock = self.lock.clone().lock_owned().await;
            if !self.script().pane_live || target.session_id != SESSION {
                return Ok(None);
            }
            let attempt: Box<dyn ComposerAttempt + 'a> = Box::new(Attempt {
                host: self,
                target,
                baseline,
                _lock: lock,
            });
            Ok(Some(attempt))
        })
    }
}

struct Attempt<'a> {
    host: &'a TestHost,
    target: &'a Target,
    baseline: Option<i64>,
    _lock: OwnedMutexGuard<()>,
}

struct Receipt<'a> {
    host: &'a TestHost,
    prompt: &'a str,
    armed_at: Mutex<Option<u64>>,
}

impl PromptReceipt for Receipt<'_> {
    fn arm(&self) {
        let order = self.host.script().submit_order;
        self.armed_at.lock().unwrap().get_or_insert(order);
    }

    fn confirmed_generation(&self) -> Option<i64> {
        let armed_at = (*self.armed_at.lock().unwrap())?;
        let (hook, generation) = self.host.script().observed_hook?;
        (hook.order > armed_at && hook.text == self.prompt).then_some(generation)
    }
}

impl ComposerAttempt for Attempt<'_> {
    fn writable(&self) -> BoxFut<'_, bool> {
        Box::pin(async move {
            matches!(self.turn().await, Ok(Some(turn))
                if turn.writable() && Some(turn.generation) == self.baseline)
        })
    }

    fn turn(&self) -> BoxFut<'_, Effect<Option<TurnState>>> {
        self.host.turn(self.target)
    }

    fn watch_prompt<'a>(
        &'a self,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>> {
        Box::pin(async move {
            let receipt: Box<dyn PromptReceipt + 'a> = Box::new(Receipt {
                host: self.host,
                prompt,
                armed_at: Mutex::new(None),
            });
            Ok(receipt)
        })
    }

    fn acknowledge_command(&self, command: &'static str) -> BoxFut<'_, Effect<bool>> {
        Box::pin(async move {
            let mut script = self.host.script();
            if matches!(&script.composer, ComposerRead::Held { text: Some(text), .. } if text == command)
            {
                script.operations.push(Operation::Acknowledge);
                script.composer = ComposerRead::Empty;
            }
            Ok(script.pane_live)
        })
    }

    fn read(&self) -> BoxFut<'_, Effect<ComposerRead>> {
        Box::pin(async { Ok(self.host.script().composer.clone()) })
    }

    fn wipe_initial<'a>(
        &'a self,
        prompt: &'a str,
        observed: ComposerRead,
    ) -> BoxFut<'a, Effect<bool>> {
        self.drain(prompt, observed)
    }

    fn drain<'a>(&'a self, _prompt: &'a str, observed: ComposerRead) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move {
            let mut script = self.host.script();
            if script.composer != observed || !matches!(observed, ComposerRead::Held { .. }) {
                return Ok(false);
            }
            script.operations.push(Operation::Drain);
            script.composer = ComposerRead::Empty;
            script.has_wait = script.has_wait || script.wait_after_drain;
            Ok(true)
        })
    }

    fn prove_empty(&self) -> BoxFut<'_, Effect<bool>> {
        Box::pin(async { Ok(self.host.script().composer == ComposerRead::Empty) })
    }

    fn type_and_submit<'a>(
        &'a self,
        prompt: &'a str,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>> {
        Box::pin(async move {
            let admit_enter = {
                let mut script = self.host.script();
                assert_eq!(prompt, PROMPT);
                assert_eq!(script.composer, ComposerRead::Empty);
                script.operations.push(Operation::Paste);
                if script.lose_pane_after_paste {
                    script.pane_live = false;
                }
                if let Some(hook) = script.hook_on_paste.take() {
                    script.generation += 1;
                    script.observed_hook = Some((hook, script.generation));
                }
                script.pane_live && script.observed_hook.is_none()
            };
            if admit_enter {
                receipt.arm();
                let mut script = self.host.script();
                if let Some(hook) = script.hook_on_submit.take() {
                    script.generation += 1;
                    script.observed_hook = Some((hook, script.generation));
                }
            }
            self.host.pasted.notify_one();
            Ok(if admit_enter {
                TerminalWrite::Delivered
            } else {
                TerminalWrite::Uncertain
            })
        })
    }

    fn enter<'a>(
        &'a self,
        _prompt: &'a str,
        observed: ComposerRead,
        receipt: &'a dyn PromptReceipt,
    ) -> BoxFut<'a, Effect<TerminalWrite>> {
        Box::pin(async move {
            receipt.arm();
            let mut script = self.host.script();
            assert_eq!(script.composer, observed);
            script.operations.push(Operation::Enter);
            if script.enter_result == TerminalWrite::Delivered {
                script.composer = ComposerRead::Empty;
                if script.confirm_from_enter {
                    script.generation += 1;
                    let hook = PromptHook {
                        text: PROMPT,
                        order: script.submit_order + 1,
                    };
                    script.observed_hook = Some((hook, script.generation));
                }
            }
            Ok(script.enter_result)
        })
    }
}

fn target() -> Target {
    Target {
        session_id: SESSION,
        external_id: SESSION.to_string(),
        scope: HookMutationScope {
            project_id: Uuid::from_u128(721),
            machine_id: Uuid::from_u128(3),
        },
        source: SessionSource::Claude,
        compact: true,
    }
}

fn held(text: &str) -> ComposerRead {
    ComposerRead::Held {
        text: Some(text.into()),
        unsubmitted: true,
    }
}

#[tokio::test]
async fn acknowledge_only_the_exact_daemon_command() {
    let host = TestHost::new(Script {
        composer: held(COMMAND),
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);
    let target = target();

    assert!(
        delivery
            .acknowledge_command(&target, COMMAND)
            .await
            .unwrap()
    );
    assert_eq!(host.script().operations, [Operation::Acknowledge]);
    assert_eq!(host.script().composer, ComposerRead::Empty);

    for composer in [
        held("different daemon text"),
        ComposerRead::Draft { cursor_only: false },
    ] {
        host.script().composer = composer.clone();
        assert!(
            delivery
                .acknowledge_command(&target, COMMAND)
                .await
                .unwrap()
        );
        assert_eq!(host.script().composer, composer);
        assert_eq!(host.script().operations, [Operation::Acknowledge]);
    }

    host.script().pane_live = false;
    assert!(
        !delivery
            .acknowledge_command(&target, COMMAND)
            .await
            .unwrap()
    );
    assert_eq!(host.script().operations, [Operation::Acknowledge]);
}

#[tokio::test(start_paused = true)]
async fn turn_refusals_leave_composer_untouched() {
    for script in [
        Script {
            pane_live: false,
            ..Script::default()
        },
        Script {
            status: "completed",
            ..Script::default()
        },
        Script {
            status: "awaiting_input",
            ..Script::default()
        },
        Script {
            status: "awaiting_approval",
            composer: ComposerRead::Draft { cursor_only: false },
            ..Script::default()
        },
        Script {
            status: "interrupted",
            ..Script::default()
        },
        Script {
            status: "active",
            has_wait: true,
            ..Script::default()
        },
        Script {
            turn_unreadable: true,
            ..Script::default()
        },
        Script {
            newer_on_second_read: true,
            ..Script::default()
        },
        Script {
            composer: ComposerRead::Blocked(
                gobby_terminals::composer_ledger::BlockReason::Untracked,
            ),
            ..Script::default()
        },
    ] {
        let host = TestHost::new(script);
        let delivery = ContinuationDelivery::new(&host);
        assert_eq!(
            delivery.submit(&target(), PROMPT).await.unwrap(),
            TypedDelivery::NotSent
        );
        assert!(host.script().operations.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn stale_daemon_drain_rechecks_turn_before_paste() {
    let host = TestHost::new(Script {
        composer: held("old daemon text"),
        wait_after_drain: true,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::NotSent
    );
    assert_eq!(host.script().operations, [Operation::Drain]);
}

#[tokio::test(start_paused = true)]
async fn exact_held_prompt_confirms_with_enter_without_retyping() {
    let host = TestHost::new(Script {
        composer: held(PROMPT),
        confirm_from_enter: true,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::ConfirmedBeforeAgent
    );
    assert_eq!(host.script().operations, [Operation::Enter]);
}

#[tokio::test(start_paused = true)]
async fn uncertain_enter_preserves_the_pending_prompt() {
    let host = TestHost::new(Script {
        composer: held(PROMPT),
        enter_result: TerminalWrite::Uncertain,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().composer, held(PROMPT));
    assert_eq!(
        host.script().operations,
        [Operation::Enter, Operation::Enter, Operation::Enter]
    );
}

#[tokio::test(start_paused = true)]
async fn owned_continuation_does_not_repeat_an_uncertain_enter() {
    let host = TestHost::new(Script {
        composer: held(PROMPT),
        enter_result: TerminalWrite::Uncertain,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit_once(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().composer, held(PROMPT));
    assert_eq!(host.script().operations, [Operation::Enter]);
}

#[tokio::test(start_paused = true)]
async fn retry_enter_confirms_before_any_second_paste() {
    let host = TestHost::new(Script {
        confirm_from_enter: true,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);
    let started = Instant::now();

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::ConfirmedBeforeAgent
    );
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(
        host.script().operations,
        [Operation::Paste, Operation::Enter]
    );
}

#[tokio::test(start_paused = true)]
async fn agy_defers_while_held_and_never_retries_an_ambiguous_write() {
    let target = Target {
        source: SessionSource::Agy,
        ..target()
    };
    let host = TestHost::new(Script {
        has_wait: true,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);
    assert_eq!(
        delivery.submit(&target, PROMPT).await.unwrap(),
        TypedDelivery::Deferred
    );
    assert!(host.script().operations.is_empty());

    host.script().has_wait = false;
    assert_eq!(
        delivery.submit(&target, PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().operations, [Operation::Paste]);
}

#[tokio::test(start_paused = true)]
async fn screen_success_alone_exhausts_bounded_confirmation_windows() {
    let host = TestHost::new(Script::default());
    let delivery = ContinuationDelivery::new(&host);
    let started = Instant::now();

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(started.elapsed(), Duration::from_secs(25));
    assert_eq!(
        host.script().operations,
        [
            Operation::Paste,
            Operation::Enter,
            Operation::Paste,
            Operation::Enter,
            Operation::Paste
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_different_prompt_stops_typing_without_confirming() {
    let host = TestHost::new(Script {
        hook_on_paste: Some(PromptHook {
            text: "An operator's different prompt",
            order: 2,
        }),
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().operations, [Operation::Paste]);
}

#[tokio::test(start_paused = true)]
async fn a_matching_hook_observed_late_cannot_confirm_an_earlier_event() {
    let host = TestHost::new(Script {
        hook_on_submit: Some(PromptHook {
            text: PROMPT,
            order: 0,
        }),
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().operations, [Operation::Paste]);
}

#[tokio::test(start_paused = true)]
async fn a_replaced_pane_cannot_receive_a_retry() {
    let host = TestHost::new(Script {
        lose_pane_after_paste: true,
        ..Script::default()
    });
    let delivery = ContinuationDelivery::new(&host);

    assert_eq!(
        delivery.submit(&target(), PROMPT).await.unwrap(),
        TypedDelivery::SubmittedUnconfirmed
    );
    assert_eq!(host.script().operations, [Operation::Paste]);
}

#[tokio::test(start_paused = true)]
async fn dropping_confirmation_releases_the_same_composer_lock() {
    let host = TestHost::new(Script::default());
    let delivery = ContinuationDelivery::new(&host);
    let target = target();
    let mut submit = delivery.submit(&target, PROMPT);

    tokio::select! {
        biased;
        result = &mut submit => panic!("confirmation exited before holding the lock: {result:?}"),
        () = host.pasted.notified() => {}
    }
    assert!(host.lock.try_lock().is_err());
    drop(submit);
    assert!(host.lock.try_lock().is_ok());
    assert_eq!(host.script().operations, [Operation::Paste]);
}

const NATIVE_ID: Uuid = Uuid::from_u128(4);
const NATIVE_USER: Uuid = Uuid::from_u128(5);
const NATIVE_EPOCH: &str = "continuation-test-epoch";

#[derive(Clone, Copy, Eq, PartialEq)]
enum NativeMode {
    Confirm,
    ReplaceComposer {
        reason: Option<BlockReason>,
        wipe: NativeWipe,
    },
    SwallowFirstEnter,
    MatchingHookDuringPaste,
    ReplacePaneAfterReceipt,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum NativeWipe {
    Clears,
    RefusePaneOnceAfter(usize),
    KeepsDraft,
    ApprovalAfterFirstRound,
}

struct NativeScript {
    pool: Arc<Pool>,
    ledger: Arc<AsyncMutex<ComposerLedger>>,
    mode: NativeMode,
    writes: Mutex<Vec<Kind>>,
    frame: Mutex<Option<String>>,
    wipe_started: Mutex<Option<std::time::Instant>>,
    refuse_at: Mutex<Option<usize>>,
    armed: AtomicBool,
    receipts: PromptReceiptBook,
}

impl NativeScript {
    async fn publish_matching_turn(&self, terminal: &Terminal) {
        write_attention(
            &self.pool,
            json!({
                "turn_lifecycle": { "generation": 1, "outstanding_wait_tokens": [] }
            }),
        )
        .await
        .expect("fixture admitted turn committed");
        assert_eq!(
            self.receipts
                .publish(SESSION, terminal, PROMPT, Utc::now(), 1),
            self.armed.load(Ordering::SeqCst)
        );
    }

    async fn replace_pane(&self) -> Result<u64, TransactionError> {
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
                    &[&NATIVE_ID],
                )
                .await
            })
            .await
    }
}

impl Runtime for NativeScript {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<WriteDelivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id, NATIVE_ID);
            let (first_enter, write_count) = {
                let mut writes = self.writes.lock().unwrap();
                let first = !writes.contains(&Kind::Key);
                writes.push(step.kind);
                (first, writes.len())
            };
            assert!(
                self.ledger
                    .lock()
                    .await
                    .observe_write(&NATIVE_ID.to_string(), Origin::Daemon, step, true, 0.0,)
                    .is_none()
            );
            match step.kind {
                Kind::Text => {
                    assert_eq!(step.payload, PROMPT);
                    if let NativeMode::ReplaceComposer { reason, .. } = self.mode {
                        assert!(self.frame.lock().unwrap().is_none());
                        let started = self.wipe_started.lock().unwrap().take().unwrap();
                        tracing::info!(
                            ?reason,
                            erase_keys = write_count - 1,
                            elapsed_seconds = started.elapsed().as_secs_f64(),
                            "erase and empty proof"
                        );
                    }
                    *self.frame.lock().unwrap() = Some(step.payload.clone());
                    if self.mode == NativeMode::MatchingHookDuringPaste {
                        self.publish_matching_turn(terminal).await;
                    }
                }
                Kind::Key if step.payload != "enter" => {
                    let NativeMode::ReplaceComposer { wipe, .. } = self.mode else {
                        panic!("unexpected erase key {}", step.payload);
                    };
                    assert!(!self.armed.load(Ordering::SeqCst));
                    if first_enter {
                        *self.wipe_started.lock().unwrap() = Some(std::time::Instant::now());
                    }
                    if wipe == NativeWipe::ApprovalAfterFirstRound && write_count == 33 {
                        write_attention(
                            &self.pool,
                            json!({ "turn_lifecycle": {
                                "generation": 0,
                                "outstanding_wait_tokens": [{"token": "fixture", "kind": "approval"}]
                            }}),
                        )
                        .await
                        .expect("publish approval wait during the wipe");
                    }
                    if matches!(
                        wipe,
                        NativeWipe::KeepsDraft | NativeWipe::ApprovalAfterFirstRound
                    ) {
                        return Ok(WriteDelivery::Delivered);
                    }
                    let mut frame = self.frame.lock().unwrap();
                    if let Some(text) = frame.as_mut() {
                        match step.payload.as_str() {
                            "backspace" => {
                                text.pop();
                            }
                            "ctrl_u" => {
                                text.truncate(text.rfind('\n').map_or(0, |index| index + 1))
                            }
                            "insert" | "delete" | "ctrl_k" => {}
                            other => panic!("unexpected erase key {other}"),
                        }
                        if text.is_empty() {
                            *frame = None;
                        }
                    }
                }
                Kind::Key => {
                    assert_eq!(step.payload, "enter");
                    assert!(self.armed.load(Ordering::SeqCst));
                    if !(self.mode == NativeMode::SwallowFirstEnter && first_enter) {
                        *self.frame.lock().unwrap() = None;
                        self.ledger
                            .lock()
                            .await
                            .record_submit(&NATIVE_ID.to_string(), true);
                        self.publish_matching_turn(terminal).await;
                        if self.mode == NativeMode::ReplacePaneAfterReceipt {
                            let updated =
                                self.replace_pane().await.expect("replace published pane");
                            assert_eq!(updated, 1);
                        }
                    }
                }
                other => panic!("unexpected continuation write {other:?}"),
            }
            Ok(WriteDelivery::Delivered)
        })
    }
}

impl ComposerProbe for NativeScript {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ComposerState> {
        Box::pin(async {
            // During an erase redraw the screen can temporarily lose its composer frame.
            if matches!(self.mode, NativeMode::ReplaceComposer { .. })
                && (1..16).contains(&self.writes.lock().unwrap().len())
            {
                return ComposerState::Unreadable;
            }
            self.frame
                .lock()
                .unwrap()
                .clone()
                .map_or(ComposerState::Empty, ComposerState::Draft)
        })
    }
}

impl VerifiedLocalPane for NativeScript {
    fn terminal_id(&self) -> Uuid {
        NATIVE_ID
    }

    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool> {
        Box::pin(async {
            terminal.host_epoch.as_deref() == Some(NATIVE_EPOCH)
                && *self.refuse_at.lock().unwrap() != Some(self.writes.lock().unwrap().len())
        })
    }
}

struct NativeReceipt<'a> {
    script: &'a NativeScript,
    receipt: Box<dyn PromptReceipt + 'a>,
}

impl PromptReceipt for NativeReceipt<'_> {
    fn arm(&self) {
        self.receipt.arm();
        self.script.armed.store(true, Ordering::SeqCst);
    }

    fn confirmed_generation(&self) -> Option<i64> {
        self.receipt.confirmed_generation()
    }
}

impl Drop for NativeReceipt<'_> {
    fn drop(&mut self) {
        self.script.armed.store(false, Ordering::SeqCst);
    }
}

impl PromptReceipts for NativeScript {
    fn watch<'a>(
        &'a self,
        target: &'a Target,
        terminal: &'a Terminal,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>> {
        Box::pin(async move {
            assert_eq!(target.session_id, SESSION);
            assert_eq!(terminal.id, NATIVE_ID);
            assert_eq!(prompt, PROMPT);
            let receipt: Box<dyn PromptReceipt + 'a> = Box::new(NativeReceipt {
                script: self,
                receipt: self.receipts.watch(target, terminal, prompt).await?,
            });
            Ok(receipt)
        })
    }
}

fn native_terminal(target: &Target) -> Terminal {
    let now = chrono::Utc::now();
    Terminal {
        id: NATIVE_ID,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: Some("continuation-delivery-fixture".into()),
        machine_id: target.scope.machine_id,
        project_id: target.scope.project_id,
        session_id: Some(target.session_id),
        agent_run_id: None,
        locator: Some(json!({ "host_terminal_id": NATIVE_ID })),
        locator_key: Some(format!("native:{NATIVE_EPOCH}:{NATIVE_ID}")),
        title: None,
        host_epoch: Some(NATIVE_EPOCH.into()),
        rows: None,
        cols: None,
        attempt_generation: 1,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: Some(now),
    }
}

#[cfg(unix)]
mod native_pane {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    use gobby_core::process_identity::process_birth_identity;

    use super::*;
    use crate::hook_handlers::session_start::terminal_owner::native::{
        Verification, verify_terminal,
    };

    struct ChildSession {
        child: Child,
        _controller: Option<OwnedFd>,
        host_stamp: f64,
    }

    impl ChildSession {
        fn spawn(with_tty: bool) -> io::Result<Self> {
            let mut command = Command::new("/bin/sleep");
            command
                .arg("120")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let controller = if with_tty {
                let (master, slave) = open_pty()?;
                command.stdin(Stdio::from(slave));
                Some(master)
            } else {
                command.stdin(Stdio::null());
                None
            };
            // SAFETY: the child only sets its session and controlling terminal;
            // neither call accesses the parent's memory or locks.
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if with_tty && libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn()?;
            let host_stamp = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
            Ok(Self {
                child,
                _controller: controller,
                host_stamp,
            })
        }

        fn proof(&self) -> anyhow::Result<LocalCliProof> {
            let pid = self.child.id();
            let birth = process_birth_identity(pid)
                .ok_or_else(|| anyhow::anyhow!("fixture child has no process birth"))?;
            Ok(LocalCliProof { pid, birth })
        }

        fn terminal(&self) -> Terminal {
            let mut terminal = native_terminal(&target());
            terminal.process =
                Some(json!({"pgid": self.child.id(), "start_time": self.host_stamp}));
            terminal
        }
    }

    impl Drop for ChildSession {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: the descriptors are output parameters and the optional pointers may be null.
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty succeeded and both file descriptors are newly owned.
        let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&pair.0, &pair.1] {
            // SAFETY: fd is live and the flag argument matches F_SETFD.
            if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(pair)
    }

    fn pane(proof: LocalCliProof) -> NativeLocalPane {
        NativeLocalPane {
            terminal_id: NATIVE_ID,
            proof,
        }
    }

    #[tokio::test]
    async fn verifies_current_local_pane() -> anyhow::Result<()> {
        let child = ChildSession::spawn(true)?;
        let proof = child.proof()?;
        let terminal = child.terminal();
        assert!(matches!(
            verify_terminal(&proof, &terminal).await,
            Verification::Verified
        ));
        assert!(pane(proof).still_current(&terminal).await);
        Ok(())
    }

    #[tokio::test]
    async fn refuses_replaced_cli_birth() -> anyhow::Result<()> {
        let child = ChildSession::spawn(true)?;
        let mut proof = child.proof()?;
        proof.birth.created_at -= 3.0;
        let terminal = child.terminal();
        assert!(matches!(
            verify_terminal(&proof, &terminal).await,
            Verification::Unavailable
        ));
        assert!(!pane(proof).still_current(&terminal).await);
        Ok(())
    }

    #[tokio::test]
    async fn refuses_cli_on_different_tty() -> anyhow::Result<()> {
        let shell = ChildSession::spawn(true)?;
        let cli = ChildSession::spawn(true)?;
        let proof = cli.proof()?;
        let terminal = shell.terminal();
        assert!(matches!(
            verify_terminal(&proof, &terminal).await,
            Verification::Refused
        ));
        assert!(!pane(proof).still_current(&terminal).await);
        Ok(())
    }

    #[tokio::test]
    async fn refuses_cli_without_controlling_tty() -> anyhow::Result<()> {
        let shell = ChildSession::spawn(true)?;
        let cli = ChildSession::spawn(false)?;
        let proof = cli.proof()?;
        let terminal = shell.terminal();
        assert!(matches!(
            verify_terminal(&proof, &terminal).await,
            Verification::Unavailable
        ));
        assert!(!pane(proof).still_current(&terminal).await);
        Ok(())
    }

    #[tokio::test]
    async fn refuses_replaced_shell_birth() -> anyhow::Result<()> {
        let child = ChildSession::spawn(true)?;
        let proof = child.proof()?;
        let mut terminal = child.terminal();
        terminal.process =
            Some(json!({"pgid": child.child.id(), "start_time": child.host_stamp - 3.0}));
        assert!(matches!(
            verify_terminal(&proof, &terminal).await,
            Verification::Refused
        ));
        assert!(!pane(proof).still_current(&terminal).await);
        Ok(())
    }
}

#[tokio::test]
async fn continuation_receipt_accepts_only_a_matching_event_after_enter() -> anyhow::Result<()> {
    let target = target();
    let terminal = native_terminal(&target);
    let book = PromptReceiptBook::default();
    let receipt = book.watch(&target, &terminal, PROMPT).await?;
    let before_enter = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
    let after_enter = chrono::Utc::now() + chrono::Duration::seconds(30);

    assert!(!book.publish(SESSION, &terminal, PROMPT, after_enter, 2));
    receipt.arm();
    assert!(!book.publish(SESSION, &terminal, PROMPT, before_enter, 2));
    assert!(!book.publish(SESSION, &terminal, "different", after_enter, 2));
    assert!(!book.publish(Uuid::nil(), &terminal, PROMPT, after_enter, 2));

    let mut replacement = native_terminal(&target);
    replacement.attempt_generation += 1;
    assert!(!book.publish(SESSION, &replacement, PROMPT, after_enter, 2));
    assert_eq!(receipt.confirmed_generation(), None);
    assert!(book.publish(SESSION, &terminal, PROMPT, after_enter, 2));
    assert!(!book.publish(SESSION, &terminal, PROMPT, after_enter, 3));
    assert_eq!(receipt.confirmed_generation(), Some(2));
    Ok(())
}

#[tokio::test]
async fn continuation_receipt_retires_without_replaying_to_the_next_attempt() -> anyhow::Result<()>
{
    let target = target();
    let terminal = native_terminal(&target);
    let book = PromptReceiptBook::default();
    let event_time = chrono::Utc::now() + chrono::Duration::seconds(30);
    assert!(!book.publish(SESSION, &terminal, PROMPT, event_time, 5));

    let cancelled = book.watch(&target, &terminal, PROMPT).await?;
    cancelled.arm();
    drop(cancelled);
    assert!(!book.publish(SESSION, &terminal, PROMPT, event_time, 5));

    let replacement = book.watch(&target, &terminal, PROMPT).await?;
    assert_eq!(replacement.confirmed_generation(), None);
    replacement.arm();
    assert!(book.publish(SESSION, &terminal, PROMPT, event_time, 6));
    assert_eq!(replacement.confirmed_generation(), Some(6));
    Ok(())
}

fn with_native<T>(test: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let pool = Arc::new(Pool::build(db.url(), PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-continuation-delivery-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        })?);
        let target = target();
        let terminal = native_terminal(&target);
        pool.transaction(None, async |tx| {
            tx.execute("INSERT INTO users(id,email,name,password_hash) VALUES ($1,'delivery@example.invalid','Fixture','unused')", &[&NATIVE_USER]).await?;
            tx.execute("INSERT INTO machines(id,owner_user_id) VALUES ($1,$2)", &[&target.scope.machine_id, &NATIVE_USER]).await?;
            tx.execute("INSERT INTO projects(id,name) VALUES ($1,'fixture')", &[&target.scope.project_id]).await?;
            tx.execute("INSERT INTO sessions(id,external_id,machine_id,project_id,source,session_type,status,terminal_context) VALUES ($1,$2,$3,$4,$5,'terminal','awaiting_handoff',$6)",
                &[&target.session_id, &target.external_id, &target.scope.machine_id, &target.scope.project_id,
                  &target.source.as_str(), &json!({"gobby_terminal_id": NATIVE_ID})]).await?;
            repository::insert(tx, &terminal).await
        }).await?;
        test(pool).await
    })
}

async fn write_attention(pool: &Pool, payload: Value) -> Result<(), TransactionError> {
    let session = SESSION.to_string();
    let key = format!("session:{session}");
    let attention = Uuid::new_v4().to_string();
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, since, payload)
             VALUES ($1, $2, $3, now(), $4)
             ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload",
            &[&key, &session, &attention, &payload],
        )
        .await?;
        Ok(())
    })
    .await
}

enum NativeHold {
    Absent,
    Live,
    Rotated,
}

fn run_native(mode: NativeMode) -> anyhow::Result<(TypedDelivery, Vec<Kind>)> {
    run_native_with_hold(mode, NativeHold::Absent)
}

fn run_native_with_hold(
    mode: NativeMode,
    custody: NativeHold,
) -> anyhow::Result<(TypedDelivery, Vec<Kind>)> {
    run_native_held_by(mode, custody, Some(SESSION))
}

/// Runs the native continuation with the pane held by `holder`; the session's stored context
/// still names the pane.
fn run_native_held_by(
    mode: NativeMode,
    custody: NativeHold,
    holder: Option<Uuid>,
) -> anyhow::Result<(TypedDelivery, Vec<Kind>)> {
    use gobby_terminals::write_api::{Route, TokenSlot};

    let _timing_trace = matches!(mode, NativeMode::ReplaceComposer { .. }).then(|| {
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_test_writer()
                .with_ansi(false)
                .finish(),
        )
    });
    with_native(async |pool| {
        if holder != Some(SESSION) {
            let target = target();
            pool.transaction(None, async |tx| {
                if let Some(other) = holder {
                    tx.execute(
                        "INSERT INTO sessions(id,external_id,machine_id,project_id,source,session_type,status)
                         VALUES ($1,$2,$3,$4,$5,'terminal','active')",
                        &[&other, &other.to_string(), &target.scope.machine_id,
                          &target.scope.project_id, &target.source.as_str()],
                    )
                    .await?;
                }
                tx.execute(
                    "UPDATE terminals SET session_id = $2 WHERE id = $1",
                    &[&NATIVE_ID, &holder],
                )
                .await
            })
            .await?;
        }
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn(&NATIVE_ID.to_string(), NATIVE_EPOCH);
        let (frame, refuse_at) = if let NativeMode::ReplaceComposer { reason, wipe } = mode {
            let draft = "unsent operator text\nsecond line";
            ledger.observe_write(
                &NATIVE_ID.to_string(),
                Origin::Operator,
                &Step {
                    kind: Kind::Text,
                    payload: draft.into(),
                    submit: false,
                },
                true,
                0.0,
            );
            if let Some(reason) = reason {
                ledger.block(&NATIVE_ID.to_string(), reason);
            }
            let refuse_at = match wipe {
                NativeWipe::RefusePaneOnceAfter(limit) => Some(limit),
                _ => None,
            };
            (Some(draft.into()), refuse_at)
        } else {
            (None, None)
        };
        let ledger = Arc::new(AsyncMutex::new(ledger));
        let script = Arc::new(NativeScript {
            pool: pool.clone(),
            ledger: ledger.clone(),
            mode,
            writes: Mutex::new(Vec::new()),
            frame: Mutex::new(frame),
            wipe_started: Mutex::new(None),
            refuse_at: Mutex::new(refuse_at),
            armed: AtomicBool::new(false),
            receipts: PromptReceiptBook::default(),
        });
        let (registry, _events) = Registry::new(16);
        let writer = Arc::new(Coordinator::new(
            pool.clone(),
            Arc::new(registry),
            Runtimes {
                native: Some(script.clone()),
            },
        ));
        let token = TokenSlot::default();
        let _installed = token.install("continuation-hold-fixture".into());
        let route = Route::new(Arc::clone(&writer), token.clone());
        let hold = match custody {
            NativeHold::Absent => None,
            NativeHold::Live | NativeHold::Rotated => {
                let authority = token.current().expect("the fixture installed its token");
                Some(
                    route
                        .acquire_action_hold(NATIVE_ID, None, &authority)
                        .await?,
                )
            }
        };
        let _replacement = match custody {
            NativeHold::Rotated => Some(token.install("replacement-continuation-token".into())),
            _ => None,
        };
        let delivery = ContinuationDelivery::new(NativeContinuationHost {
            compact_claim: None,
            handoff_attempt: None,
            pool: &pool,
            writer: &writer,
            action_hold: hold.as_ref(),
            ledger: &ledger,
            probe: script.as_ref(),
            pane: script.as_ref(),
            receipts: script.as_ref(),
        });
        if let Some(limit) = refuse_at {
            assert_eq!(
                delivery.submit(&target(), PROMPT).await?,
                TypedDelivery::NotSent
            );
            assert_eq!(*script.writes.lock().unwrap(), vec![Kind::Key; limit]);
            let terminal = pool
                .read_snapshot(async |tx| repository::get(tx, NATIVE_ID).await)
                .await?;
            assert_eq!(
                terminal.expect("fixture terminal").unresolved_writes,
                json!({})
            );
            *script.refuse_at.lock().unwrap() = None;
            script.writes.lock().unwrap().clear();
        }
        let outcome = delivery.submit(&target(), PROMPT).await?;
        let writes = script.writes.lock().unwrap().clone();
        if let Some(started) = script.wipe_started.lock().unwrap().take() {
            tracing::info!(
                erase_keys = writes.len(),
                elapsed_seconds = started.elapsed().as_secs_f64(),
                "erase refused"
            );
        }
        Ok((outcome, writes))
    })
}

#[test]
fn native_continuation_with_live_action_hold_submits() -> anyhow::Result<()> {
    let (outcome, writes) = run_native_with_hold(NativeMode::Confirm, NativeHold::Live)?;
    assert_eq!(outcome, TypedDelivery::ConfirmedBeforeAgent);
    assert_eq!(writes, [Kind::Text, Kind::Key]);
    Ok(())
}

#[test]
fn native_first_continuation_replaces_draft_and_tracked_blocks() -> anyhow::Result<()> {
    use gobby_terminals::composer_ledger::BlockReason;

    for reason in [None, Some(BlockReason::Gap), Some(BlockReason::Interrupt)] {
        let (outcome, writes) = run_native_with_hold(
            NativeMode::ReplaceComposer {
                reason,
                wipe: NativeWipe::Clears,
            },
            NativeHold::Live,
        )?;
        assert_eq!(outcome, TypedDelivery::ConfirmedBeforeAgent, "{reason:?}");
        let Some((last, before_last)) = writes.split_last() else {
            panic!("expected a submission");
        };
        let Some((text, erase)) = before_last.split_last() else {
            panic!("expected paste after erase");
        };
        assert_eq!((*text, *last), (Kind::Text, Kind::Key));
        assert_eq!(
            erase.len(),
            33,
            "stop after the first empty round: {reason:?}"
        );
        assert!(erase.iter().all(|kind| *kind == Kind::Key));
    }
    Ok(())
}

#[test]
fn native_definite_wipe_refusal_allows_a_later_continuation() -> anyhow::Result<()> {
    let (outcome, writes) = run_native_with_hold(
        NativeMode::ReplaceComposer {
            reason: None,
            wipe: NativeWipe::RefusePaneOnceAfter(8),
        },
        NativeHold::Live,
    )?;
    assert_eq!(outcome, TypedDelivery::ConfirmedBeforeAgent);
    assert!(writes.ends_with(&[Kind::Text, Kind::Key]));
    Ok(())
}

#[test]
fn native_wipe_stops_at_its_bound_without_pasting_into_a_draft() -> anyhow::Result<()> {
    let (outcome, writes) = run_native_with_hold(
        NativeMode::ReplaceComposer {
            reason: None,
            wipe: NativeWipe::KeepsDraft,
        },
        NativeHold::Live,
    )?;
    assert_eq!(outcome, TypedDelivery::NotSent);
    assert_eq!(writes, vec![Kind::Key; 513]);
    Ok(())
}

#[test]
fn native_wipe_stops_when_approval_starts_between_rounds() -> anyhow::Result<()> {
    let (outcome, writes) = run_native_with_hold(
        NativeMode::ReplaceComposer {
            reason: None,
            wipe: NativeWipe::ApprovalAfterFirstRound,
        },
        NativeHold::Live,
    )?;
    assert_eq!(outcome, TypedDelivery::NotSent);
    assert_eq!(writes, vec![Kind::Key; 33]);
    Ok(())
}

#[test]
fn native_continuation_with_rotated_action_hold_writes_nothing() -> anyhow::Result<()> {
    let (outcome, writes) = run_native_with_hold(NativeMode::Confirm, NativeHold::Rotated)?;
    assert_eq!((outcome, writes), (TypedDelivery::NotSent, Vec::new()));
    Ok(())
}

/// Guard: the continuation types only into the pane bound to the session. A pane that only the
/// stored context names, whether unbound or held by another session, takes nothing, even with a
/// proven pane. `native_paste_arms_only_on_separate_enter` is the bound control.
#[test]
fn native_continuation_types_nothing_into_a_pane_the_session_does_not_hold() -> anyhow::Result<()> {
    for holder in [None, Some(Uuid::from_u128(6))] {
        let (outcome, writes) =
            run_native_held_by(NativeMode::Confirm, NativeHold::Absent, holder)?;
        assert_eq!(
            (outcome, writes),
            (TypedDelivery::NotSent, Vec::new()),
            "{holder:?}"
        );
    }
    Ok(())
}

#[test]
fn native_paste_arms_only_on_separate_enter() -> anyhow::Result<()> {
    let (outcome, writes) = run_native(NativeMode::Confirm)?;
    assert_eq!(outcome, TypedDelivery::ConfirmedBeforeAgent);
    assert_eq!(writes, [Kind::Text, Kind::Key]);
    Ok(())
}

#[test]
fn native_swallowed_enter_retries_held_ledger_copy() -> anyhow::Result<()> {
    let (outcome, writes) = run_native(NativeMode::SwallowFirstEnter)?;
    assert_eq!(outcome, TypedDelivery::ConfirmedBeforeAgent);
    assert_eq!(writes, [Kind::Text, Kind::Key, Kind::Key]);
    Ok(())
}

#[test]
fn native_matching_hook_before_refused_enter_is_unconfirmed() -> anyhow::Result<()> {
    let (outcome, writes) = run_native(NativeMode::MatchingHookDuringPaste)?;
    assert_eq!(outcome, TypedDelivery::SubmittedUnconfirmed);
    assert_eq!(writes, [Kind::Text]);
    Ok(())
}

#[test]
fn native_receipt_is_unconfirmed_when_pane_changes_after_publication() -> anyhow::Result<()> {
    let (outcome, writes) = run_native(NativeMode::ReplacePaneAfterReceipt)?;
    assert_eq!(writes, [Kind::Text, Kind::Key]);
    assert_eq!(outcome, TypedDelivery::SubmittedUnconfirmed);
    Ok(())
}

async fn scoped_turn(
    pool: &Pool,
    external_id: &str,
    terminal: Uuid,
) -> Option<(String, i64, bool)> {
    let target = target();
    DatabaseTurnReducer::continuation_state(
        pool,
        target.session_id,
        target.scope,
        target.source.as_str(),
        external_id,
        terminal,
    )
    .await
    .unwrap()
}

#[test]
fn native_continuation_state_distinguishes_missing_and_malformed_lifecycle() -> anyhow::Result<()> {
    with_native(async |pool| {
        let external = target().external_id;
        assert_eq!(
            scoped_turn(&pool, &external, NATIVE_ID).await,
            Some(("awaiting_handoff".into(), 0, false))
        );
        write_attention(&pool, json!({ "evidence": "fixture without lifecycle" })).await?;
        assert_eq!(
            scoped_turn(&pool, &external, NATIVE_ID).await,
            Some(("awaiting_handoff".into(), 0, false))
        );
        for lifecycle in [json!(null), json!("broken"), json!({ "generation": -1 })] {
            write_attention(&pool, json!({ "turn_lifecycle": lifecycle })).await?;
            assert_eq!(scoped_turn(&pool, &external, NATIVE_ID).await, None);
        }
        for kind in ["input", "approval"] {
            write_attention(
                &pool,
                json!({ "turn_lifecycle": {
                    "generation": 2,
                    "outstanding_wait_tokens": [{"token": "fixture", "kind": kind}]
                }}),
            )
            .await?;
            assert_eq!(
                scoped_turn(&pool, &external, NATIVE_ID).await,
                Some(("awaiting_handoff".into(), 2, true))
            );
        }
        assert_eq!(
            scoped_turn(&pool, "different-provider-id", NATIVE_ID).await,
            None
        );
        assert_eq!(scoped_turn(&pool, &external, Uuid::nil()).await, None);
        Ok(())
    })
}
