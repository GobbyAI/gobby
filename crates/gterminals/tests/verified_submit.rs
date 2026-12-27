use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use futures_util::poll;
use gobby_core::postgres_pool::Pool;
use gobby_terminals::leases::{Backend, LifecycleEvent, Registry, Requester, Viewer};
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerKey, ComposerProbe, ComposerState, VerifiedSubmitLease, VerifiedSubmitOutcome,
    VerifiedSubmitRequest, VerifiedWrite, VerifiedWriteGuard,
};
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Refusal, Runtime, Runtimes, Step, WriteFailure,
    WriteRequest,
};
use gobby_terminals::write_api::{ActionHold, Route, TokenLease, TokenSlot};
use serde_json::json;
use tokio::sync::Notify;
use tokio::time::timeout;
use uuid::Uuid;

use super::common::{Hub, terminal};

mod cancellation;

#[tokio::test]
async fn guarded_refusal_retires_only_its_own_latch() -> anyhow::Result<()> {
    const OWN: &str = "guarded:refused";
    const FOREIGN: &str = "recovery:unresolved";

    struct RefusingGuard<'a>(&'a Hub);

    impl VerifiedWriteGuard for RefusingGuard<'_> {
        fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFuture<'a, bool> {
            Box::pin(std::future::ready(true))
        }

        fn dispatch_guarded<'a>(
            &'a self,
            _: &'a dyn Runtime,
            terminal: &'a Terminal,
            _: &'a Step,
        ) -> BoxFuture<'a, Option<Result<Delivery, WriteFailure>>> {
            Box::pin(async move {
                let row = self
                    .0
                    .get(terminal.id)
                    .await
                    .expect("read admitted latches");
                assert!(row.unresolved_writes.get(OWN).is_some());
                assert!(row.unresolved_writes.get(FOREIGN).is_some());
                None
            })
        }
    }

    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let id = script.terminal_id;
    coordinator
        .retain_unresolved(id, FOREIGN, Origin::Automatic)
        .await?;
    let before = hub.get(id).await?.unresolved_writes;
    assert!(before.get(FOREIGN).is_some());
    let lease = coordinator.lock_verified_submit(id).await;
    let result = lease
        .write_guarded(
            WriteRequest {
                terminal_id: id,
                action_key: OWN.into(),
                origin: Origin::Daemon,
                step: Step {
                    kind: Kind::Text,
                    payload: "refused".into(),
                    submit: false,
                },
                lease: None,
                idempotency_key: None,
                fence: None,
            },
            &RefusingGuard(&hub),
        )
        .await;
    assert!(matches!(result, Err(Refusal::RetiredToken)), "{result:?}");
    assert_eq!(hub.get(id).await?.unresolved_writes, before);
    assert!(script.events.lock().expect("script events").is_empty());
    Ok(())
}

#[derive(Debug)]
enum Event {
    Probe,
    Write(Step, Instant),
}

struct Script {
    terminal_id: Uuid,
    initial_frame: ComposerState,
    final_frame: ComposerState,
    events: Mutex<Vec<Event>>,
    text_delivery: Delivery,
}

impl Runtime for Script {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id, self.terminal_id);
            self.events
                .lock()
                .unwrap()
                .push(Event::Write(step.clone(), Instant::now()));
            Ok(if step.kind == Kind::Text {
                self.text_delivery.clone()
            } else {
                Delivery::Delivered
            })
        })
    }
}

impl ComposerProbe for Script {
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async move {
            assert_eq!(terminal.id, self.terminal_id);
            let mut events = self.events.lock().unwrap();
            let entered = events
                .iter()
                .any(|event| matches!(event, Event::Write(step, _) if step.kind == Kind::Key));
            // The first frame after Enter can still be the pre-write empty frame.
            let frame = if !entered {
                &self.initial_frame
            } else if matches!(events.last(), Some(Event::Probe)) {
                &self.final_frame
            } else {
                &ComposerState::Empty
            };
            events.push(Event::Probe);
            match frame {
                ComposerState::Empty => ComposerState::Empty,
                ComposerState::Draft(text) => ComposerState::Draft(text.clone()),
                ComposerState::Unreadable => ComposerState::Unreadable,
            }
        })
    }
}

