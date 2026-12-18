//! Callers, grants and answers for the code-index family behind the front door.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    AiCapability, BrokerOperation, EXPECTED_API_CONTRACT, FalkorCapability, GRANT_VERSION,
    GrantBundle, GrantCapabilities, GrantDeployment, GrantPrincipal, PostgresCapability,
    PrincipalKind, QdrantCapability, deployment_token, encode_grant_header,
    expected_schema_identity,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AuthorityUnavailable, LookupError,
};
use gobby_daemon::front_door::admission::grant::{GrantContext, GrantService};
use gobby_daemon::front_door::proxy;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use hyper::{Method, Request};
use serde_json::{Value, json};

use super::{TEST_API_KEY, door_answer, forwarding_state};
use crate::admission_local::{BREAK_GLASS, CredentialHome};

/// Routes the family to its native handlers.
pub(crate) const NATIVE: &[(&str, RouteBackend)] = &[("code_index", RouteBackend::Native)];

/// The answer of a request the front door passed to the backend.
pub(crate) const FORWARDED: &str = "forwarded";

/// The project of every agent bearer and every grant here.
pub(crate) const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
/// A project no bearer or grant here names.
pub(crate) const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";

const SIGNING_KEY: [u8; 32] = [7; 32];
const SESSION: &str = "4a000000-0000-4000-8000-000000000001";
const RUN: &str = "4d000000-0000-4000-8000-000000000001";
const EXECUTION: &str = "4e000000-0000-4000-8000-000000000001";
const AGENT_MACHINE: &str = "4c000000-0000-4000-8000-000000000001";
const LOCAL_MACHINE: &str = "4c000000-0000-4000-8000-000000000009";
/// The machine `forwarding_state` resolves every API key to.
const KEY_MACHINE: &str = "node-machine";

const GRANT_SECRET: &str = "grant-signing-secret-for-code-index-tests";
const DEPLOYMENT: &str = "deploytoken00001";
const EPOCH: i64 = 3;

const RUN_HEADER: &str = "x-gobby-agent-run-id";
const EXECUTION_HEADER: &str = "x-gobby-managed-execution-id";

const INVALIDATE: &str = "/api/code-index/invalidate";

fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

/// Hub state under which every agent capability is live.
struct EveryAgentLive;

impl AgentAuthority for EveryAgentLive {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

/// The grant authority of a door: no grant is revoked, or revocations cannot be read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grants {
    Valid,
    Unreadable,
}

impl GrantService for Grants {
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>> {
        Box::pin(async {
            Ok(Some(GrantContext {
                deployment_token: DEPLOYMENT.to_owned(),
                fencing_epoch: EPOCH,
                signing_secret: GRANT_SECRET.to_owned(),
                local_machine_id: Some(LOCAL_MACHINE.to_owned()),
            }))
        })
    }

    fn principal_revoked<'a>(
        &'a self,
        _grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async move {
            match self {
                Self::Valid => Ok(false),
                Self::Unreadable => Err(LookupError::Pool),
            }
        })
    }
}

/// A hub with the code index on and no project indexed, and the Gobby home that names it.
pub(crate) struct Hub {
    home: tempfile::TempDir,
    run: RunDatabase,
}

impl Hub {
    /// Opens the hub on the isolated test server, or `None` when there is none.
    pub(crate) async fn open() -> Option<Self> {
        tokio::task::spawn_blocking(|| {
            let run = crate::fixture_database::ready_database()?;
            let home = tempfile::tempdir().expect("a Gobby home");
            std::fs::write(home.path().join("machine_id"), LOCAL_MACHINE).expect("a machine id");
            std::fs::write(
                home.path().join("bootstrap.yaml"),
                format!("database_url: {}\n", run.url()),
            )
            .expect("a bootstrap file");
            let state = json!({
                "desired_values": {}, "active_values": {}, "desired_overrides": {},
                "pending_restart_keys": [], "failed_live_keys": {},
                "desired_bindings": {}, "active_bindings": {}
            });
            connect_readwrite_without_grant(run.url())
                .expect("connect to the run database")
                .execute(
                    "INSERT INTO config_active_state (deployment_token, revision, state)
                     VALUES ($1, 1, $2::text::jsonb)",
                    &[&deployment_token(home.path()), &state.to_string()],
                )
                .expect("publish the configuration");
            Some(Self { home, run })
        })
        .await
        .expect("open the hub")
    }

