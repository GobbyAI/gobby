//! Loopback write route over the Rust coordinator (#24570, plan section 2.6).
//!
//! Every test drives `Route::handle` with the JSON envelope the HTTP route
//! carries, so the wire format and the typed replies are pinned together.

use super::common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_terminals::leases::{self, Registry, Viewer};
use gobby_terminals::repository::{Backend, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerProbe, ComposerState, VerifiedSubmitOutcome, VerifiedSubmitRequest,
};
use gobby_terminals::write::{
    BatchResult, BatchRuntime, BatchTarget, BoxFuture, Coordinator, Delivery, Runtime, Runtimes,
    Stage, Step, WriteFailure,
};
use gobby_terminals::write_api::{Route, TokenLease, TokenSlot};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use common::{Hub, terminal};

type Scripted = Result<Delivery, WriteFailure>;

/// Records every dispatched payload, answers from a script, and can hold one
/// write inside the runtime until the test releases it.
#[derive(Default)]
struct FakeRuntime {
    payloads: StdMutex<Vec<String>>,
    script: StdMutex<VecDeque<Scripted>>,
    gate: StdMutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    panic_next: StdMutex<bool>,
    batch: FakeBatch,
}

/// The native host's atomic batch: records every operation it is asked to send.
#[derive(Default)]
struct FakeBatch {
    payloads: StdMutex<Vec<String>>,
}

impl BatchRuntime for FakeBatch {
    fn write_batch(
        &self,
        targets: Vec<BatchTarget>,
    ) -> BoxFuture<'_, Result<Vec<BatchResult>, String>> {
        Box::pin(async move {
            let mut results = Vec::new();
            for target in targets {
                for operation in &target.operations {
                    self.payloads
                        .lock()
                        .unwrap()
                        .push(operation.payload.clone());
                }
                results.push(BatchResult {
                    result_id: target.result_id,
                    outcome: Ok(Delivery::Delivered),
                });
            }
            Ok(results)
        })
    }
}

impl FakeRuntime {
    fn script(&self, outcomes: impl IntoIterator<Item = Scripted>) {
        self.script.lock().unwrap().extend(outcomes);
    }

    /// The next write panics inside the runtime, after it is recorded.
    fn arm_panic(&self) {
        *self.panic_next.lock().unwrap() = true;
    }

    fn batch_payloads(&self) -> Vec<String> {
        self.batch.payloads.lock().unwrap().clone()
    }

    /// Holds the next write after it is recorded. The returned receiver fires
    /// once the write is inside the runtime; sending on the returned sender
    /// lets it finish.
    fn hold_next(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.gate.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn payloads(&self) -> Vec<String> {
        self.payloads.lock().unwrap().clone()
    }
}

impl Runtime for FakeRuntime {
    fn batch(&self) -> Option<&dyn BatchRuntime> {
        Some(&self.batch)
    }

    fn write<'a>(&'a self, _terminal: &'a Terminal, step: &'a Step) -> BoxFuture<'a, Scripted> {
        Box::pin(async move {
            self.payloads.lock().unwrap().push(step.payload.clone());
            let panic = std::mem::take(&mut *self.panic_next.lock().unwrap());
            assert!(!panic, "the runtime panicked inside a write");
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.await;
            }
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Delivery::Delivered))
        })
    }
}

struct Fixture {
    hub: Hub,
    terminal: Uuid,
    leases: Arc<Registry>,
    native: Arc<FakeRuntime>,
    token: TokenSlot,
    _token_lease: TokenLease,
    coordinator: Arc<Coordinator>,
    route: Arc<Route>,
}

impl Fixture {
    /// The token in force now, as the door would have admitted a caller under it.
    fn authority(&self) -> Arc<str> {
        self.token.current().expect("a token is installed")
    }
}

async fn fixture() -> anyhow::Result<Fixture> {
    let hub = Hub::new().await?;
    let mut row = terminal();
    row.unresolved_writes = json!({});
    row.automatic_write_quarantined_at = None;
    row.automatic_write_quarantine_action_key = None;
    let id = row.id;
    hub.insert(&row).await?;
    let (leases, mut events) = Registry::new(256);
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let leases = Arc::new(leases);
    let native = Arc::new(FakeRuntime::default());
    let runtimes = Runtimes {
        native: Some(native.clone() as Arc<dyn Runtime>),
    };
    let coordinator = Arc::new(Coordinator::new(
        hub.coordinator_pool()?,
        leases.clone(),
        runtimes,
    ));
    let token = TokenSlot::default();
    let token_lease = token.install("token-1".into());
    let route = Arc::new(Route::new(Arc::clone(&coordinator), token.clone()));
    Ok(Fixture {
        hub,
        terminal: id,
        leases,
        native,
        token,
        _token_lease: token_lease,
        coordinator,
        route,
    })
}

struct EmptyComposer;

impl ComposerProbe for EmptyComposer {
    fn read<'a>(&'a self, _terminal: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async { ComposerState::Empty })
    }
}

fn verified_request(terminal_id: Uuid) -> VerifiedSubmitRequest {
    VerifiedSubmitRequest {
        terminal_id,
        action_key: "verified-fixture".into(),
        idempotency_key: "verified-fixture-attempt".into(),
        text: "fixture prompt".into(),
    }
}