async fn fixture(
    initial_frame: ComposerState,
    final_frame: ComposerState,
    text_delivery: Delivery,
) -> anyhow::Result<(Hub, Coordinator, Arc<Script>)> {
    let (hub, coordinator, script, _) =
        fixture_with_pool(initial_frame, final_frame, text_delivery).await?;
    Ok((hub, coordinator, script))
}

async fn fixture_with_pool(
    initial_frame: ComposerState,
    final_frame: ComposerState,
    text_delivery: Delivery,
) -> anyhow::Result<(Hub, Coordinator, Arc<Script>, Arc<Pool>)> {
    let (hub, coordinator, script, pool, _registry, _events) =
        fixture_with_registry(initial_frame, final_frame, text_delivery).await?;
    Ok((hub, coordinator, script, pool))
}

type RegistryFixture = (
    Hub,
    Coordinator,
    Arc<Script>,
    Arc<Pool>,
    Arc<Registry>,
    tokio::sync::mpsc::Receiver<LifecycleEvent>,
);

async fn fixture_with_registry(
    initial_frame: ComposerState,
    final_frame: ComposerState,
    text_delivery: Delivery,
) -> anyhow::Result<RegistryFixture> {
    let hub = Hub::new().await?;
    let mut row = terminal();
    row.state = State::Live;
    let epoch = "verified-submit-fixture";
    row.host_epoch = Some(epoch.into());
    row.locator = Some(json!({"host_terminal_id": row.id.to_string()}));
    row.locator_key = Some(format!("native:{epoch}:{}", row.id));
    row.unresolved_writes = json!({});
    row.automatic_write_quarantined_at = None;
    row.automatic_write_quarantine_action_key = None;
    hub.insert(&row).await?;
    let (leases, events) = Registry::new(16);
    let leases = Arc::new(leases);
    let script = Arc::new(Script {
        terminal_id: row.id,
        initial_frame,
        final_frame,
        events: Mutex::new(Vec::new()),
        text_delivery,
    });
    let pool = hub.coordinator_pool()?;
    let coordinator = Coordinator::new(
        Arc::clone(&pool),
        Arc::clone(&leases),
        Runtimes {
            native: Some(script.clone()),
        },
    );
    Ok((hub, coordinator, script, pool, leases, events))
}

const ACTION: &str = "workspace-pane-send:test:attempt";
const TEXT: &str = "fixture prompt";

fn request(terminal_id: Uuid, text: &str) -> VerifiedSubmitRequest {
    VerifiedSubmitRequest {
        terminal_id,
        action_key: ACTION.into(),
        idempotency_key: "attempt".into(),
        text: text.into(),
    }
}

#[tokio::test]
async fn held_delivery_after_lease_loss_keeps_the_admitted_latch() -> anyhow::Result<()> {
    use std::ops::ControlFlow;

    use gobby_terminals::repository;
    use gobby_terminals::write::{Origin, PromptIdentity, Stage, WriteRequest};

    let prompt = PromptIdentity {
        attention_id: "fixture-attention".into(),
        fingerprint: "fixture-fingerprint".into(),
    };
    for prompt in [None, Some(&prompt)] {
        let (hub, coordinator, script, pool) = fixture_with_pool(
            ComposerState::Empty,
            ComposerState::Empty,
            Delivery::Delivered,
        )
        .await?;
        let (_, authority) = hub.recovery_pool(1).await?;
        pool.rebind_fence(authority.clone());
        let terminal_id = script.terminal_id;
        let held = coordinator.lock_verified_submit(terminal_id).await;
        let request = WriteRequest {
            terminal_id,
            action_key: ACTION.into(),
            origin: Origin::Attention,
            step: Step {
                kind: Kind::Text,
                payload: TEXT.into(),
                submit: false,
            },
            lease: None,
            idempotency_key: Some("attempt".into()),
            fence: None,
        };
        let ControlFlow::Continue(admitted) =
            held.admit(request, &|row| row.id == terminal_id).await?
        else {
            panic!("the fixture should admit a fresh write");
        };
        let before = hub.get(terminal_id).await?;
        assert!(before.unresolved_writes.get(ACTION).is_some());

        authority.mark_lost();
        let result = held.deliver(admitted, prompt).await;

        assert!(
            matches!(&result, Err(Refusal::Write(failure)) if failure.stage == Stage::None && failure.code == "authority_lost"),
            "{prompt:?}: {result:?}"
        );
        assert!(script.events.lock().unwrap().is_empty(), "{prompt:?}");
        let read_pool = hub.coordinator_pool()?;
        let after = read_pool
            .transaction(None, async |tx| {
                Ok::<_, anyhow::Error>(repository::get(tx, terminal_id).await?)
            })
            .await?
            .expect("stored terminal");
        assert_eq!(
            after.unresolved_writes, before.unresolved_writes,
            "{prompt:?}"
        );
    }
    Ok(())
}

