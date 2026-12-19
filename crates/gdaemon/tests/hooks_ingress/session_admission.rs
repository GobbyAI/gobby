//! HOOK-3 C2: the hook door admits through the daemon's one `SessionAdmission`, the table the
//! gateway's rule pass also takes, so one CLI session has one FIFO across both.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::hook_runtime::gateway_slot::gateway;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterExecutionPort};
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_ingress::{Door, SessionAdmission};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{
    ConfigEpoch, ContextExtensions, DoorParts, HUB_MACHINE_ID, Home, PEER, ScriptedAdapter, Step,
    compose_seeded, corpus_rows, door_with, envelope, observe_with_calls, run_pool, session_post,
    unkeyed_resolver, with_calls,
};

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

/// Production's composition inserts one `Door` over the admission it hands the gateway's rule
/// pass and fills the Native gateway's slot: the gateway serve built waits behind a slot taken
/// through that door. Without the isolated test hub this fails.
#[test]
fn the_composition_shares_its_admission_with_the_gateway() {
    let run = crate::fixture_database::ready_database()
        .expect("DATABASE_URL names the isolated test hub");
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime().block_on(async {
        let mut seeded = ContextExtensions::new();
        let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
        let gateway = gateway(&routes, None, &mut seeded).expect("the Native gateway answers");
        let (_hook_door, context) = compose_seeded(&home.path, run_pool(run.url()), seeded).await;
        let door = context
            .extension::<Door>()
            .expect("the composition inserts the shared door");
        let _hook = door
            .admission()
            .acquire(HELD_SESSION, WAIT, Instant::now() + WAIT)
            .await
            .expect("the door takes the session's free slot");
        let ctx = CallContext::new(HELD_SESSION, None);
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture-tool".to_owned(),
            arguments: Map::new(),
        };
        assert!(
            tokio::time::timeout(HELD, gateway.before(&ctx, &call))
                .await
                .is_err(),
            "the composed gateway waits behind the door's slot for the same session"
        );
    });
}