#[tokio::test]
async fn dropping_a_hold_off_runtime_dispatches_the_queued_write() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let (_attachment, _requester, lease) = claim(&fx.leases, fx.terminal).await?;
    let authority = fx.authority();
    let hold = fx
        .route
        .acquire_action_hold(fx.terminal, None, &authority)
        .await?;
    let call = write_call(
        fx.terminal,
        "operator",
        "after-drop",
        step("input", b"after"),
        &lease,
    );
    let route = fx.route.clone();
    let waiter = tokio::spawn(async move { route.handle(&authority, call).await });
    wait_for_route("queued writer", || fx.route.queued(fx.terminal) == 1).await;

    std::thread::spawn(move || drop(hold))
        .join()
        .expect("hold drops off runtime");

    let reply = tokio::time::timeout(Duration::from_secs(3), waiter).await??;
    assert_eq!(reply, json!({"status": "delivered"}));
    assert_eq!(fx.native.payloads(), ["after"]);
    Ok(())
}

#[tokio::test]
async fn verified_submit_refuses_after_the_route_hold_lapses() -> anyhow::Result<()> {
    use gobby_terminals::hold::HOLD_TTL;
    use tokio::time::timeout;

    let fx = fixture().await?;
    let (_attachment, _requester, lease) = claim(&fx.leases, fx.terminal).await?;
    let authority = fx.authority();
    let hold = fx
        .route
        .acquire_action_hold(fx.terminal, None, &authority)
        .await?;
    let queued = write_call(
        fx.terminal,
        "operator",
        "after-lapse",
        step("input", b"after"),
        &lease,
    );
    let answer = timeout(HOLD_TTL * 3, fx.route.handle(&authority, queued)).await?;
    assert_eq!(answer["status"], "delivered", "{answer}");
    assert!(
        fx.coordinator
            .lock_verified_submit_under_hold(fx.terminal, &hold)
            .await
            .is_err()
    );
    assert_eq!(fx.native.payloads(), ["after"]);
    Ok(())
}

#[tokio::test]
async fn cancelled_verified_submit_keeps_competing_route_write_waiting_until_dispatch_finishes()
-> anyhow::Result<()> {
    use gobby_terminals::hold::HoldError;
    use gobby_terminals::write_api::ActionHoldError;
    use tokio::time::timeout;

    let fx = fixture().await?;
    let (_attachment, _requester, wire_lease) = claim(&fx.leases, fx.terminal).await?;
    let authority = fx.authority();
    let hold = fx
        .route
        .acquire_action_hold(fx.terminal, None, &authority)
        .await?;
    let coordinator = Arc::clone(&fx.coordinator);
    let terminal_id = fx.terminal;
    let (entered, complete_write) = fx.native.hold_next();
    let (admitted, admission_result) = oneshot::channel();
    let (renew_now, renewal_requested) = oneshot::channel();
    let (renewed, renewal_result) = oneshot::channel();
    let submit = tokio::spawn(async move {
        let lease = coordinator
            .lock_verified_submit_under_hold(terminal_id, &hold)
            .await;
        let _ = admitted.send(lease.is_ok());
        let lease = lease?;
        let request = verified_request(terminal_id);
        let pending = lease.submit(request, &EmptyComposer, None);
        let renewal = async {
            renewal_requested
                .await
                .expect("the fixture requests renewal during dispatch");
            let result = hold.renew().await;
            let _ = renewed.send(result);
            std::future::pending::<()>().await;
        };
        tokio::pin!(pending);
        let result = tokio::select! {
            biased;
            result = &mut pending => result,
            () = renewal => unreachable!("renewal waits for submit cancellation"),
        };
        assert_eq!(result?, VerifiedSubmitOutcome::Verified);
        Ok::<(), anyhow::Error>(())
    });
    assert!(
        timeout(Duration::from_secs(3), admission_result).await??,
        "a valid route hold must admit the verified submit"
    );
    let entered = timeout(Duration::from_secs(3), entered).await;
    assert!(
        matches!(entered, Ok(Ok(()))),
        "verified paste never entered the runtime: {entered:?}"
    );
    renew_now.send(()).expect("the submit still owns its hold");
    assert!(matches!(
        renewal_result.await?,
        Err(ActionHoldError::Gate(HoldError::EffectInFlight))
    ));

    let competitor = {
        let route = Arc::clone(&fx.route);
        let call = write_call(
            fx.terminal,
            "operator",
            "competitor",
            step("input", b"after"),
            &wire_lease,
        );
        tokio::spawn(async move { route.handle(&authority, call).await })
    };
    wait_for_route("competing route write queued", || {
        fx.route.queued(fx.terminal) == 1
    })
    .await;
    submit.abort();
    assert!(submit.await.unwrap_err().is_cancelled());
    assert!(
        timeout(Duration::ZERO, fx.leases.lock(fx.terminal))
            .await
            .is_err()
    );
    assert_eq!(fx.native.payloads().len(), 1);
    assert_eq!(fx.route.queued(fx.terminal), 1);
    assert_eq!(
        fx.route.active(),
        1,
        "the cancelled submit must leave its admitted write running"
    );
    complete_write
        .send(())
        .expect("the admitted runtime still owns its effect");
    let answer = timeout(Duration::from_secs(3), competitor).await??;
    assert_eq!(answer["status"], "delivered", "{answer}");
    assert_eq!(fx.native.payloads(), ["fixture prompt\n", "after"]);
    Ok(())
}

/// Attaches a viewer and takes control, returning the attachment and the
/// lease claim as the route's JSON carries it.
fn requester() -> leases::Requester {
    leases::Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    }
}

async fn claim(
    leases: &Registry,
    terminal: Uuid,
) -> anyhow::Result<(leases::Attachment, leases::Requester, Value)> {
    let req = requester();
    let attachment = leases
        .attach(terminal, req, Viewer::Gclient, Backend::Native)
        .await?;
    let generation = leases.snapshot(terminal).await.generation;
    let lease = json!({"attachment_id": attachment.id, "generation": generation});
    Ok((attachment, req, lease))
}