async fn run_submit(
    initial_frame: ComposerState,
    final_frame: ComposerState,
) -> anyhow::Result<(VerifiedSubmitOutcome, Arc<Script>)> {
    let (_hub, coordinator, script) =
        fixture(initial_frame, final_frame, Delivery::Delivered).await?;
    let result = coordinator
        .submit_verified(request(script.terminal_id, TEXT), &*script)
        .await?;
    Ok((result, script))
}

async fn submit(final_frame: ComposerState) -> anyhow::Result<VerifiedSubmitOutcome> {
    let (result, script) = run_submit(ComposerState::Empty, final_frame).await?;

    let events = script.events.lock().unwrap();
    let [
        Event::Probe,
        Event::Write(text, typed_at),
        Event::Write(enter, entered_at),
        rest @ ..,
    ] = events.as_slice()
    else {
        panic!("expected composer read, text write and separate Enter: {events:?}");
    };
    assert_eq!(text.kind, Kind::Text);
    assert_eq!(text.payload, "fixture prompt\n");
    assert!(!text.submit);
    assert_eq!(enter.kind, Kind::Key);
    assert_eq!(enter.payload, "enter");
    assert!(!enter.submit);
    assert!(entered_at.duration_since(*typed_at) >= Duration::from_millis(1_500));
    assert!(!rest.is_empty());
    assert!(rest.iter().all(|event| matches!(event, Event::Probe)));
    Ok(result)
}

