//! The hooks flip's dormant lifecycle: the hub inbox drain exists only under a Native hooks
//! backend, its replays run through the admitted dispatcher, and shutdown drains the rule
//! passes' allow audit before it stops the drain.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::allow_audit::{AllowAudit, AllowAuditSettings};
use gobby_daemon::front_door::hook_runtime::policy::{RulePasses, rule_pass};
use gobby_daemon::hook_flip_lifecycle::{AdmittedDispatch, HookFlipLifecycle};
use gobby_daemon::hook_inbox_drain::{
    CheckedSession, DispatchOutcome, HubInboxDrain, ReplayBinding, ReplayDispatch,
};
use gobby_daemon::hook_receipt_ack::{ReceiptAck, ReceiptAckOutcome};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::hook_execution::{EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

use super::{WAIT, seams};

/// A second machine the fixture hub registers; no session of the hub's may run there.
const NODE: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
/// Every envelope's filename time is before this horizon.
const HORIZON_MS: i64 = 1_767_225_660_000;

/// Counts the replays that reach the inner dispatcher; each one settles.
#[derive(Default)]
struct Inner {
    calls: AtomicUsize,
}

impl ReplayDispatch for Inner {
    fn dispatch<'a>(
        &'a self,
        _envelope_id: &'a str,
        _envelope: &'a Value,
        _binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { DispatchOutcome::Settled })
    }
}

/// No receipt reaches these drains.
struct NoReceipts;

impl ReceiptAck for NoReceipts {
    fn acknowledge<'a>(
        &'a self,
        _hub_machine_id: Uuid,
        _receipt_id: Uuid,
        _delivery_generation: i32,
        _ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome> {
        Box::pin(async { ReceiptAckOutcome::Unknown })
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn passes(hub: &Hub) -> Result<RulePasses> {
    Ok(rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(hub)))
}

/// A drain over an empty inbox in the hub's home.
fn drain(hub: &Hub) -> Result<HubInboxDrain> {
    let inbox: PathBuf = hub.home.join("hook-inbox");
    std::fs::create_dir_all(&inbox)?;
    Ok(HubInboxDrain::new(
        Arc::clone(&hub.pool),
        hub.home.clone(),
        inbox,
        Arc::new(Inner::default()),
        Arc::new(NoReceipts),
    ))
}

/// A hook envelope naming `session`, from `machine`.
fn envelope(session: &str, machine: &str) -> Value {
    json!({
        "schema_version": 1,
        "source": "claude",
        "hook_type": "SessionStart",
        "response_capability": "hook-response.v1",
        "headers": {"X-Gobby-Session-Id": session},
        "enqueued_at": "2026-01-01T00:00:00+00:00",
        "input_data": {"machine_id": machine},
    })
}

/// The binding the drain answers for `SESSION` on the hub in `PROJECT`.
fn bound() -> Result<ReplayBinding> {
    Ok(ReplayBinding {
        hub_machine: uuid(HUB)?,
        session: Some(CheckedSession {
            id: uuid(SESSION)?,
            project_id: uuid(PROJECT)?,
        }),
    })
}

fn unbound() -> Result<ReplayBinding> {
    Ok(ReplayBinding {
        hub_machine: uuid(HUB)?,
        session: None,
    })
}

/// One replay of `envelope` under `binding` through the admitted dispatcher: its answer and
/// how many replays reached the inner dispatcher.
fn replay(hub: &Hub, envelope: &Value, binding: ReplayBinding) -> Result<(DispatchOutcome, usize)> {
    let inner = Arc::new(Inner::default());
    let admitted = AdmittedDispatch::new(
        Arc::clone(&hub.pool),
        hub.home.clone(),
        Arc::clone(&inner) as Arc<dyn ReplayDispatch>,
    );
    let outcome = runtime()?.block_on(admitted.dispatch("n-1767225600000-flip", envelope, binding));
    Ok((outcome, inner.calls.load(Ordering::SeqCst)))
}

#[test]
fn proxy_and_compare_build_no_inbox_drain() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        let built = AtomicUsize::new(0);
        let lifecycle = HookFlipLifecycle::new(backend, passes(&hub)?, || {
            built.fetch_add(1, Ordering::SeqCst);
            drain(&hub).expect("a drain")
        });
        assert_eq!(
            built.load(Ordering::SeqCst),
            0,
            "{backend:?} must not build the drain"
        );
        assert!(lifecycle.drain().is_none(), "{backend:?} holds no drain");
    }
    Ok(())
}

#[test]
fn native_builds_the_inbox_drain() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let built = AtomicUsize::new(0);
    let lifecycle = HookFlipLifecycle::new(RouteBackend::Native, passes(&hub)?, || {
        built.fetch_add(1, Ordering::SeqCst);
        drain(&hub).expect("a drain")
    });
    assert_eq!(
        built.load(Ordering::SeqCst),
        1,
        "Native builds the drain once"
    );
    assert!(lifecycle.drain().is_some(), "Native holds the drain");
    Ok(())
}

