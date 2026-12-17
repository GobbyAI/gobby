use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::SessionSource;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use super::super::compact_continuation::ContinuationError;
use super::*;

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
    observed_hook: Option<(PromptHook, i64)>,
    operations: Vec<Operation>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            pane_live: true,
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
            Ok((target.session_id == SESSION).then(|| TurnState {
                status: script.status.into(),
                generation: script.generation,
                has_input_or_approval_wait: script.has_wait,
            }))
        })
    }

    fn acquire<'a>(
        &'a self,
        target: &'a Target,
    ) -> BoxFut<'a, Effect<Option<Box<dyn ComposerAttempt + 'a>>>> {
        Box::pin(async move {
            let lock = self.lock.clone().lock_owned().await;
            if !self.script().pane_live || target.session_id != SESSION {
                return Ok(None);
            }
            let attempt: Box<dyn ComposerAttempt + 'a> = Box::new(Attempt {
                host: self,
                _lock: lock,
            });
            Ok(Some(attempt))
        })
    }
}

struct Attempt<'a> {
    host: &'a TestHost,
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

    fn drain(&self, observed: ComposerRead) -> BoxFut<'_, Effect<bool>> {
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

    fn type_and_submit<'a>(&'a self, prompt: &'a str) -> BoxFut<'a, Effect<TerminalWrite>> {
        Box::pin(async move {
            let mut script = self.host.script();
            assert_eq!(prompt, PROMPT);
            assert_eq!(script.composer, ComposerRead::Empty);
            script.operations.push(Operation::Paste);
            if let Some(hook) = script.hook_on_paste.take() {
                script.generation += 1;
                script.observed_hook = Some((hook, script.generation));
            }
            self.host.pasted.notify_one();
            Ok(TerminalWrite::Delivered)
        })
    }

    fn enter(&self) -> BoxFut<'_, Effect<TerminalWrite>> {
        Box::pin(async {
            let mut script = self.host.script();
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
        scope: HookMutationScope {
            project_id: Uuid::from_u128(2),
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
            composer: ComposerRead::Draft { cursor_only: false },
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
        hook_on_paste: Some(PromptHook {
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