#[tokio::test]
async fn verified_submit_lease_excludes_other_composer_writers_until_drop() -> anyhow::Result<()> {
    let hub = Hub::new().await?;
    let (registry, _events) = Registry::new(16);
    let registry = Arc::new(registry);
    let coordinator = Coordinator::new(
        hub.coordinator_pool()?,
        Arc::clone(&registry),
        Runtimes { native: None },
    );
    let terminal_id = Uuid::new_v4();
    {
        let _lease = coordinator.lock_verified_submit(terminal_id).await;

        assert!(
            timeout(Duration::ZERO, registry.lock(terminal_id))
                .await
                .is_err()
        );
        let other_terminal = timeout(Duration::ZERO, registry.lock(Uuid::new_v4())).await;
        assert!(other_terminal.is_ok());
    }

    assert!(
        timeout(Duration::ZERO, registry.lock(terminal_id))
            .await
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn a_shared_lease_holds_its_coordinator_only_until_drop() -> anyhow::Result<()> {
    let hub = Hub::new().await?;
    let (registry, _events) = Registry::new(16);
    let registry = Arc::new(registry);
    let coordinator = Arc::new(Coordinator::new(
        hub.coordinator_pool()?,
        Arc::clone(&registry),
        Runtimes { native: None },
    ));
    let terminal_id = Uuid::new_v4();
    {
        let _lease = coordinator.lock_verified_submit_shared(terminal_id).await;

        assert_eq!(Arc::strong_count(&coordinator), 2);
        assert!(
            timeout(Duration::ZERO, registry.lock(terminal_id))
                .await
                .is_err()
        );
    }

    assert_eq!(Arc::strong_count(&coordinator), 1);
    assert!(
        timeout(Duration::ZERO, registry.lock(terminal_id))
            .await
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn empty_composer_after_separate_enter_verifies_submission() -> anyhow::Result<()> {
    assert_eq!(
        submit(ComposerState::Empty).await?,
        VerifiedSubmitOutcome::Verified
    );
    Ok(())
}

#[tokio::test]
async fn live_action_hold_admits_verified_submit_on_its_route_coordinator() -> anyhow::Result<()> {
    let (_hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let coordinator = Arc::new(coordinator);
    let token = TokenSlot::default();
    let _installed = token.install("verified-hold-fixture".into());
    let authority = token
        .current()
        .expect("the fixture installed its authority");
    let route = Route::new(Arc::clone(&coordinator), token);
    let hold = route
        .acquire_action_hold(script.terminal_id, None, &authority)
        .await?;

    let lease = coordinator
        .lock_verified_submit_under_hold(script.terminal_id, &hold)
        .await;
    assert!(
        lease.is_ok(),
        "the active route hold must admit the verified lease"
    );
    let result = lease?
        .submit(request(script.terminal_id, TEXT), &*script, None)
        .await?;
    assert_eq!(result, VerifiedSubmitOutcome::Verified);
    hold.renew().await?;
    hold.release()?;
    Ok(())
}

#[tokio::test]
async fn verified_submit_rejects_foreign_terminal_coordinator_and_rotated_hold()
-> anyhow::Result<()> {
    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let coordinator = Arc::new(coordinator);
    let (other_leases, _events) = Registry::new(16);
    let other = Coordinator::new(
        hub.coordinator_pool()?,
        Arc::new(other_leases),
        Runtimes {
            native: Some(script.clone()),
        },
    );
    let token = TokenSlot::default();
    let _installed = token.install("verified-hold-original".into());
    let authority = token.current().unwrap();
    let route = Route::new(Arc::clone(&coordinator), token.clone());
    let hold = route
        .acquire_action_hold(script.terminal_id, None, &authority)
        .await?;
    assert!(
        coordinator
            .lock_verified_submit_under_hold(Uuid::new_v4(), &hold)
            .await
            .is_err()
    );
    assert!(
        other
            .lock_verified_submit_under_hold(script.terminal_id, &hold)
            .await
            .is_err()
    );
    let _replacement = token.install("verified-hold-replacement".into());
    assert!(
        coordinator
            .lock_verified_submit_under_hold(script.terminal_id, &hold)
            .await
            .is_err()
    );
    assert!(script.events.lock().unwrap().is_empty());
    Ok(())
}

struct RotateBeforeWrite {
    at: VerifiedWrite,
    token: TokenSlot,
    replacement: Mutex<Option<TokenLease>>,
}

impl VerifiedWriteGuard for RotateBeforeWrite {
    fn allows<'a>(&'a self, _: &'a Terminal, write: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if std::mem::discriminant(&write) == std::mem::discriminant(&self.at) {
                *self.replacement.lock().unwrap() = Some(self.token.install("rotated".into()));
            }
            true
        })
    }

    fn before_dispatch(&self, write: VerifiedWrite) {
        assert!(
            std::mem::discriminant(&write) != std::mem::discriminant(&self.at),
            "a lost hold must not arm confirmation"
        );
    }
}

struct RotatingFixture {
    hub: Hub,
    coordinator: Arc<Coordinator>,
    script: Arc<Script>,
    hold: ActionHold,
    guard: RotateBeforeWrite,
    _installed: TokenLease,
}

impl RotatingFixture {
    async fn lock(&self) -> anyhow::Result<VerifiedSubmitLease<'_>> {
        let lease = self
            .coordinator
            .lock_verified_submit_under_hold(self.script.terminal_id, &self.hold)
            .await;
        assert!(
            lease.is_ok(),
            "a valid hold must admit the verified lease before token rotation"
        );
        Ok(lease?)
    }
}

async fn rotation_fixture(at: VerifiedWrite) -> anyhow::Result<RotatingFixture> {
    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let coordinator = Arc::new(coordinator);
    let token = TokenSlot::default();
    let installed = token.install("before-rotation".into());
    let authority = token.current().unwrap();
    let route = Route::new(Arc::clone(&coordinator), token.clone());
    let hold = route
        .acquire_action_hold(script.terminal_id, None, &authority)
        .await?;
    let guard = RotateBeforeWrite {
        at,
        token,
        replacement: Mutex::new(None),
    };
    Ok(RotatingFixture {
        hub,
        coordinator,
        script,
        hold,
        guard,
        _installed: installed,
    })
}