    fn pool(&self) -> Arc<Pool> {
        let settings = PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-code-index-grant-test".into(),
            acquire_timeout: Duration::from_secs(5),
        };
        Arc::new(Pool::build(self.run.url(), settings).expect("a run database pool"))
    }
}

/// A family context with the grant authority `grants`, over `hub` when there is one.
fn grant_context(grants: Grants, hub: Option<&Hub>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let service: Arc<dyn GrantService> = Arc::new(grants);
    let mut extensions = Extensions::new();
    extensions.insert(service);
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: hub.map(Hub::pool),
        config,
        home: hub.map_or_else(PathBuf::new, |hub| hub.home.path().to_owned()),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// A grant route, the store it changes and the brokered operation it requires there.
#[derive(Clone, Copy)]
pub(crate) struct GrantRoute {
    pub(crate) store: &'static str,
    kind: &'static str,
    pub(crate) path: &'static str,
}

pub(crate) const GRANT_ROUTES: [GrantRoute; 3] = [
    GrantRoute {
        store: "falkordb",
        kind: "clear_projection",
        path: "/api/code-index/graph/clear",
    },
    GrantRoute {
        store: "falkordb",
        kind: "rebuild_projection",
        path: "/api/code-index/graph/rebuild",
    },
    GrantRoute {
        store: "qdrant",
        kind: "invalidate_projection",
        path: INVALIDATE,
    },
];

impl GrantRoute {
    /// The operation a grant must broker.
    pub(crate) fn operation(self) -> BrokerOperation {
        BrokerOperation {
            name: self.kind.to_owned(),
            method: "POST".to_owned(),
            path: self.path.to_owned(),
        }
    }

    /// The ways a well-formed request leaves its project out. The body of an invalidation has
    /// to have the field.
    pub(crate) fn without_project(self) -> &'static [Option<&'static str>] {
        if self.path == INVALIDATE {
            &[Some("")]
        } else {
            &[None, Some("")]
        }
    }

    /// The answer for `project` when the hub has not indexed it. It names the project the
    /// handler used.
    pub(crate) fn not_indexed(self, project: &str) -> String {
        if self.path == INVALIDATE {
            let body = json!({"status": "ok", "project_id": project, "note": "not indexed"});
            format!("200 {body}")
        } else {
            format!("404 Code index project not found: {project}")
        }
    }
}

/// A credential, and the principal of the grant it may present.
pub(crate) struct Presenter {
    pub(crate) name: &'static str,
    headers: Vec<(&'static str, String)>,
    principal: GrantPrincipal,
}

impl Presenter {
    /// No credential at all.
    pub(crate) fn nobody() -> Self {
        Self::operator("no credential", vec![], LOCAL_MACHINE)
    }

    /// The credentials with no project of their own. Break-glass goes before the agent bearer
    /// beside it, so that request has none either.
    pub(crate) fn operators() -> [Self; 2] {
        [
            Self::operator(
                "API key",
                vec![("authorization", format!("Bearer {TEST_API_KEY}"))],
                KEY_MACHINE,
            ),
            Self::operator(
                "break-glass beside an agent bearer",
                vec![
                    ("x-gobby-break-glass", BREAK_GLASS.to_owned()),
                    ("authorization", run_bearer()),
                ],
                LOCAL_MACHINE,
            ),
        ]
    }

    /// Live agent credentials of [`PROJECT`]: a run's, a session's and a managed execution's.
    pub(crate) fn agents() -> [Self; 3] {
        [
            Self::agent(
                "agent run",
                "agent_run",
                Some((RUN_HEADER, RUN)),
                PrincipalKind::AgentRun,
            ),
            Self::agent("session", "session", None, PrincipalKind::Interactive),
            Self::agent(
                "managed execution",
                "tool_chat",
                Some((EXECUTION_HEADER, EXECUTION)),
                PrincipalKind::ToolChat,
            ),
        ]
    }

