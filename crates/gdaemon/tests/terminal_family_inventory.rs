//! Terminal inventory and viewport behavior at the native family boundary.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::WsSchedule;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::registry::ClaimMatch;
use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::inventory::{InventoryPage, InventoryQuery};
use gobby_terminals::repository::{Backend, Ownership, State, Terminal};
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalHandle, TerminalLease,
};
use gobby_terminals::ws_protocol::list_cursor;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::common;
use super::native_ws_transport::SeamBridge;

const TERMINAL_FAMILY: &str = "terminal_ws";
const PROJECT: &str = "00000000-0000-0000-0000-000000000003";
const GLOBAL_PROJECT: Uuid = Uuid::from_u128(2);
const OWNER: Uuid = Uuid::from_u128(4);
const MACHINE: Uuid = Uuid::from_u128(5);

fn terminal_routes(state: &FrontDoorState, backend: RouteBackend) -> RouteTable {
    RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), backend)]),
        state,
    )
}

pub(super) fn publish_inventory_state(backend: SocketAddr, key: &str) -> FrontDoorState {
    let terminal = row(12, GLOBAL_PROJECT, State::Live);
    fixture_state(
        Arc::new(InventoryEffects {
            owner: Some(OWNER),
            detail: terminal.clone(),
            pages: Mutex::new(VecDeque::from([
                InventoryPage {
                    rows: vec![terminal.clone()],
                    has_more: false,
                },
                InventoryPage {
                    rows: vec![terminal],
                    has_more: false,
                },
            ])),
            queries: Mutex::default(),
        }),
        backend,
        key,
    )
}

async fn front_door_state() -> FrontDoorState {
    let auth = AuthState::new("fixture-bootstrap".into(), None, Default::default())
        .expect("terminal inventory fixture auth");
    FrontDoorState::new(
        common::refused_addr().await,
        BackendState::Down,
        Arc::new(auth),
    )
}

#[tokio::test]
async fn terminal_inventory_http_rejects_a_bad_cursor_at_the_native_route() {
    let effects = Arc::new(InventoryEffects {
        owner: Some(OWNER),
        detail: row(12, GLOBAL_PROJECT, State::Live),
        pages: Mutex::default(),
        queries: Mutex::default(),
    });
    let key = api_key_format::encode(&[99; 32]);
    let state = fixture_state(Arc::clone(&effects), common::refused_addr().await, &key);
    let door = FrontDoor::new(state.clone(), terminal_routes(&state, RouteBackend::Native));
    let path = format!("/api/terminals?project_id={PROJECT}&cursor=invalid");
    let (status, body) = get(&door, &path, &format!("Bearer {key}")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "native inventory must validate the cursor"
    );
    assert_eq!(body, json!({"detail": "invalid cursor"}));
    assert!(effects.queries.lock().expect("captured queries").is_empty());
}