fn step(kind: &str, payload: &[u8]) -> Value {
    json!({"kind": kind, "payload": STANDARD.encode(payload), "submit": false})
}

fn write_call(terminal: Uuid, origin: &str, action: &str, step: Value, lease: &Value) -> Value {
    json!({
        "call": "write",
        "terminal_id": terminal,
        "action_key": action,
        "origin": origin,
        "step": step,
        "lease": lease,
    })
}

fn held_write(terminal: Uuid, action: &str, step: Value, lease: &Value, hold: &Value) -> Value {
    let mut call = write_call(terminal, "operator", action, step, lease);
    call["hold"] = hold.clone();
    call
}

fn refusal_code(reply: &Value) -> &str {
    assert_eq!(reply["status"], "refusal", "{reply}");
    reply["code"].as_str().expect("refusal code")
}

/// Waits until no admitted write is executing, so a test can read its effect.
/// Polls `ready` until it holds; `what` names the condition in the failure.
async fn wait_for_route(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never happened");
}

async fn wait_idle(route: &Route) {
    for _ in 0..500 {
        if route.active() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("admitted write never settled");
}

#[tokio::test]
async fn route_calls_return_typed_per_step_outcomes() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, fx.terminal).await?;
    let t = fx.terminal;

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "op-1", step("text", b"hi"), &lease),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}));

    fx.native.script([Ok(Delivery::Uncertain {
        detail: "bytes may have landed".into(),
    })]);
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "op-2", step("text", b"u"), &lease),
        )
        .await;
    assert_eq!(
        reply,
        json!({"status": "uncertain", "detail": "bytes may have landed"})
    );

    fx.native.script([Err(WriteFailure {
        stage: Stage::Partial,
        code: "host_failed".into(),
        detail: "half written".into(),
    })]);
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "op-3", step("text", b"p"), &lease),
        )
        .await;
    assert_eq!(
        reply,
        json!({"status": "refusal", "stage": "partial", "code": "host_failed", "detail": "half written"})
    );

    fx.native.script([Err(WriteFailure {
        stage: Stage::None,
        code: "host_refused".into(),
        detail: "no bytes".into(),
    })]);
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "op-4", step("text", b"n"), &lease),
        )
        .await;
    assert_eq!(
        reply,
        json!({"status": "refusal", "stage": "none", "code": "host_refused", "detail": "no bytes"})
    );

    let before = fx.native.payloads().len();
    let stale = json!({"attachment_id": Uuid::new_v4(), "generation": 1});
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "op-5", step("text", b"s"), &stale),
        )
        .await;
    assert_eq!(refusal_code(&reply), "stale_lease");
    assert_eq!(reply["stage"], "none");
    assert_eq!(
        fx.native.payloads().len(),
        before,
        "a stale lease emits no bytes"
    );

    fx.route
        .handle(&fx.authority(), json!({"call": "retain_unresolved", "terminal_id": t, "action_key": "auto-1", "origin": "automatic"}))
        .await;
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "automatic", "auto-1", step("text", b"a"), &Value::Null),
        )
        .await;
    assert_eq!(reply, json!({"status": "suppressed"}));

    fx.route
        .handle(
            &fx.authority(),
            json!({"call": "quarantine", "terminal_id": t, "action_key": "auto-1"}),
        )
        .await;
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "automatic", "auto-2", step("text", b"b"), &Value::Null),
        )
        .await;
    assert_eq!(reply, json!({"status": "quarantined"}));

    let sequence = fx
        .route
        .handle(&fx.authority(), json!({
            "call": "run_sequence",
            "terminal_id": t,
            "action_key": "seq-ok",
            "origin": "operator",
            "lease": lease,
            "latch": false,
            "steps": [{"write": step("text", b"a")}, {"delay_ms": 0}, {"write": step("text", b"b")}],
        }))
        .await;
    assert_eq!(
        sequence,
        json!({"failed_step": null, "outcome": {"status": "delivered"}})
    );

    fx.native.script([
        Ok(Delivery::Delivered),
        Ok(Delivery::Uncertain {
            detail: "second bytes unknown".into(),
        }),
    ]);
    let sequence = fx
        .route
        .handle(&fx.authority(), json!({
            "call": "run_sequence",
            "terminal_id": t,
            "action_key": "seq-uncertain",
            "origin": "operator",
            "lease": lease,
            "latch": false,
            "steps": [{"write": step("text", b"a")}, {"delay_ms": 0}, {"write": step("text", b"b")}, {"write": step("text", b"c")}],
        }))
        .await;
    assert_eq!(
        sequence,
        json!({"failed_step": 2, "outcome": {"status": "uncertain", "detail": "second bytes unknown"}})
    );
    Ok(())
}

