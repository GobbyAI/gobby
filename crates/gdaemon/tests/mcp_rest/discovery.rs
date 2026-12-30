use super::*;

#[path = "discovery_fill.rs"]
mod discovery_fill;
#[path = "discovery_models.rs"]
mod discovery_models;
#[path = "discovery_vectors.rs"]
pub(crate) mod discovery_vectors;

const SEARCH: &str = "/api/mcp/tools/search";
const RECOMMEND: &str = "/api/mcp/tools/recommend";
const EMBED: &str = "/api/mcp/tools/embed";

#[test]
fn discovery_routes_only_claim_their_three_posts_when_selected() {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), None, Default::default()).expect("auth state"),
    );
    let state = FrontDoorState::new(
        SocketAddr::from(([127, 0, 0, 1], 9)),
        BackendState::Down,
        auth,
    );
    let families = GatewayMount::Native.families(FAMILIES);
    let default = RouteTable::new(&families, &BTreeMap::new(), &state);
    let backends = BTreeMap::from([("mcp_discovery".to_owned(), RouteBackend::Native)]);
    let active = RouteTable::new(&families, &backends, &state);

    let observed = [SEARCH, RECOMMEND, EMBED].map(|path| {
        (
            default.claim_owner(&Method::POST, path, false),
            active.claim_owner(&Method::POST, path, false),
            active.claim_owner(&Method::GET, path, false),
        )
    });
    assert_eq!(
        observed,
        [
            (None, Some("mcp_discovery"), None),
            (None, Some("mcp_discovery"), None),
            (None, Some("mcp_discovery"), None),
        ]
    );
}

#[test]
fn discovery_reports_missing_fields_only_on_the_native_read_routes() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door();
        let cases = [(SEARCH, "query"), (RECOMMEND, "task_description")];

        for (path, field) in cases {
            let request = Req::post(path, &json!({}));
            assert_eq!(fixture.send(&request).await, relayed(&Method::POST, path));
            let before = fixture.log.relays().len();

            let reply = send(&active, &request).await;
            assert_eq!(reply.status, 400, "{path}: {reply:?}");
            assert_eq!(
                reply.body,
                json!({"detail": {"success": false, "error": format!("Required field: {field}")}})
            );
            assert_eq!(
                fixture.log.relays().len(),
                before,
                "{path} reached the worker"
            );
        }
    });
}

#[test]
fn discovery_refuses_unverified_agent_scope_before_forwarding() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door();
        let forged = agent_bearer(&FORGING_KEY);
        let cases = [
            (SEARCH, json!({"query": "inspect project"})),
            (RECOMMEND, json!({"task_description": "inspect project"})),
        ];

        for (path, body) in cases {
            let request = Req::post(path, &body).set("authorization", &forged);
            let reply = send(&active, &request).await;
            assert_eq!(reply.status, 401, "{path}: {reply:?}");
        }
        assert!(fixture.log.relays().is_empty());
    });
}
