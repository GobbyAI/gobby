//! HOOK-3 C2: the hook door admits through the daemon's one `SessionAdmission`, the table the
//! gateway's rule pass also takes, so one CLI session has one FIFO across both.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::hook_runtime::gateway_slot::gateway;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyError};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterExecutionPort};
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_ingress::{Door, SessionAdmission};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{
    ConfigEpoch, ContextExtensions, DoorParts, HUB_MACHINE_ID, Home, PEER, ScriptedAdapter, Step,
    compose_seeded, corpus_rows, door_with, envelope, observe_with_calls, session_post,
    unkeyed_resolver, with_calls,
};
use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, uuid};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

const HELD_SESSION: &str = "4a000000-0000-4000-8000-0000000000c1";
const FREE_SESSION: &str = "4a000000-0000-4000-8000-0000000000c3";
const WAIT: Duration = Duration::from_secs(10);
const HELD: Duration = Duration::from_millis(300);

/// A hook for a session whose slot is held in the admission of the context's `Door` times out
/// without running the adapter; another session's hook runs at once.
#[tokio::test]
async fn the_door_admits_through_the_contexts_session_admission() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([Step::Fail(AdapterExecutionError::DaemonNotReady {
        reason: "synthetic daemon start".into(),
    })]);
    let admission = Arc::new(SessionAdmission::default());
    let mut extensions = ContextExtensions::new();
    extensions.insert(AdapterExecutionPort(adapter.clone()));
    extensions.insert(Door::new(Arc::clone(&admission)));
    let Value::Object(values) = json!({"hooks.adapter_timeout": 0.2}) else {
        panic!("config values must be an object");
    };
    let door = door_with(
        &home.path,
        unkeyed_resolver(),
        DoorParts {
            extensions,
            config: Some(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values),
            }),
            ..DoorParts::default()
        },
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let held = admission
        .acquire(HELD_SESSION, WAIT, Instant::now() + WAIT)
        .await
        .expect("the gateway takes the session's free slot");

    let response = door
        .handle(
            session_post("n-1767225600000-fixture-shared-held", &body, HELD_SESSION),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["adapter_timeout"], 0),
        "the door waits on the shared admission and times out without running the adapter"
    );
    let response = door
        .handle(
            session_post("n-1767225600000-fixture-shared-free", &body, FREE_SESSION),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["daemon_not_ready"], 1),
        "another session's hook runs while the held session waits"
    );
    drop(held);
}

/// A tool decision still queued behind its session's previous hook is refused while the answer
/// reaches the client. RED: `adapter_timeout`, on which the client of a session nobody spawned
/// runs the tool.
#[tokio::test]
async fn a_tool_decision_queued_behind_a_held_hook_is_refused_in_time() {
    const LIMIT: Duration = Duration::from_secs(3);
    const RESERVE: Duration = Duration::from_secs(1);
    refused_behind_a_held_hook(LIMIT, RESERVE, LIMIT - RESERVE, LIMIT).await;
}

/// A reserve as long as the timeout, or longer, leaves no time to decide: the refusal comes at
/// once. RED: the decision waits for the whole timeout.
#[tokio::test]
async fn a_queued_tool_decision_without_time_to_decide_is_refused_at_once() {
    const LIMIT: Duration = Duration::from_secs(3);
    for reserve in [LIMIT, LIMIT * 2] {
        refused_behind_a_held_hook(LIMIT, reserve, Duration::ZERO, LIMIT / 2).await;
    }
}

/// Both tool decisions, sent while their session's slot is held, are refused without running the
/// adapter, `earliest` or later and before `latest`.
async fn refused_behind_a_held_hook(
    limit: Duration,
    reserve: Duration,
    earliest: Duration,
    latest: Duration,
) {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let admission = Arc::new(SessionAdmission::default());
    let mut extensions = ContextExtensions::new();
    extensions.insert(AdapterExecutionPort(adapter.clone()));
    extensions.insert(Door::new(Arc::clone(&admission)));
    let values = Map::from_iter([
        (
            "hooks.adapter_timeout".to_owned(),
            json!(limit.as_secs_f64()),
        ),
        (
            "hooks.blocking_call_reserve".to_owned(),
            json!(reserve.as_secs_f64()),
        ),
    ]);
    let door = door_with(
        &home.path,
        unkeyed_resolver(),
        DoorParts {
            extensions,
            config: Some(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values),
            }),
            ..DoorParts::default()
        },
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let held = admission
        .acquire(HELD_SESSION, WAIT, Instant::now() + WAIT)
        .await
        .expect("the previous hook takes the session's free slot");
    for (hook, id) in [
        ("PreToolUse", "n-1767225600000-fixture-queued-tool"),
        ("PermissionRequest", "n-1767225600000-fixture-queued-ask"),
    ] {
        let body = envelope(HUB_MACHINE_ID, json!(hook));
        let started = Instant::now();
        let response = door
            .handle(session_post(id, &body, HELD_SESSION), peer, false)
            .await;
        let took = started.elapsed();
        assert_eq!(
            observe_with_calls(response, &adapter).await,
            with_calls(&retry["manager_unavailable"], 0),
            "{hook}"
        );
        assert!(
            took >= earliest && took < latest,
            "{hook} was answered after {took:?}, reserve {reserve:?}"
        );
    }
    drop(held);
}

/// Production's composition inserts one `Door` over the admission it hands the gateway's rule
/// pass and fills the Native gateway's slot. A pass through the gateway serve built queues
/// behind a hook that took the session's slot through that door under another spelling of the
/// session id, and answers once the hook lets go. Without the isolated test hub this fails.
#[test]
fn the_composition_shares_its_admission_with_the_gateway() -> anyhow::Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(HELD_SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let alias = HELD_SESSION.to_uppercase();
    assert_ne!(
        alias, HELD_SESSION,
        "the hook spells the session id differently"
    );
    assert_eq!(
        uuid(&alias)?,
        uuid(HELD_SESSION)?,
        "both spellings name one session"
    );
    runtime().block_on(async {
        let mut seeded = ContextExtensions::new();
        let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
        let gateway = gateway(&routes, None, &mut seeded).expect("the Native gateway answers");
        let (_hook_door, context) = compose_seeded(&hub.home, Arc::clone(&hub.pool), seeded).await;
        let door = context
            .extension::<Door>()
            .expect("the composition inserts the shared door");
        let hook = door
            .admission()
            .acquire(&alias, WAIT, Instant::now() + WAIT)
            .await
            .expect("the hook takes its session's free slot");
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture-tool".to_owned(),
            arguments: Map::new(),
        };
        // Only a pass still queued at its deadline answers unavailable: a pass that took a
        // slot reaches the rule pass, whose failures answer as a decision.
        let queued = CallContext::new(HELD_SESSION, Some(PROJECT.to_owned()));
        let _ = queued.policy_not_after.set(Instant::now() + HELD);
        let answer = tokio::time::timeout(WAIT, gateway.before(&queued, &call))
            .await
            .expect("the queued pass answers by its deadline");
        assert!(
            matches!(answer, Err(PolicyError::Unavailable)),
            "the composed gateway pass queues behind its session's hook however it spelled the id, got {answer:?}"
        );
        let ctx = CallContext::new(HELD_SESSION, Some(PROJECT.to_owned()));
        let mut waiting = Box::pin(gateway.before(&ctx, &call));
        let _ = tokio::time::timeout(HELD, &mut waiting).await;
        drop(hook);
        assert!(
            matches!(tokio::time::timeout(WAIT, waiting).await, Ok(Ok(_))),
            "the waiting pass runs and answers once the hook lets go"
        );
    });
    Ok(())
}