#[tokio::test]
async fn held_action_binds_token_row_and_lease_generation() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let held = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    assert_eq!(held["status"], "held", "{held}");
    let hold = held["hold"].clone();

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            held_write(t, "held-1", step("text", b"a"), &lease, &hold),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}));

    // A gclient claim holds no lease, so no generation change can stale it here.
    let before = fx.native.payloads().len();
    let current = lease.clone();

    // Each axis gets its own fresh hold, so a refusal can only come from that axis.
    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": hold}),
        )
        .await;
    assert_eq!(released, json!({"status": "released"}), "{released}");
    let fresh = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": current}),
        )
        .await;
    assert_eq!(fresh["status"], "held", "{fresh}");
    let row_hold = fresh["hold"].clone();
    fx.hub.bump_attempt_generation(t).await?;
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            held_write(t, "held-3", step("text", b"c"), &current, &row_hold),
        )
        .await;
    assert_eq!(refusal_code(&reply), "stale_hold", "{reply}");
    assert_eq!(fx.native.payloads().len(), before);

    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": row_hold}),
        )
        .await;
    assert_eq!(released, json!({"status": "released"}), "{released}");
    let fresh = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": current}),
        )
        .await;
    assert_eq!(fresh["status"], "held", "{fresh}");
    let token_hold = fresh["hold"].clone();
    let _rotated = fx.token.install("token-2".into());
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            held_write(t, "held-4", step("text", b"d"), &current, &token_hold),
        )
        .await;
    assert_eq!(refusal_code(&reply), "stale_hold", "{reply}");
    assert_eq!(fx.native.payloads().len(), before);
    Ok(())
}

// A hold binds the registry's control state, not the lease claim, so a lease-less
// logical hold still refuses automatic writes once control moves.
#[tokio::test]
async fn token_rotation_and_lost_replies_never_replay_writes() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;
    let held = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    let hold = held["hold"].clone();

    // A second acquire waits behind the live hold until uncertainty refuses it.
    let route = fx.route.clone();
    let authority = fx.authority();
    let acquire = json!({"call": "acquire_action", "terminal_id": t, "lease": lease});
    let busy_before = fx.route.busy_waits();
    let waiter = tokio::spawn(async move { route.handle(&authority, acquire).await });
    wait_for_route("the second acquire found the gate busy", || {
        fx.route.busy_waits() > busy_before
    })
    .await;
    assert!(
        !waiter.is_finished(),
        "a second acquire waits behind the live hold"
    );

    // The caller goes away while the admitted write is inside the runtime.
    let (entered, release) = fx.native.hold_next();
    let route = fx.route.clone();
    let call = held_write(t, "lost-1", step("text", b"d"), &lease, &hold);
    let authority = fx.authority();
    let caller = tokio::spawn(async move { route.handle(&authority, call).await });
    entered.await?;
    caller.abort();
    let _ = caller.await;
    release.send(()).expect("runtime still waiting");
    wait_idle(&fx.route).await;

    // A replayed step never reaches the runtime again.
    let replay = fx
        .route
        .handle(
            &fx.authority(),
            held_write(t, "lost-1", step("text", b"d"), &lease, &hold),
        )
        .await;
    assert_ne!(replay["status"], "delivered", "{replay}");
    assert_eq!(fx.native.payloads(), vec!["d".to_string()]);

    // Uncertainty holds the terminal's action gate until it is resolved.
    let busy = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    assert_eq!(refusal_code(&busy), "hold_busy", "{busy}");
    let waited = waiter.await?;
    assert_eq!(refusal_code(&waited), "hold_busy", "{waited}");

    // A rotated token invalidates every hold it issued.
    let _rotated = fx.token.install("token-2".into());
    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": hold}),
        )
        .await;
    assert_eq!(refusal_code(&released), "stale_hold", "{released}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn route_admits_each_operation_maximum_and_refuses_over_limit_steps() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;
    let paste_limit = 1024 * 1024;
    let input_limit = 64 * 1024;

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "paste-max",
                step("paste", &vec![b'p'; paste_limit]),
                &lease,
            ),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}));
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "paste-over",
                step("paste", &vec![b'p'; paste_limit + 1]),
                &lease,
            ),
        )
        .await;
    assert_eq!(refusal_code(&reply), "request_too_large", "{reply}");
    assert_eq!(reply["stage"], "none");

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "input-max",
                step("input", &vec![b'i'; input_limit]),
                &lease,
            ),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}));
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "input-over",
                step("input", &vec![b'i'; input_limit + 1]),
                &lease,
            ),
        )
        .await;
    assert_eq!(refusal_code(&reply), "request_too_large", "{reply}");

    // Plan approval sends C-r as two single-character inputs, then a literal.
    let sequence = fx
        .route
        .handle(
            &fx.authority(),
            json!({
                "call": "run_sequence",
                "terminal_id": t,
                "action_key": "plan-approval",
                "origin": "operator",
                "lease": lease,
                "latch": false,
                "steps": [{"write": step("input", b"\x12")}, {"write": step("input", b"y")}],
            }),
        )
        .await;
    assert_eq!(
        sequence,
        json!({"failed_step": null, "outcome": {"status": "delivered"}})
    );

    let before = fx.native.payloads().len();
    let undecodable = json!({
        "call": "write",
        "terminal_id": t,
        "action_key": "bad",
        "origin": "operator",
        "step": {"kind": "text", "payload": "!!!", "submit": false},
        "lease": lease,
    });
    let reply = fx.route.handle(&fx.authority(), undecodable).await;
    assert_eq!(refusal_code(&reply), "undecodable_payload", "{reply}");
    assert_eq!(reply["stage"], "none");
    assert_eq!(
        fx.native.payloads().len(),
        before,
        "refused before the coordinator"
    );

    let oversized_text = "x".repeat(1_600_000);
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "text-over",
                step("text", oversized_text.as_bytes()),
                &lease,
            ),
        )
        .await;
    assert_eq!(refusal_code(&reply), "request_too_large", "{reply}");
    assert_eq!(fx.native.payloads().len(), before);

    // Held-queue accounting keeps the 256 KiB bound. Four 64 KiB unheld writes
    // queue behind the hold; the fifth is refused at once.
    let held = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    let hold = held["hold"].clone();
    let mut queued = Vec::new();
    for index in 0..4 {
        let route = fx.route.clone();
        let call = write_call(
            t,
            "operator",
            &format!("queued-{index}"),
            step("input", &vec![b'q'; input_limit]),
            &lease,
        );
        let authority = fx.authority();
        queued.push(tokio::spawn(
            async move { route.handle(&authority, call).await },
        ));
        tokio::task::yield_now().await;
    }
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "queued-over",
                step("input", &vec![b'q'; input_limit]),
                &lease,
            ),
        )
        .await;
    assert_eq!(refusal_code(&reply), "queue_full", "{reply}");

    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": hold}),
        )
        .await;
    assert_eq!(released, json!({"status": "released"}));
    for queued in queued {
        assert_eq!(queued.await?, json!({"status": "delivered"}));
    }
    Ok(())
}