#[tokio::test]
async fn terminal_no_wakes_mutations_require_an_authenticated_operator() {
    let state = front_door_state().await;
    let door = FrontDoor::new(state.clone(), terminal_routes(&state, RouteBackend::Native));
    let pane = Uuid::from_u128(12);
    for request in [
        Request::patch(format!("/api/terminals/{pane}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"no_wakes":true}"#))
            .expect("pane wake policy request"),
        Request::post("/api/terminals/reset-wakes")
            .body(Body::empty())
            .expect("reset wakes request"),
    ] {
        let path = request.uri().path().to_owned();
        let response = door
            .handle(request, ([127, 0, 0, 1], 4000).into(), false)
            .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn terminal_inventory_and_viewport_register_their_native_claims() {
    let state = front_door_state().await;
    let native = terminal_routes(&state, RouteBackend::Native);
    let proxy = terminal_routes(&state, RouteBackend::Proxy);
    let compare = terminal_routes(&state, RouteBackend::Compare);

    for kind in [
        "terminal_list",
        "terminal_resize",
        "terminal_set_viewport",
        "terminal_set_scroll_offset",
        "terminal_set_theme",
    ] {
        let ClaimMatch::Claimed(claim) = native.websocket().lookup(kind) else {
            panic!("missing native terminal claim for {kind}");
        };
        assert_eq!(claim.family, TERMINAL_FAMILY);
        assert!(matches!(
            proxy.websocket().lookup(kind),
            ClaimMatch::Unclaimed
        ));
        assert!(matches!(
            compare.websocket().lookup(kind),
            ClaimMatch::Unclaimed
        ));
        let schedule = (claim.claim.schedule)(&json!({"attachment_id": "viewer"}));
        match kind {
            "terminal_list" | "terminal_resize" => {
                assert!(matches!(schedule, WsSchedule::OffLoop { .. }));
            }
            _ => assert!(matches!(schedule, WsSchedule::OnLoop)),
        }
    }
}

fn row(id: u128, project_id: Uuid, state: State) -> Terminal {
    let time = "2026-01-01T00:00:00+00:00"
        .parse()
        .expect("fixture timestamp");
    Terminal {
        id: Uuid::from_u128(id),
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state,
        spawn_key: None,
        machine_id: MACHINE,
        project_id,
        session_id: None,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: Some("sess".into()),
        host_epoch: Some("retired-host-epoch".into()),
        rows: Some(24),
        cols: Some(80),
        attempt_generation: 1,
        attempt_started_at: time,
        process: Some(json!({"shell": "fixture-shell"})),
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: time,
        updated_at: time,
        liveness_at: None,
    }
}

struct InventoryEffects {
    owner: Option<Uuid>,
    detail: Terminal,
    pages: Mutex<VecDeque<InventoryPage>>,
    queries: Mutex<Vec<InventoryQuery>>,
}

impl TerminalEffects for InventoryEffects {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move { Ok((id == self.detail.id).then(|| self.detail.clone())) })
    }

    fn machine_owner(
        &self,
        machine: Uuid,
    ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        Box::pin(async move { Ok(if machine == MACHINE { self.owner } else { None }) })
    }

    fn inventory(
        &self,
        query: InventoryQuery,
    ) -> BoxFuture<'_, Result<InventoryPage, EffectUnavailable>> {
        Box::pin(async move {
            self.queries.lock().expect("inventory queries").push(query);
            Ok(self
                .pages
                .lock()
                .expect("inventory pages")
                .pop_front()
                .expect("requested inventory page"))
        })
    }

    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        Box::pin(async { Err(AttachFailure::HostUnavailable) })
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        unreachable!("inventory must not open the host frame socket")
    }

    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        unreachable!("inventory must not capture history")
    }

    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        unreachable!("inventory must not create a terminal")
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        unreachable!("inventory must not kill a terminal")
    }
}

struct InventoryKey(String);

impl KeyResolver for InventoryKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: OWNER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "inventory-fixture-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

fn fixture_state(effects: Arc<InventoryEffects>, backend: SocketAddr, key: &str) -> FrontDoorState {
    fixture_state_with_pool(effects, backend, key, None)
}

fn fixture_state_with_pool(
    effects: Arc<InventoryEffects>,
    backend: SocketAddr,
    key: &str,
    serve_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
) -> FrontDoorState {
    let resolver = Arc::new(InventoryKey(api_key_format::hash(key)));
    let auth = AuthState::new(
        "fixture-bootstrap".into(),
        Some(resolver),
        Default::default(),
    )
    .expect("inventory fixture auth");
    let mut extensions = Extensions::new();
    let handle = TerminalHandle::default();
    handle.bind(TerminalLease::new(effects));
    extensions.insert(handle);
    let home = tempfile::tempdir().expect("fixture machine home");
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string())
        .expect("fixture local machine id");
    let home_path = home.path().to_owned();
    extensions.insert(home);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: home_path,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let mut state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth));
    state.context = Arc::new(context);
    state
}

#[path = "terminal_family_no_wakes.rs"]
mod no_wakes;

async fn get(door: &FrontDoor, path: &str, bearer: &str) -> (StatusCode, Value) {
    let request = Request::get(path)
        .header("authorization", bearer)
        .body(Body::empty())
        .expect("inventory GET");
    let reply = door
        .handle(request, ([127, 0, 0, 1], 4000).into(), false)
        .await;
    let status = reply.status();
    let body = reply
        .into_body()
        .collect()
        .await
        .expect("inventory body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&body).expect("inventory JSON"),
    )
}