    fn operator(name: &'static str, headers: Vec<(&'static str, String)>, machine: &str) -> Self {
        Self {
            name,
            headers,
            principal: GrantPrincipal {
                kind: PrincipalKind::Interactive,
                machine_id: machine.to_owned(),
                project_id: PROJECT.to_owned(),
                execution_id: None,
                session_id: None,
                code_overlay_project_id: None,
            },
        }
    }

    /// A live agent bearer of `kind` with the identity headers its routes bind, and the grant
    /// principal of the session and the `owner` behind it.
    fn agent(
        name: &'static str,
        kind: &str,
        owner: Option<(&'static str, &str)>,
        principal: PrincipalKind,
    ) -> Self {
        let mut headers = vec![
            ("authorization", agent_bearer(kind, owner)),
            ("x-gobby-project-id", PROJECT.to_owned()),
            ("x-gobby-session-id", SESSION.to_owned()),
        ];
        headers.extend(owner.map(|(header, id)| (header, id.to_owned())));
        Self {
            name,
            headers,
            principal: GrantPrincipal {
                kind: principal,
                execution_id: owner.map(|(_, id)| id.to_owned()),
                session_id: Some(SESSION.to_owned()),
                ..Self::operator(name, vec![], AGENT_MACHINE).principal
            },
        }
    }

    /// Whether this credential is an agent bearer, which always belongs to a session.
    pub(crate) fn is_agent(&self) -> bool {
        self.principal.session_id.is_some()
    }

    /// A grant for this credential that brokers `operation` on `store` and nothing else.
    pub(crate) fn grant(&self, store: &str, operation: BrokerOperation) -> GrantBundle {
        let operations = vec![operation];
        let (falkordb, qdrant) = if store == "falkordb" {
            (
                FalkorCapability::Brokered { operations },
                QdrantCapability::Unavailable {},
            )
        } else {
            (
                FalkorCapability::Unavailable {},
                QdrantCapability::Brokered { operations },
            )
        };
        GrantBundle {
            version: GRANT_VERSION,
            api_contract: EXPECTED_API_CONTRACT,
            config_revision: 1,
            deployment: GrantDeployment {
                token: DEPLOYMENT.to_owned(),
                fencing_epoch: EPOCH,
            },
            schema_identity: expected_schema_identity(),
            principal: self.principal.clone(),
            capabilities: GrantCapabilities {
                postgres: PostgresCapability::Unavailable {},
                falkordb,
                qdrant,
                embed: AiCapability::Unavailable {},
                text_generate: AiCapability::Unavailable {},
                tool_chat: AiCapability::Unavailable {},
                audio_transcribe: AiCapability::Unavailable {},
                broker_operations: Vec::new(),
            },
            issued_at: now() - 10,
            expires_at: now() + 3600,
            payload_checksum: String::new(),
            signature: String::new(),
        }
    }

    /// The headers of this credential, and the grant header `grant`.
    pub(crate) fn headers(&self, grant: Option<&str>) -> Vec<(String, String)> {
        let grant = grant.map(|grant| ("x-gobby-runtime-grant", grant.to_owned()));
        self.headers
            .iter()
            .cloned()
            .chain(grant)
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    /// This credential's POST of `route` for `project`, presenting the grant header `grant`.
    pub(crate) fn post(
        &self,
        route: GrantRoute,
        project: Option<&str>,
        grant: Option<&str>,
    ) -> Request<Body> {
        let mut uri = route.path.to_owned();
        let mut body = Body::empty();
        if route.path == INVALIDATE {
            body = Body::from(json!({"project_id": project}).to_string());
        } else if let Some(project) = project {
            uri = format!("{uri}?project_id={project}");
        }
        let mut request = Request::post(uri)
            .header("host", "127.0.0.1:60887")
            .header("content-type", "application/json");
        for (name, value) in self.headers(grant) {
            request = request.header(name, value);
        }
        request.body(body).expect("request")
    }
}

/// The signed header value of `grant`.
pub(crate) fn signed(grant: &GrantBundle) -> String {
    let grant = sign_grant(grant, GRANT_SECRET.as_bytes()).expect("sign the grant");
    encode_grant_header(&grant).expect("encode the grant")
}

/// The `Authorization` value of a live agent of `kind`, owned by the run or the managed
/// execution `owner` names by its header.
fn agent_bearer(kind: &str, owner: Option<(&str, &str)>) -> String {
    let owned_by = |name: &str| {
        owner
            .filter(|(header, _)| *header == name)
            .map(|(_, id)| id)
    };
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: AGENT_MACHINE,
            iat: now() - 60,
            exp: now() + 3600,
            agent_run_id: owned_by(RUN_HEADER),
            managed_execution_id: owned_by(EXECUTION_HEADER),
            kind: Some(kind),
        },
    );
    format!("Bearer {token}")
}