// Regression pin, not RED: the control-line bound already held at the control
// and native layers (control.rs, native_write.rs, write_runtimes.rs). The route
// must keep that refusal before any runtime and leave the terminal usable.
#[tokio::test]
async fn oversized_control_request_writes_zero_bytes_and_keeps_the_slot() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let oversized = "A".repeat(gobby_terminals::control::MAX_CONTROL_LINE + 1);
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(
                t,
                "operator",
                "oversized",
                json!({"kind": "text", "payload": oversized, "submit": false}),
                &lease,
            ),
        )
        .await;
    assert_eq!(refusal_code(&reply), "request_too_large", "{reply}");
    assert_eq!(reply["stage"], "none");
    assert!(
        fx.native.payloads().is_empty(),
        "an oversized control request writes no bytes"
    );

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "after", step("text", b"ok"), &lease),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}));
    assert_eq!(fx.native.payloads(), vec!["ok".to_string()]);
    Ok(())
}

#[tokio::test]
async fn renewed_hold_keeps_operator_fifo_and_reports_queue_age() -> anyhow::Result<()> {
    use gobby_terminals::hold::{HOLD_TTL, QUEUE_MAX_AGE};
    use tokio::time::{Instant, sleep_until, timeout};

    let fx = fixture().await?;
    let terminal_id = fx.terminal;
    let (_, _, lease) = claim(&fx.leases, terminal_id).await?;
    let authority = fx.authority();
    let held = fx
        .route
        .handle(
            &authority,
            json!({"call": "acquire_action", "terminal_id": terminal_id, "lease": lease}),
        )
        .await;
    assert_eq!(held["status"], "held", "{held}");
    let hold = &held["hold"];
    let first_step = held_write(
        terminal_id,
        "first-step",
        step("text", b"agent"),
        &lease,
        hold,
    );
    assert_eq!(
        fx.route.handle(&authority, first_step).await["status"],
        "delivered"
    );

    let renew = json!({"call": "renew_action", "hold": hold});
    let reply = fx.route.handle(&authority, renew.clone()).await;
    assert_eq!(reply["status"], "renewed", "{reply}");

    let mut queued = Vec::new();
    for (index, (kind, payload)) in [("input", &b"first"[..]), ("paste", &b"second"[..])]
        .into_iter()
        .enumerate()
    {
        let route = fx.route.clone();
        let token = authority.clone();
        let call = write_call(
            terminal_id,
            "operator",
            &format!("queue-{index}"),
            step(kind, payload),
            &lease,
        );
        queued.push(tokio::spawn(
            async move { route.handle(&token, call).await },
        ));
        wait_for_route("operator waiting behind hold", || {
            fx.route.queued(terminal_id) == index + 1
        })
        .await;
    }
    let queue_age_boundary = Instant::now() + QUEUE_MAX_AGE;

    let other = terminal();
    fx.hub.insert(&other).await?;
    let (_, _, other_lease) = claim(&fx.leases, other.id).await?;
    let independent = write_call(
        other.id,
        "operator",
        "independent",
        step("input", b"other"),
        &other_lease,
    );
    let reply = timeout(HOLD_TTL / 2, fx.route.handle(&authority, independent)).await?;
    assert_eq!(reply["status"], "delivered");

    while Instant::now() < queue_age_boundary {
        let reply = fx.route.handle(&authority, renew.clone()).await;
        assert_eq!(reply["status"], "renewed", "{reply}");
        sleep_until((Instant::now() + HOLD_TTL / 2).min(queue_age_boundary)).await;
    }
    let late = write_call(
        terminal_id,
        "operator",
        "late",
        step("input", b"late"),
        &lease,
    );
    let refused = fx.route.handle(&authority, late).await;
    assert_eq!(refusal_code(&refused), "queue_stale", "{refused}");
    assert_eq!(fx.route.queued(terminal_id), 2);
    assert_eq!(fx.native.payloads(), ["agent", "other"]);

    let last_step = held_write(
        terminal_id,
        "last-step",
        step("key", b"enter"),
        &lease,
        hold,
    );
    assert_eq!(
        fx.route.handle(&authority, last_step).await["status"],
        "delivered"
    );
    let released = fx
        .route
        .handle(&authority, json!({"call": "release_action", "hold": hold}))
        .await;
    assert_eq!(released["status"], "released", "{released}");
    for waiter in queued {
        assert_eq!(timeout(HOLD_TTL, waiter).await??["status"], "delivered");
    }
    assert_eq!(
        fx.native.payloads(),
        ["agent", "other", "enter", "first", "second"]
    );
    Ok(())
}