#[test]
fn bound_target_on_another_project_answers_binding_changed() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", NODE_PROJECT)?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, HUB), bound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::BindingChanged,
        "the row left the bound project"
    );
    assert_eq!(calls, 0, "no effect runs for a row outside its binding");
    Ok(())
}

#[test]
fn bound_target_on_another_machine_answers_binding_changed() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", PROJECT)?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, HUB), bound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::BindingChanged,
        "the row left the hub"
    );
    assert_eq!(calls, 0, "no effect runs for a row outside its binding");
    Ok(())
}

#[test]
fn bound_matching_target_is_delegated_once_and_settles() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, HUB), bound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::Settled,
        "the inner dispatcher's answer"
    );
    assert_eq!(calls, 1, "a row within its binding runs exactly once");
    Ok(())
}

#[test]
fn unbound_replay_from_a_foreign_envelope_machine_is_refused() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, NODE), unbound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::BindingChanged,
        "an envelope naming another machine is refused before admission"
    );
    assert_eq!(calls, 0, "a refused replay has no effect");
    Ok(())
}

#[test]
fn unbound_replay_whose_target_now_resolves_is_refused() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, HUB), unbound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::BindingChanged,
        "an unbound replay whose session now has a row is no longer unbound"
    );
    assert_eq!(calls, 0, "a refused replay has no effect");
    Ok(())
}

#[test]
fn unbound_replay_passing_admission_is_delegated() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (outcome, calls) = replay(&hub, &envelope(SESSION, HUB), unbound()?)?;
    assert_eq!(
        outcome,
        DispatchOutcome::Settled,
        "the inner dispatcher's answer"
    );
    assert_eq!(calls, 1, "an admitted unbound replay runs exactly once");
    Ok(())
}

/// An allow audit whose writer reports each line it starts and then holds it until released.
fn gated_audit() -> (AllowAudit, Receiver<()>, Sender<()>) {
    let (entered, entered_seen) = channel();
    let (release, released) = channel::<()>();
    let released = Mutex::new(released);
    let audit = AllowAudit::with_writer(
        AllowAuditSettings {
            queue_capacity: 8,
            shutdown_timeout: WAIT,
        },
        Box::new(move |_line| {
            let _ = entered.send(());
            let _ = released.lock().expect("the gate").recv_timeout(WAIT);
            Ok(())
        }),
    );
    (audit, entered_seen, release)
}

#[test]
fn shutdown_drains_the_allow_audit_before_it_stops_the_drain() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (audit, entered, release) = gated_audit();
    let mut passes = passes(&hub)?;
    passes.allow_audit = audit;
    let lifecycle = Arc::new(HookFlipLifecycle::new(RouteBackend::Native, passes, || {
        drain(&hub).expect("a drain")
    }));
    lifecycle
        .passes()
        .allow_audit
        .offer("{\"rule\":\"fixture-flip-allow\"}".to_owned())?;
    entered
        .recv_timeout(WAIT)
        .context("the writer starts the line")?;

    let runtime = runtime()?;
    let stopping = Arc::clone(&lifecycle);
    let shutdown = runtime.spawn(async move { stopping.shutdown(WAIT).await });
    let held = runtime.block_on(async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        lifecycle
            .drain()
            .context("Native holds the drain")?
            .drain_once(HORIZON_MS)
            .await
            .map_err(|error| anyhow!("{error:?}"))
    });
    assert!(
        held.is_ok(),
        "the drain still runs while the audit drains: {held:?}"
    );

    release.send(())?;
    let (counts, stopped) = runtime.block_on(shutdown)?;
    assert_eq!(counts.submitted, 1, "the held line was drained");
    assert!(stopped.is_ok(), "the drain stopped: {stopped:?}");
    let after = runtime.block_on(
        lifecycle
            .drain()
            .context("Native holds the drain")?
            .drain_once(HORIZON_MS),
    );
    assert!(after.is_err(), "a stopped drain refuses a pass: {after:?}");
    Ok(())
}

#[test]
fn drain_once_errors_after_shutdown() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let lifecycle = HookFlipLifecycle::new(RouteBackend::Native, passes(&hub)?, || {
        drain(&hub).expect("a drain")
    });
    let runtime = runtime()?;
    let (_counts, stopped) = runtime.block_on(lifecycle.shutdown(WAIT));
    assert!(stopped.is_ok(), "the drain stopped: {stopped:?}");
    let drain = lifecycle.drain().context("Native holds the drain")?;
    let after = runtime.block_on(drain.drain_once(HORIZON_MS));
    assert!(after.is_err(), "a stopped drain refuses a pass: {after:?}");
    Ok(())
}