#[tokio::test]
async fn losing_action_hold_after_paste_keeps_latch_and_refuses_enter() -> anyhow::Result<()> {
    let fx = rotation_fixture(VerifiedWrite::Enter).await?;
    let outcome = fx
        .lock()
        .await?
        .submit(
            request(fx.script.terminal_id, TEXT),
            &*fx.script,
            Some(&fx.guard),
        )
        .await?;
    assert_eq!(outcome, VerifiedSubmitOutcome::Unverified);
    assert!(
        matches!(fx.script.events.lock().unwrap().as_slice(), [Event::Probe, Event::Write(step, _)] if step.kind == Kind::Text)
    );
    let row = fx.hub.get(fx.script.terminal_id).await?;
    assert!(
        row.unresolved_writes.get(ACTION).is_some(),
        "the delivered paste remains latched"
    );
    Ok(())
}

#[tokio::test]
async fn losing_action_hold_before_paste_leaves_no_write_or_latch() -> anyhow::Result<()> {
    let fx = rotation_fixture(VerifiedWrite::Paste).await?;
    let outcome = fx
        .lock()
        .await?
        .submit(
            request(fx.script.terminal_id, TEXT),
            &*fx.script,
            Some(&fx.guard),
        )
        .await?;
    assert_eq!(outcome, VerifiedSubmitOutcome::ComposerUnknown);
    assert!(matches!(
        fx.script.events.lock().unwrap().as_slice(),
        [Event::Probe]
    ));
    assert!(
        fx.hub
            .get(fx.script.terminal_id)
            .await?
            .unresolved_writes
            .get(ACTION)
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn losing_action_hold_before_composer_key_leaves_no_write_or_latch() -> anyhow::Result<()> {
    let fx = rotation_fixture(VerifiedWrite::Drain).await?;
    let outcome = fx
        .lock()
        .await?
        .composer_key(
            &request(fx.script.terminal_id, TEXT),
            ComposerKey::EraseLeft(1),
            &*fx.script,
            &fx.guard,
        )
        .await?;
    assert_eq!(outcome, None);
    assert!(fx.script.events.lock().unwrap().is_empty());
    let row = fx.hub.get(fx.script.terminal_id).await?;
    assert!(
        row.unresolved_writes
            .as_object()
            .is_some_and(|writes| writes.is_empty())
    );
    Ok(())
}

#[tokio::test]
async fn changed_composer_after_enter_stays_unverified() -> anyhow::Result<()> {
    assert_eq!(
        submit(ComposerState::Draft("different draft".into())).await?,
        VerifiedSubmitOutcome::Unverified,
    );
    Ok(())
}

#[tokio::test]
async fn unreadable_composer_after_enter_stays_unverified() -> anyhow::Result<()> {
    assert_eq!(
        submit(ComposerState::Unreadable).await?,
        VerifiedSubmitOutcome::Unverified
    );
    Ok(())
}

async fn probe_without_write(
    initial_frame: ComposerState,
) -> anyhow::Result<VerifiedSubmitOutcome> {
    let (result, script) = run_submit(initial_frame, ComposerState::Empty).await?;
    let events = script.events.lock().unwrap();
    assert!(matches!(events.as_slice(), [Event::Probe]), "{events:?}");
    Ok(result)
}

#[tokio::test]
async fn occupied_composer_refuses_fresh_submit_without_writing() -> anyhow::Result<()> {
    assert_eq!(
        probe_without_write(ComposerState::Draft("operator draft".into())).await?,
        VerifiedSubmitOutcome::ComposerOccupied,
    );
    Ok(())
}

#[tokio::test]
async fn unreadable_composer_refuses_fresh_submit_without_writing() -> anyhow::Result<()> {
    assert_eq!(
        probe_without_write(ComposerState::Unreadable).await?,
        VerifiedSubmitOutcome::ComposerUnknown,
    );
    Ok(())
}

struct RetryProbe<'a> {
    script: &'a Script,
    start: usize,
    before: ComposerState,
    pause: Option<(&'a Notify, &'a Notify)>,
}

impl ComposerProbe for RetryProbe<'_> {
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async move {
            assert_eq!(terminal.id, self.script.terminal_id);
            let first = self.script.events.lock().unwrap().len() == self.start;
            if first && let Some((entered, release)) = self.pause {
                entered.notify_one();
                release.notified().await;
            }
            let mut events = self.script.events.lock().unwrap();
            let written = events[self.start..]
                .iter()
                .any(|event| matches!(event, Event::Write(_, _)));
            events.push(Event::Probe);
            if written {
                return ComposerState::Empty;
            }
            match &self.before {
                ComposerState::Empty => ComposerState::Empty,
                ComposerState::Draft(draft) => ComposerState::Draft(draft.clone()),
                ComposerState::Unreadable => ComposerState::Unreadable,
            }
        })
    }
}