#[tokio::test]
async fn renewal_refuses_after_terminal_attempt_changes() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let (_, _, lease) = claim(&fx.leases, fx.terminal).await?;
    let authority = fx.authority();
    let held = fx
        .route
        .handle(
            &authority,
            json!({"call": "acquire_action", "terminal_id": fx.terminal, "lease": lease}),
        )
        .await;
    assert_eq!(held["status"], "held", "{held}");

    fx.hub.bump_attempt_generation(fx.terminal).await?;
    let renewed = fx
        .route
        .handle(
            &authority,
            json!({"call": "renew_action", "hold": held["hold"]}),
        )
        .await;
    assert_eq!(refusal_code(&renewed), "stale_hold", "{renewed}");
    assert!(fx.native.payloads().is_empty());
    Ok(())
}

#[tokio::test]
async fn queued_write_is_admitted_when_an_idle_hold_lapses() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;
    let held = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    assert_eq!(held["status"], "held", "{held}");

    // The holder never returns, so only the hold's lapse can admit this write.
    let route = fx.route.clone();
    let call = write_call(t, "operator", "waits", step("text", b"q"), &lease);
    let authority = fx.authority();
    let waiter = tokio::spawn(async move { route.handle(&authority, call).await });
    let reply = tokio::time::timeout(gobby_terminals::hold::HOLD_TTL * 3, waiter).await??;
    assert_eq!(reply, json!({"status": "delivered"}));
    assert_eq!(fx.native.payloads(), vec!["q".to_string()]);
    Ok(())
}

// The token a caller was admitted under fences every queued effect: a rotation
// while the write waits refuses it before any byte is dispatched.
#[tokio::test]
async fn queued_writes_are_refused_once_their_token_retires() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let (entered, release) = fx.native.hold_next();
    let route = fx.route.clone();
    let first = write_call(t, "operator", "in-flight", step("text", b"a"), &lease);
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, first).await });
    entered.await?;

    let route = fx.route.clone();
    let queued = write_call(t, "automatic", "queued", step("text", b"b"), &Value::Null);
    let authority = fx.authority();
    let waiter = tokio::spawn(async move { route.handle(&authority, queued).await });
    wait_for_route("the queued write parked behind the gate", || {
        fx.route.queued(t) == 1
    })
    .await;

    let _rotated = fx.token.install("token-2".into());
    release.send(()).expect("runtime still waiting");
    assert_eq!(runner.await?, json!({"status": "delivered"}));
    let reply = waiter.await?;
    assert_eq!(refusal_code(&reply), "retired_token", "{reply}");
    assert_eq!(fx.native.payloads(), vec!["a".to_string()]);
    Ok(())
}

// A caller admitted under a retired token cannot write under a hold that the
// current token took: the fence follows the caller, not the hold.
#[tokio::test]
async fn a_held_write_from_a_retired_token_is_refused_under_the_current_hold() -> anyhow::Result<()>
{
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;
    let retired = fx.authority();
    let _rotated = fx.token.install("token-2".into());
    let current = fx.authority();

    let held = fx
        .route
        .handle(
            &current,
            json!({"call": "acquire_action", "terminal_id": t, "lease": lease}),
        )
        .await;
    assert_eq!(held["status"], "held", "{held}");

    let reply = fx
        .route
        .handle(
            &retired,
            held_write(t, "operator", step("text", b"x"), &lease, &held["hold"]),
        )
        .await;
    assert_eq!(refusal_code(&reply), "retired_token", "{reply}");
    assert!(fx.native.payloads().is_empty());
    Ok(())
}

// A delay can outlive the token the sequence was admitted under: the step after
// the delay is fenced, and the earlier delivered step stands.
#[tokio::test]
async fn a_delayed_sequence_step_is_refused_once_its_token_retires() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let sequence = json!({
        "call": "run_sequence",
        "terminal_id": t,
        "action_key": "sequence",
        "origin": "automatic",
        "latch": true,
        "steps": [
            {"write": step("text", b"a")},
            {"delay_ms": 300},
            {"write": step("text", b"b")},
        ],
    });
    let route = fx.route.clone();
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, sequence).await });
    wait_for_route("the first step reached the host", || {
        !fx.native.payloads().is_empty()
    })
    .await;
    let _rotated = fx.token.install("token-2".into());

    let reply = runner.await?;
    assert_eq!(reply["failed_step"], 2, "{reply}");
    assert_eq!(reply["outcome"]["code"], "retired_token", "{reply}");
    assert_eq!(fx.native.payloads(), vec!["a".to_string()]);
    Ok(())
}

// An abandoned caller's queued effect never dispatches, so it cannot wedge the gate.
#[tokio::test]
async fn an_abandoned_queued_write_never_reaches_the_runtime() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let (entered, release) = fx.native.hold_next();
    let route = fx.route.clone();
    let first = write_call(t, "operator", "in-flight", step("text", b"a"), &lease);
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, first).await });
    entered.await?;

    let route = fx.route.clone();
    let queued = write_call(t, "operator", "abandoned", step("text", b"b"), &lease);
    let authority = fx.authority();
    let caller = tokio::spawn(async move { route.handle(&authority, queued).await });
    wait_for_route("the abandoned write queued behind the gate", || {
        fx.route.queued(t) == 1
    })
    .await;
    caller.abort();
    let _ = caller.await;

    release.send(()).expect("runtime still waiting");
    assert_eq!(runner.await?, json!({"status": "delivered"}));
    wait_idle(&fx.route).await;
    assert_eq!(fx.native.payloads(), vec!["a".to_string()]);

    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "later", step("text", b"c"), &lease),
        )
        .await;
    assert_eq!(reply, json!({"status": "delivered"}), "{reply}");
    assert_eq!(fx.native.payloads(), vec!["a".to_string(), "c".to_string()]);
    Ok(())
}