fn run_bearer() -> String {
    agent_bearer("agent_run", Some((RUN_HEADER, RUN)))
}

/// A Gobby home holding a break-glass credential and the key one live agent bearer is
/// signed with.
pub(crate) struct Callers {
    home: CredentialHome,
    /// The agent's `Authorization` value.
    pub(crate) agent: String,
}

impl Callers {
    pub(crate) fn new() -> Self {
        let home = CredentialHome::new(BREAK_GLASS);
        write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
        Self {
            home,
            agent: run_bearer(),
        }
    }

    /// A door over the production families that verifies these callers and forwards to
    /// `target`.
    pub(crate) fn door(
        &self,
        target: SocketAddr,
        routes: &[(&str, RouteBackend)],
        configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
    ) -> FrontDoor {
        let state = forwarding_state(target, proxy::client(), FamilyContext::unconfigured())
            .with_credential_home(self.home.path().to_owned())
            .with_agent_authority(Arc::new(EveryAgentLive));
        let state = configure(state);
        let routes: BTreeMap<String, RouteBackend> = routes
            .iter()
            .map(|(name, backend)| ((*name).to_owned(), *backend))
            .collect();
        let table = RouteTable::new(FAMILIES, &routes, &state);
        FrontDoor::new(state, table)
    }

    /// [`Callers::door`] with the grant authority `grants`, over `hub` when there is one.
    pub(crate) fn grant_door(
        &self,
        target: SocketAddr,
        routes: &[(&str, RouteBackend)],
        grants: Grants,
        hub: Option<&Hub>,
    ) -> FrontDoor {
        self.door(target, routes, |mut state| {
            state.context = Arc::new(grant_context(grants, hub));
            state
        })
    }
}

/// One caller of an [`Answers::ask`] table: its label, its request headers and the answer it
/// expects.
pub(crate) type CallerRow<'a> = (&'a str, &'a [(&'static str, &'a str)], &'a str);

/// Answers collected across a test, so one failure shows every request that differs.
#[derive(Default)]
pub(crate) struct Answers {
    wrong: Vec<String>,
    forwarded: usize,
}

impl Answers {
    /// Ask `door` for `path` as `caller`, expecting [`FORWARDED`] or a status and its reason.
    pub(crate) async fn ask(
        &mut self,
        door: &FrontDoor,
        caller: &str,
        (method, path): (&Method, &str),
        headers: &[(&'static str, &str)],
        answer: &str,
    ) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:60887");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).expect("request");
        self.send(door, caller, request, answer).await;
    }

    /// Send `request` to `door` as `caller`, expecting [`FORWARDED`], or a status and its
    /// reason. The reason of an answer that gives none is its whole body.
    pub(crate) async fn send(
        &mut self,
        door: &FrontDoor,
        caller: &str,
        request: Request<Body>,
        answer: &str,
    ) {
        let label = format!("{caller}: {} {}", request.method(), request.uri());
        let (status, _, body) = door_answer(door, request).await;
        let actual = if body.as_ref() == b"recorded" {
            FORWARDED.to_owned()
        } else {
            let body: Value = serde_json::from_slice(&body).expect("a JSON answer");
            let reason = ["code", "detail", "error"]
                .iter()
                .find_map(|key| body[*key].as_str())
                .map_or_else(|| body.to_string(), str::to_owned);
            format!("{} {reason}", status.as_u16())
        };
        if answer == FORWARDED {
            self.forwarded += 1;
        }
        if actual != answer {
            self.wrong
                .push(format!("{label}: {actual}, expected {answer}"));
        }
    }

    /// Every answer is the expected one, and only the forwarded requests reached the backend.
    pub(crate) fn check(self, dials: &AtomicUsize) {
        assert!(self.wrong.is_empty(), "{:#?}", self.wrong);
        assert_eq!(dials.load(Ordering::SeqCst), self.forwarded);
    }
}