#[tokio::test]
async fn exact_held_draft_resumes_under_lock_and_clears_latch() -> anyhow::Result<()> {
    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Unreadable,
        Delivery::Delivered,
    )
    .await?;
    let id = script.terminal_id;
    let first = coordinator
        .submit_verified(request(id, TEXT), &*script)
        .await?;
    assert_eq!(first, VerifiedSubmitOutcome::Unverified);
    assert!(hub.get(id).await?.unresolved_writes.get(ACTION).is_some());

    let entered = Notify::new();
    let release = Notify::new();
    let start = script.events.lock().unwrap().len();
    let retry = RetryProbe {
        script: &script,
        start,
        before: ComposerState::Draft(TEXT.into()),
        pause: Some((&entered, &release)),
    };
    let (resumed, blocked) = tokio::join!(
        coordinator.submit_verified(request(id, TEXT), &retry),
        async {
            let blocked = if timeout(Duration::from_secs(1), entered.notified())
                .await
                .is_ok()
            {
                timeout(
                    Duration::from_millis(50),
                    coordinator.submit_verified(request(id, "different payload"), &*script),
                )
                .await
                .is_err()
            } else {
                false
            };
            release.notify_one();
            blocked
        }
    );
    assert_eq!(resumed?, VerifiedSubmitOutcome::Verified);
    assert!(
        blocked,
        "a competing call completed while the retry was probing"
    );
    assert!(hub.get(id).await?.unresolved_writes.get(ACTION).is_none());
    let events = script.events.lock().unwrap();
    let [Event::Probe, Event::Write(enter, _), proofs @ ..] = &events[start..] else {
        panic!("expected a probe, one bare Enter, and verification: {events:?}");
    };
    assert_eq!(enter.kind, Kind::Key);
    assert_eq!(enter.payload, "enter");
    assert!(!proofs.is_empty());
    assert!(proofs.iter().all(|event| matches!(event, Event::Probe)));
    Ok(())
}

#[tokio::test]
async fn held_retry_checks_the_entire_draft_and_preserves_conflict() -> anyhow::Result<()> {
    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Unreadable,
        Delivery::Delivered,
    )
    .await?;
    let id = script.terminal_id;
    let first = coordinator
        .submit_verified(request(id, TEXT), &*script)
        .await?;
    assert_eq!(first, VerifiedSubmitOutcome::Unverified);
    let start = script.events.lock().unwrap().len();
    let conflict = coordinator
        .submit_verified(request(id, "different payload"), &*script)
        .await;
    assert!(matches!(conflict, Err(Refusal::IdempotencyConflict)));
    assert_eq!(script.events.lock().unwrap().len(), start);

    for before in [
        ComposerState::Draft(format!("{TEXT} plus operator input")),
        ComposerState::Unreadable,
        ComposerState::Empty,
    ] {
        let start = script.events.lock().unwrap().len();
        let probe = RetryProbe {
            script: &script,
            start,
            before,
            pause: None,
        };
        assert_eq!(
            coordinator
                .submit_verified(request(id, TEXT), &probe)
                .await?,
            VerifiedSubmitOutcome::Unverified
        );
        assert!(matches!(
            &script.events.lock().unwrap()[start..],
            [Event::Probe]
        ));
    }
    assert!(hub.get(id).await?.unresolved_writes.get(ACTION).is_some());
    Ok(())
}

struct AllowComposerWrite;

#[derive(Default)]
struct EnterAuthority {
    allows_enter: AtomicBool,
    enter_dispatched: AtomicBool,
}