// Acquire waits behind admitted unheld work (plan 2.4: a second acquire waits).
#[tokio::test]
async fn acquire_waits_behind_unheld_work_in_flight() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let (entered, release) = fx.native.hold_next();
    let route = fx.route.clone();
    let first = write_call(t, "operator", "in-flight", step("text", b"a"), &lease);
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, first).await });
    entered.await?;

    let route = fx.route.clone();
    let acquire = json!({"call": "acquire_action", "terminal_id": t, "lease": lease});
    let authority = fx.authority();
    let busy_before = fx.route.busy_waits();
    let acquirer = tokio::spawn(async move { route.handle(&authority, acquire).await });
    wait_for_route("the acquire found the gate busy", || {
        fx.route.busy_waits() > busy_before
    })
    .await;
    release.send(()).expect("runtime still waiting");
    assert_eq!(runner.await?, json!({"status": "delivered"}));

    let held = acquirer.await?;
    assert_eq!(held["status"], "held", "{held}");
    Ok(())
}

#[tokio::test]
async fn a_second_acquire_waits_for_the_active_hold_to_release() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let acquire = json!({"call": "acquire_action", "terminal_id": t, "lease": lease});
    let first = fx.route.handle(&fx.authority(), acquire.clone()).await;
    assert_eq!(first["status"], "held", "{first}");
    let hold = first["hold"].clone();

    let route = fx.route.clone();
    let authority = fx.authority();
    let busy_before = fx.route.busy_waits();
    let second = tokio::spawn(async move { route.handle(&authority, acquire).await });
    wait_for_route("the second acquire found the gate busy", || {
        fx.route.busy_waits() > busy_before
    })
    .await;
    assert!(
        !second.is_finished(),
        "a second acquire waits behind the active hold"
    );

    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": hold}),
        )
        .await;
    assert_eq!(released["status"], "released", "{released}");
    let held = second.await?;
    assert_eq!(held["status"], "held", "{held}");
    Ok(())
}

#[tokio::test]
async fn a_waiter_from_a_retired_token_is_refused_and_takes_no_hold() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    let acquire = json!({"call": "acquire_action", "terminal_id": t, "lease": lease});
    let first = fx.route.handle(&fx.authority(), acquire.clone()).await;
    assert_eq!(first["status"], "held", "{first}");
    let hold = first["hold"].clone();

    let route = fx.route.clone();
    let old = fx.authority();
    let waiting = acquire.clone();
    let busy_before = fx.route.busy_waits();
    let waiter = tokio::spawn(async move { route.handle(&old, waiting).await });
    wait_for_route("the waiter found the gate busy", || {
        fx.route.busy_waits() > busy_before
    })
    .await;
    assert!(
        !waiter.is_finished(),
        "a second acquire waits behind the held gate"
    );

    // The rotation retires the waiter's token. The first hold then releases,
    // which frees the gate, but the stale reply reports the release as stale.
    let _rotated = fx.token.install("token-2".into());
    let released = fx
        .route
        .handle(
            &fx.authority(),
            json!({"call": "release_action", "hold": hold}),
        )
        .await;
    assert_eq!(refusal_code(&released), "stale_hold", "{released}");

    let waited = tokio::time::timeout(Duration::from_secs(5), waiter).await??;
    assert_eq!(refusal_code(&waited), "retired_token", "{waited}");

    let current = tokio::time::timeout(
        Duration::from_millis(500),
        fx.route.handle(&fx.authority(), acquire),
    )
    .await?;
    assert_eq!(current["status"], "held", "{current}");
    Ok(())
}

// The lifecycle and wake calls return typed outcomes, and a wake whose token
// retired is refused before its batch dispatches.
#[tokio::test]
async fn wake_and_lifecycle_calls_return_typed_outcomes() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let wake = json!({
        "call": "run_native_wake_batch",
        "requests": [{
            "result_id": "wake-1",
            "terminal_id": t,
            "clear_action_key": "wake-clear:t",
            "wake_action_key": "wake:t",
            "operations": [{"kind": "text", "payload": "hi", "delay_ms": 0}],
        }],
    });
    let reply = fx.route.handle(&fx.authority(), wake.clone()).await;
    assert_eq!(reply["results"][0]["result_id"], "wake-1", "{reply}");
    assert_eq!(
        reply["results"][0]["outcome"],
        json!({"status": "delivered"}),
        "{reply}"
    );
    assert_eq!(
        fx.native.batch_payloads().first().map(String::as_str),
        Some("hi")
    );

    let typed = [
        json!({"call": "retain_unresolved", "terminal_id": t, "action_key": "k", "origin": "automatic"}),
        json!({"call": "observe_resolved", "terminal_id": t, "action_key": "k"}),
        json!({"call": "observe_operator_input", "terminal_id": t}),
        json!({"call": "clear_on_exit", "terminal_id": t}),
    ];
    for call in typed {
        let reply = fx.route.handle(&fx.authority(), call.clone()).await;
        assert_eq!(reply, json!({"status": "ok"}), "{call} -> {reply}");
    }

    let old = fx.authority();
    let _rotated = fx.token.install("token-2".into());
    let reply = fx.route.handle(&old, wake).await;
    assert_eq!(refusal_code(&reply), "retired_token", "{reply}");
    assert_eq!(fx.native.batch_payloads().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_wake_step_delay_over_the_limit_is_refused_at_admission() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let wake = json!({
        "call": "run_native_wake_batch",
        "requests": [{
            "result_id": "wake-1",
            "terminal_id": t,
            "clear_action_key": "wake-clear:t",
            "wake_action_key": "wake:t",
            "operations": [{"kind": "text", "payload": "hi", "delay_ms": 5001}],
        }],
    });
    let reply = fx.route.handle(&fx.authority(), wake).await;
    assert_eq!(reply["status"], "refusal", "{reply}");
    assert_eq!(refusal_code(&reply), "delay_too_long", "{reply}");
    assert_eq!(reply["stage"], "none", "{reply}");
    assert!(fx.native.batch_payloads().is_empty(), "{reply}");
    Ok(())
}

