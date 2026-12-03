//! Terminal-family claim selection, scheduling, and refusal over the public socket.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::{WsDisconnectPhase, WsSchedule};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::registry::ClaimMatch;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::native_ws_transport::SeamBridge;

const TERMINAL_FAMILY: &str = "terminal_ws";

const OFF_LOOP_CLAIMS: &[&str] = &[
    "terminal_attach",
    "terminal_detach",
    "terminal_focus",
    "terminal_release_control",
    "terminal_take_control",
];
const DURABLE_CLAIMS: &[&str] = &["terminal_create", "terminal_kill"];

fn routes(backend: RouteBackend) -> RouteTable {
    let state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(
            AuthState::new("synthetic".into(), None, Default::default()).expect("fixture auth"),
        ),
    );
    RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), backend)]),
        &state,
    )
}

fn schedule(table: &RouteTable, message_type: &str, payload: &Value) -> WsSchedule {
    match table.websocket().lookup(message_type) {
        ClaimMatch::Claimed(registered) => {
            assert_eq!(registered.family, TERMINAL_FAMILY);
            (registered.claim.schedule)(payload)
        }
        ClaimMatch::Unclaimed => panic!("expected native terminal claim for {message_type}"),
        ClaimMatch::Conflict => panic!("conflicting native terminal claim for {message_type}"),
    }
}

#[tokio::test]
async fn terminal_native_claims_have_exact_ownership_and_proxy_stays_dormant() {
    let native = routes(RouteBackend::Native);
    let proxy = routes(RouteBackend::Proxy);
    let compare = routes(RouteBackend::Compare);
    for &message_type in OFF_LOOP_CLAIMS.iter().chain(DURABLE_CLAIMS) {
        for inactive in [&proxy, &compare] {
            assert!(matches!(
                inactive.websocket().lookup(message_type),
                ClaimMatch::Unclaimed
            ));
        }
        assert!(
            matches!(
                native.websocket().lookup(message_type),
                ClaimMatch::Claimed(registered) if registered.family == TERMINAL_FAMILY
            ),
            "expected native terminal claim for {message_type}"
        );
    }
    for unclaimed in [
        "terminal_synthetic_unknown",
        "Terminal_attach",
        "terminal_attach_extra",
    ] {
        assert!(matches!(
            native.websocket().lookup(unclaimed),
            ClaimMatch::Unclaimed
        ));
    }
}

#[tokio::test]
async fn terminal_claim_scheduling_preserves_python_classes_and_chain_keys() {
    let native = routes(RouteBackend::Native);
    for &message_type in OFF_LOOP_CLAIMS {
        let payload = json!({
            "type": message_type,
            "terminal_id": "terminal-a",
            "attachment_id": "attachment-b",
        });
        assert!(matches!(
            schedule(&native, message_type, &payload),
            WsSchedule::OffLoop { chain_key } if chain_key == "terminal-a"
        ));
    }
    for &message_type in DURABLE_CLAIMS {
        let payload = json!({"type": message_type, "terminal_id": "terminal-a"});
        assert!(matches!(
            schedule(&native, message_type, &payload),
            WsSchedule::Durable { chain_key } if chain_key == "terminal-a"
        ));
    }
    let attachment_fallback =
        json!({"type": "terminal_detach", "terminal_id": "", "attachment_id": "attachment-b"});
    assert!(matches!(
        schedule(&native, "terminal_detach", &attachment_fallback),
        WsSchedule::OffLoop { chain_key } if chain_key == "attachment-b"
    ));
    let type_fallback = json!({"type": "terminal_attach", "terminal_id": []});
    assert!(matches!(
        schedule(&native, "terminal_attach", &type_fallback),
        WsSchedule::OffLoop { chain_key } if chain_key == "terminal_attach"
    ));
    let durable_attachment_fallback =
        json!({"type": "terminal_kill", "terminal_id": null, "attachment_id": "attachment-b"});
    assert!(matches!(
        schedule(&native, "terminal_kill", &durable_attachment_fallback),
        WsSchedule::Durable { chain_key } if chain_key == "attachment-b"
    ));
    let durable_type_fallback = json!({"type": "terminal_create", "attachment_id": false});
    assert!(matches!(
        schedule(&native, "terminal_create", &durable_type_fallback),
        WsSchedule::Durable { chain_key } if chain_key == "terminal_create"
    ));
}

#[tokio::test]
async fn terminal_claims_register_one_attachment_cleanup_phase() {
    let proxy = routes(RouteBackend::Proxy);
    let native = routes(RouteBackend::Native);
    let attachment_hooks = |table: &RouteTable| {
        table
            .websocket()
            .lifecycle()
            .iter()
            .filter(|hook| hook.disconnect_phase() == WsDisconnectPhase::Attachment)
            .count()
    };
    assert_eq!(attachment_hooks(&native), attachment_hooks(&proxy) + 1);
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: uuid::Uuid::from_u128(1).to_string(),
            machine_id: uuid::Uuid::from_u128(2).to_string(),
            key_id: "fixture-key".to_owned(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

async fn terminal_bridge(context: Arc<FamilyContext>) -> (SeamBridge, String) {
    let key = api_key_format::encode(&[31; 32]);
    let resolver = Arc::new(FixtureKey(api_key_format::hash(&key)));
    let bridge = SeamBridge::start(|native, backend_address| {
        let auth = Arc::new(
            AuthState::new(
                "fixture-bootstrap".into(),
                Some(resolver),
                Default::default(),
            )
            .expect("fixture auth"),
        );
        let mut state = FrontDoorState::new(backend_address, BackendState::Down, auth);
        state.native_ws = native;
        state.context = context;
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), RouteBackend::Native)]),
            &state,
        );
        assert!(matches!(
            table.websocket().lookup("terminal_attach"),
            ClaimMatch::Claimed(claim) if claim.family == TERMINAL_FAMILY
        ));
        FrontDoor::new(state, table)
    })
    .await;
    (bridge, format!("Bearer {key}"))
}

#[tokio::test]
async fn terminal_attach_refuses_when_the_native_ports_are_unconfigured() {
    let (mut bridge, authorization) =
        terminal_bridge(Arc::new(FamilyContext::unconfigured())).await;
    let welcome = r#"{"type":"welcome"}"#;
    let (mut public, mut leg) = bridge
        .open(&[("authorization", &authorization)], false, Some(welcome))
        .await;
    assert_eq!(public.text("bridged welcome").await, welcome);
    public
        .send(Message::text(
            json!({
                "type": "terminal_attach",
                "request_id": "attach-without-ports",
                "terminal_id": uuid::Uuid::from_u128(3).to_string(),
                "frame_delivery": "proxy",
            })
            .to_string(),
        ))
        .await;
    let reply: Value = serde_json::from_str(&public.text("native attach refusal").await)
        .expect("terminal result JSON");
    match reply["type"].as_str() {
        Some("terminal_attach_result") => {
            assert_eq!(reply["request_id"], "attach-without-ports");
            assert_eq!(reply["success"], false);
            assert!(reply.get("attachment_id").is_none_or(Value::is_null));
        }
        Some("error") => assert_eq!(
            reply,
            json!({"type": "error", "code": "ERROR", "message": "Internal server error"})
        ),
        _ => panic!("unexpected native attach result: {reply}"),
    }
    let marker = Message::text(r#"{"type":"fixture_unclaimed_marker"}"#);
    public.send(marker.clone()).await;
    assert_eq!(
        leg.next("only the unclaimed marker reaches Python").await,
        marker
    );
}