impl VerifiedWriteGuard for EnterAuthority {
    fn allows<'a>(&'a self, _: &'a Terminal, write: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            matches!(write, VerifiedWrite::Paste) || self.allows_enter.load(Ordering::SeqCst)
        })
    }

    fn before_dispatch(&self, write: VerifiedWrite) {
        if matches!(write, VerifiedWrite::Enter) {
            self.enter_dispatched.store(true, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn held_enter_rechecks_composer_authority_after_waiting_for_hold_binding()
-> anyhow::Result<()> {
    let (hub, coordinator, script, pool) = fixture_with_pool(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let id = script.terminal_id;
    let guard = EnterAuthority::default();
    // Seed a delivered paste without Enter, so the held submit will resume it.
    let initial = coordinator.lock_verified_submit(id).await;
    assert_eq!(
        initial
            .submit(request(id, TEXT), &*script, Some(&guard))
            .await?,
        VerifiedSubmitOutcome::Unverified
    );
    drop(initial);
    guard.allows_enter.store(true, Ordering::SeqCst);

    let coordinator = Arc::new(coordinator);
    let token = TokenSlot::default();
    let _installed = token.install("verified-hold-guard-order".into());
    let authority = token.current().expect("fixture installs a route token");
    let route = Route::new(Arc::clone(&coordinator), token);
    let hold = route.acquire_action_hold(id, None, &authority).await?;
    let lease = coordinator
        .lock_verified_submit_under_hold(id, &hold)
        .await?;
    let entered = Notify::new();
    let release = Notify::new();
    let start = script.events.lock().unwrap().len();
    let retry = RetryProbe {
        script: &script,
        start,
        before: ComposerState::Draft(TEXT.into()),
        pause: Some((&entered, &release)),
    };
    let resume = lease.submit(request(id, TEXT), &retry, Some(&guard));
    tokio::pin!(resume);
    timeout(Duration::from_secs(3), async {
        tokio::select! {
            () = entered.notified() => (),
            _ = &mut resume => panic!("held retry completed before reading its draft"),
        }
    })
    .await?;

    // Exhaust this coordinator's private pool while the draft probe is paused.
    // Queue a checkout just behind the submit's post-probe terminal load, so
    // that the subsequent hold-binding read must wait on the pool again.
    let first = pool.get().await?;
    let second = pool.get().await?;
    release.notify_one();
    assert!(poll!(&mut resume).is_pending());
    assert_eq!(pool.status().waiting, 1);
    let reserve = pool.get();
    tokio::pin!(reserve);
    assert!(poll!(&mut reserve).is_pending());
    drop(first);
    let reserved = timeout(Duration::from_secs(3), async {
        tokio::select! {
            client = &mut reserve => client,
            _ = &mut resume => panic!("held retry completed before its hold validation"),
        }
    })
    .await??;
    timeout(
        Duration::from_secs(3),
        poll_fn(|cx| {
            assert!(resume.as_mut().poll(cx).is_pending());
            if pool.status().waiting == 1 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }),
    )
    .await?;
    guard.allows_enter.store(false, Ordering::SeqCst);
    drop((second, reserved));

    let result = timeout(Duration::from_secs(3), &mut resume).await??;
    let dispatched = guard.enter_dispatched.load(Ordering::SeqCst);
    let wrote = script.events.lock().unwrap()[start..]
        .iter()
        .any(|event| matches!(event, Event::Write(_, _)));
    assert_eq!(
        (result, dispatched, wrote),
        (VerifiedSubmitOutcome::Unverified, false, false)
    );
    assert!(hub.get(id).await?.unresolved_writes.get(ACTION).is_some());
    Ok(())
}

/// Parks the Enter check on a real gate so a control transition can be queued
/// while the held submit sits between its hold binding and its admission.
struct ParkedEnterAuthority {
    entered: Notify,
    release: Notify,
}

impl VerifiedWriteGuard for ParkedEnterAuthority {
    fn allows<'a>(&'a self, _: &'a Terminal, write: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if matches!(write, VerifiedWrite::Enter) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            true
        })
    }
}

#[tokio::test]
async fn takeover_waits_for_held_enter_parked_in_composer_check() -> anyhow::Result<()> {
    let (_hub, coordinator, script, _pool, registry, _events) = fixture_with_registry(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let id = script.terminal_id;
    // Seed a delivered paste without Enter, so the held submit will resume it.
    let seed = EnterAuthority::default();
    let initial = coordinator.lock_verified_submit(id).await;
    assert_eq!(
        initial
            .submit(request(id, TEXT), &*script, Some(&seed))
            .await?,
        VerifiedSubmitOutcome::Unverified
    );
    drop(initial);

    let requester = || Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    };
    let holder_req = requester();
    let holder = registry
        .attach(id, holder_req, Viewer::Web, Backend::Native)
        .await?;
    assert!(
        registry
            .take_control(holder, holder_req, false)
            .await?
            .granted
    );
    let challenger_req = requester();
    let challenger = registry
        .attach(id, challenger_req, Viewer::Web, Backend::Native)
        .await?;
    let generation = registry.snapshot(id).await.generation;

    let coordinator = Arc::new(coordinator);
    let token = TokenSlot::default();
    let _installed = token.install("verified-hold-control-fence".into());
    let authority = token.current().expect("fixture installs a route token");
    let route = Route::new(Arc::clone(&coordinator), token);
    let hold = route.acquire_action_hold(id, None, &authority).await?;
    let lease = coordinator
        .lock_verified_submit_under_hold(id, &hold)
        .await?;
    let guard = ParkedEnterAuthority {
        entered: Notify::new(),
        release: Notify::new(),
    };
    let start = script.events.lock().unwrap().len();
    let retry = RetryProbe {
        script: &script,
        start,
        before: ComposerState::Draft(TEXT.into()),
        pause: None,
    };
    let (pending, mut takeover) = {
        let resume = lease.submit(request(id, TEXT), &retry, Some(&guard));
        tokio::pin!(resume);
        timeout(Duration::from_secs(3), async {
            tokio::select! {
                () = guard.entered.notified() => (),
                _ = &mut resume => panic!("held retry completed before its Enter check"),
            }
        })
        .await?;
        let mut takeover = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move {
                let control = registry
                    .take_control(challenger, challenger_req, true)
                    .await;
                (control, Instant::now())
            }
        });
        let pending = timeout(Duration::from_millis(200), &mut takeover)
            .await
            .is_err();
        guard.release.notify_one();
        timeout(Duration::from_secs(10), &mut resume).await??;
        (pending, takeover)
    };
    drop(lease);
    let (control, granted_at) = timeout(Duration::from_secs(3), &mut takeover).await??;
    let control = control?;

    let writes: Vec<Instant> = script.events.lock().unwrap()[start..]
        .iter()
        .filter_map(|event| match event {
            Event::Write(step, at) if step.kind == Kind::Key && step.payload == "enter" => {
                Some(*at)
            }
            Event::Write(..) => panic!("only the held Enter may be written: {event:?}"),
            Event::Probe => None,
        })
        .collect();
    assert_eq!(
        (
            pending,
            writes.len(),
            control.granted,
            control.generation,
            writes.iter().all(|at| *at < granted_at),
        ),
        (true, 1, true, generation + 1, true)
    );
    assert_eq!(registry.snapshot(id).await.holder, Some(challenger.id));
    Ok(())
}