async fn inventory_bridge(
    effects: Arc<InventoryEffects>,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> (SeamBridge, String) {
    let key = api_key_format::encode(&[99; 32]);
    let bearer = format!("Bearer {key}");
    let bridge = SeamBridge::start(|native, backend| {
        let mut state = configure(fixture_state(effects, backend, &key));
        state.native_ws = native;
        let table = terminal_routes(&state, RouteBackend::Native);
        assert!(matches!(table.websocket().lookup("terminal_list"), ClaimMatch::Claimed(claim) if claim.family == TERMINAL_FAMILY));
        FrontDoor::new(state, table)
    }).await;
    (bridge, bearer)
}

async fn websocket_inventory(
    bridge: &mut SeamBridge,
    headers: &[(&str, &str)],
    confined: bool,
    params: Value,
) -> Value {
    let welcome = r#"{"type":"welcome"}"#;
    let (mut public, mut leg) = bridge.open(headers, confined, Some(welcome)).await;
    assert_eq!(public.text("bridged welcome").await, welcome);
    public.send(Message::text(params.to_string())).await;
    let reply = tokio::select! {
        reply = public.text("native inventory reply") => reply,
        _ = leg.next("unexpected terminal list on proxy leg") => panic!("terminal list reached Python"),
    };
    serde_json::from_str(&reply).expect("terminal list JSON")
}

#[tokio::test]
async fn terminal_inventory_replays_http_rows_and_cursor() {
    let project = Uuid::parse_str(PROJECT).expect("fixture project");
    let first_row = row(11, project, State::Live);
    let second_row = row(12, project, State::Pending);
    let cursor = list_cursor(&first_row);
    let effects = Arc::new(InventoryEffects {
        owner: Some(OWNER),
        detail: first_row.clone(),
        pages: Mutex::new(VecDeque::from([
            InventoryPage {
                rows: vec![first_row.clone()],
                has_more: true,
            },
            InventoryPage {
                rows: vec![second_row.clone()],
                has_more: false,
            },
        ])),
        queries: Mutex::default(),
    });
    let key = api_key_format::encode(&[99; 32]);
    let bearer = format!("Bearer {key}");
    let state = fixture_state(Arc::clone(&effects), common::refused_addr().await, &key);
    let door = FrontDoor::new(state.clone(), terminal_routes(&state, RouteBackend::Native));

    let path = format!("/api/terminals?project_id={project}&limit=1");
    let (status, first) = get(&door, &path, &bearer).await;
    assert_eq!(status, StatusCode::OK, "native HTTP inventory: {first}");
    let golden: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/terminal_ws_golden/list_snapshot.json"
    ))
    .expect("inventory golden payload");
    let mut item = golden["items"][0].clone();
    item["terminal_id"] = json!(first_row.id);
    item["id"] = json!(first_row.id);
    item["created_at"] = json!("2026-01-01T00:00:00+00:00");
    item["attach"] = Value::Null;
    item["command"] = json!("fixture-shell");
    assert_eq!(first["items"], json!([item]));
    assert_eq!(first["next_cursor"], cursor);
    assert_eq!(first["snapshot"]["seq"], 0);
    assert!(
        Uuid::parse_str(
            first["snapshot"]["daemon_epoch"]
                .as_str()
                .expect("epoch string")
        )
        .is_ok()
    );
    let (status, detail) = get(&door, &format!("/api/terminals/{}", first_row.id), &bearer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, item);

    let encoded_cursor = cursor.replace('|', "%7C").replace('+', "%2B");
    let (status, second) = get(
        &door,
        &format!("{path}&backend=native&cursor={encoded_cursor}"),
        &bearer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["items"][0]["id"], json!(second_row.id));
    assert_eq!(second["items"][0]["state"], "pending");
    assert_eq!(second["snapshot"], Value::Null);
    assert_eq!(second["next_cursor"], Value::Null);
    assert_eq!(
        get(&door, "/api/terminals", &bearer).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let expected = InventoryQuery {
        machine: MACHINE,
        projects: Some(vec![project]),
        states: vec![State::Pending, State::Live],
        backend: None,
        before: None,
        limit: 1,
    };
    assert_eq!(
        *effects.queries.lock().expect("captured queries"),
        [
            expected.clone(),
            InventoryQuery {
                backend: Some(Backend::Native),
                before: Some((first_row.created_at, first_row.id)),
                ..expected
            }
        ],
    );
}