#[tokio::test]
async fn a_wake_step_delay_at_the_limit_is_admitted() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let wake = json!({
        "call": "run_native_wake_batch",
        "requests": [{
            "result_id": "wake-1",
            "terminal_id": t,
            "clear_action_key": "wake-clear:t",
            "wake_action_key": "wake:t",
            "operations": [{"kind": "text", "payload": "hi", "delay_ms": 5000}],
        }],
    });
    let reply = fx.route.handle(&fx.authority(), wake).await;
    assert_eq!(
        reply["results"][0]["outcome"],
        json!({"status": "delivered"}),
        "{reply}"
    );
    assert_eq!(
        fx.native.batch_payloads().first().map(String::as_str),
        Some("hi")
    );
    Ok(())
}

/// Waits until the wake's latch is persisted, which happens after admission.
async fn await_latch(fx: &Fixture, key: &str) -> anyhow::Result<()> {
    for _ in 0..1000 {
        if fx
            .hub
            .get(fx.terminal)
            .await?
            .unresolved_writes
            .get(key)
            .is_some()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    anyhow::bail!("the latch {key} was never persisted")
}

/// Waits until the host has been submitted `payload`.
async fn await_payload(native: &FakeRuntime, payload: &str) -> anyhow::Result<()> {
    for _ in 0..1000 {
        if native.batch_payloads().iter().any(|p| p == payload) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    anyhow::bail!("the host never received {payload}")
}

// An Enter-only wake sleeps through its pace before it submits. A token retired
// during that sleep must not send the Enter.
#[tokio::test]
async fn an_enter_only_wake_is_refused_when_its_token_retires_before_its_enter()
-> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let wake = json!({
        "call": "run_native_wake_batch",
        "requests": [{
            "result_id": "wake-1",
            "terminal_id": t,
            "clear_action_key": "wake-clear:t",
            "wake_action_key": "wake:t",
            "operations": [{"kind": "key", "payload": "enter", "delay_ms": 300}],
        }],
    });
    let route = fx.route.clone();
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, wake).await });
    // Admitted once the latch persists; the Enter then waits out its 300ms pace.
    // The retirement lands well inside that pace, so the Enter is always refused.
    await_latch(&fx, "wake:t").await?;
    let _rotated = fx.token.install("token-2".into());
    let reply = runner.await?;
    assert_eq!(
        reply["results"][0]["outcome"]["code"], "retired_token",
        "{reply}"
    );
    assert!(fx.native.batch_payloads().is_empty(), "{reply}");
    Ok(())
}

// The prelude reaches the composer before the pace; a token retired after that
// must refuse the Enter and keep the latch, since the text is already typed.
#[tokio::test]
async fn a_wake_retired_between_its_prelude_and_enter_keeps_the_partial_latch() -> anyhow::Result<()>
{
    let fx = fixture().await?;
    let t = fx.terminal;
    let wake = json!({
        "call": "run_native_wake_batch",
        "requests": [{
            "result_id": "wake-1",
            "terminal_id": t,
            "clear_action_key": "wake-clear:t",
            "wake_action_key": "wake:t",
            "operations": [
                {"kind": "text", "payload": "hi", "delay_ms": 0},
                {"kind": "key", "payload": "enter", "delay_ms": 300},
            ],
        }],
    });
    let route = fx.route.clone();
    let authority = fx.authority();
    let runner = tokio::spawn(async move { route.handle(&authority, wake).await });
    // The prelude has reached the host; the Enter waits out its 300ms pace.
    await_payload(&fx.native, "hi").await?;
    let _rotated = fx.token.install("token-2".into());
    let reply = runner.await?;
    let outcome = &reply["results"][0];
    assert_eq!(outcome["step"], "enter", "{reply}");
    assert_eq!(outcome["outcome"]["code"], "retired_token", "{reply}");
    assert_eq!(outcome["outcome"]["stage"], "partial", "{reply}");
    assert_eq!(fx.native.batch_payloads(), vec!["hi".to_string()]);
    assert!(
        fx.hub
            .get(t)
            .await?
            .unresolved_writes
            .get("wake:t")
            .is_some()
    );
    Ok(())
}

// A panicking runtime settles its effect as uncertain and releases the route's
// active count. The uncertain gate then holds until proof settles it (plan 2.8).
#[tokio::test]
async fn a_panicking_runtime_settles_its_effect_as_uncertain() -> anyhow::Result<()> {
    let fx = fixture().await?;
    let t = fx.terminal;
    let (_attachment, _attachment_req, lease) = claim(&fx.leases, t).await?;

    fx.native.arm_panic();
    let reply = fx
        .route
        .handle(
            &fx.authority(),
            write_call(t, "operator", "boom", step("text", b"x"), &lease),
        )
        .await;
    assert_eq!(reply["status"], "uncertain", "{reply}");
    wait_idle(&fx.route).await;
    assert_eq!(fx.route.active(), 0);
    Ok(())
}