impl VerifiedWriteGuard for AllowComposerWrite {
    fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

#[tokio::test]
async fn indeterminate_text_delivery_cannot_resume_by_enter() -> anyhow::Result<()> {
    let (hub, coordinator, script) = fixture(
        ComposerState::Empty,
        ComposerState::Unreadable,
        Delivery::Uncertain {
            detail: "fixture lost text acknowledgement".into(),
        },
    )
    .await?;
    let id = script.terminal_id;
    let first = coordinator
        .submit_verified(request(id, TEXT), &*script)
        .await?;
    assert_eq!(first, VerifiedSubmitOutcome::Unverified);
    let start = {
        let events = script.events.lock().unwrap();
        assert!(
            matches!(events.as_slice(), [Event::Probe, Event::Write(step, _)] if step.kind == Kind::Text)
        );
        events.len()
    };
    let probe = RetryProbe {
        script: &script,
        start,
        before: ComposerState::Draft(TEXT.into()),
        pause: None,
    };
    assert_eq!(
        coordinator
            .submit_verified(request(id, TEXT), &probe)
            .await?,
        VerifiedSubmitOutcome::Unverified
    );
    let lease = coordinator.lock_verified_submit(id).await;
    assert!(
        lease
            .composer_key(
                &request(id, TEXT),
                ComposerKey::Enter,
                &probe,
                &AllowComposerWrite
            )
            .await?
            .is_none()
    );
    assert_eq!(script.events.lock().unwrap().len(), start);
    assert!(hub.get(id).await?.unresolved_writes.get(ACTION).is_some());
    Ok(())
}