#[tokio::test]
async fn terminal_inventory_websocket_filters_states_and_includes_global_for_operator() {
    let project = Uuid::parse_str(PROJECT).expect("fixture project");
    let global = row(12, GLOBAL_PROJECT, State::Exited);
    let effects = Arc::new(InventoryEffects {
        owner: Some(OWNER),
        detail: global.clone(),
        pages: Mutex::new(VecDeque::from([InventoryPage {
            rows: vec![global.clone()],
            has_more: false,
        }])),
        queries: Mutex::default(),
    });
    let (mut bridge, bearer) = inventory_bridge(Arc::clone(&effects), |state| state).await;
    let request = json!({"type": "terminal_list", "request_id": "fixture-list", "project_id": project, "states": ["exited"], "limit": 25});
    let body =
        websocket_inventory(&mut bridge, &[("authorization", &bearer)], false, request).await;
    assert_eq!(body["request_id"], "fixture-list");
    assert_eq!(body["type"], "terminal_list");
    assert_eq!(body["items"].as_array().expect("inventory rows").len(), 1);
    assert_eq!(body["items"][0]["terminal_id"], json!(global.id));
    assert_eq!(body["items"][0]["state"], "exited");
    assert_eq!(body["items"][0]["command"], "fixture-shell");
    assert_eq!(body["items"][0]["cwd"], Value::Null);
    assert!(body["items"][0].get("attach").is_none());
    assert_eq!(
        *effects.queries.lock().expect("captured queries"),
        [InventoryQuery {
            machine: MACHINE,
            projects: Some(vec![project, GLOBAL_PROJECT]),
            states: vec![State::Exited],
            backend: None,
            before: None,
            limit: 25,
        }]
    );
}

struct LiveBrowser;

impl CapabilityLiveness for LiveBrowser {
    fn try_is_live<'a>(
        &'a self,
        _: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

#[tokio::test]
async fn terminal_inventory_websocket_confines_browser_to_its_signed_project() {
    let project = Uuid::parse_str(PROJECT).expect("fixture project");
    let visible = row(12, project, State::Live);
    let effects = Arc::new(InventoryEffects {
        owner: Some(OWNER),
        detail: visible.clone(),
        pages: Mutex::new(VecDeque::from([InventoryPage {
            rows: vec![visible.clone()],
            has_more: false,
        }])),
        queries: Mutex::default(),
    });
    let browser = Arc::new(BrowserTestingRegistry::new());
    let token = browser.mint(
        &OWNER.to_string(),
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: "inventory-fixture-session".into(),
            project_id: project.to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some("inventory-fixture-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    let cookie = format!("gobby_session={token}");
    let (mut bridge, _) = inventory_bridge(Arc::clone(&effects), |state| {
        state.with_browser_testing(BrowserTestingOwner::Native, browser, Arc::new(LiveBrowser))
    })
    .await;
    let body = websocket_inventory(
        &mut bridge,
        &[("cookie", &cookie)],
        true,
        json!({"type": "terminal_list"}),
    )
    .await;
    assert_eq!(body["items"].as_array().expect("inventory rows").len(), 1);
    assert_eq!(body["items"][0]["terminal_id"], json!(visible.id));
    let queries = effects.queries.lock().expect("captured queries");
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].projects, Some(vec![project]));
    assert_eq!(queries[0].machine, MACHINE);
}

#[tokio::test]
async fn terminal_inventory_websocket_refuses_an_unowned_machine_before_listing() {
    let effects = Arc::new(InventoryEffects {
        owner: None,
        detail: row(12, GLOBAL_PROJECT, State::Live),
        pages: Mutex::default(),
        queries: Mutex::default(),
    });
    let (mut bridge, bearer) = inventory_bridge(Arc::clone(&effects), |state| state).await;
    let request = json!({"type": "terminal_list", "request_id": "no-owner"});
    let body =
        websocket_inventory(&mut bridge, &[("authorization", &bearer)], false, request).await;
    assert_eq!(body["request_id"], "no-owner");
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["next_cursor"], Value::Null);
    assert!(effects.queries.lock().expect("captured queries").is_empty());
}
