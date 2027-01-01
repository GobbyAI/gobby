//! The A1-RUNTIME native replay (plan commit 1, rulings R38). Every A1 corpus case, every callers
//! case on a runtime route, every callers case on a runtime-grant route and the signed callers
//! cases replay through the native front door with the Python backend down, so a case answers
//! only when a native family claims it. The cases sit in groups; each group test is red until the
//! commit that makes its family answer natively, and fails first on any harness or parity
//! difference, so its red always names "no native claim yet" and nothing else.
//!
//! The door is the production one: every selectable family with the runtime family routed
//! Native, the hub's API keys, agent authority and session cookies, and a dead backend. Seeds,
//! credentials and the comparison follow the Python recorder (`tests/contracts/recorder_v3*.py`):
//! seed, snapshot, mint the credential, send, snapshot, then compare through REC-PILOT's own
//! `table_delta`, side-effect capture and normalization (R38.3).
//!
//! `dormant_leg_replays_unchanged` holds the other side: every v3 HTTP and non-stdio MCP case
//! still self-replays through the selected families with the replay driver selecting Proxy.

#[path = "a1_native_replay/attention.rs"]
mod attention;
#[path = "a1_native_replay/seed.rs"]
mod seed;
#[path = "a1_native_replay/spawn_http.rs"]
mod spawn_http;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::AgentClaims;
use gobby_core::admission::CallerClass;
use gobby_core::admission::grant::{GrantRequirement, RequiredCapability};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::grant::presentation::{decode_grant_header, sign_grant, signature_matches};
use gobby_core::grant::{
    AGENT_RUN_HEADER, CALLER_PROJECT_HEADER, GRANT_HEADER, GrantBundle, MANAGED_EXECUTION_HEADER,
    SESSION_HEADER, TARGET_PROJECT_HEADER, encode_grant_header, expected_schema_identity,
    parse_grant_json,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{HubAgentAuthority, LookupError};
use gobby_daemon::front_door::admission::browser::{BrowserTestingOwner, BrowserTestingRegistry};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::admission::grant::{GrantContext, GrantService, GrantTable};
use gobby_daemon::front_door::admission::grant_route::match_grant_route;
use gobby_daemon::front_door::auth::{AuthState, KeyResolver, PostgresKeyResolver};
use gobby_daemon::front_door::compare::CompareLog;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{selectable, surfaces};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_test_support::corpus_v2::{RESPONSE_HEADER_ALLOWLIST, is_json, request_target};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use rand::RngCore as _;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

use crate::admission_grant::grant_claimant::{GrantClaimant, Served};
use crate::fixture_database::migrated_database;
use crate::http_replay::body_placeholders::{contract_body_placeholders, expand_body_placeholders};
use crate::http_replay::compare::{first_difference, normalized_document, recorded_document};
use crate::http_replay::corpus::{self, Case, Kind, recorded_db_delta, recorded_side_effects};
use crate::http_replay::db_delta::{Row, table_delta};
use crate::http_replay::normalize::normalize_document;
use crate::http_replay::secret_places::{declarations, write_confined};
use crate::http_replay::side_effects::{home_captures, home_root_snapshot};
use crate::http_replay::{
    Door, Replay, Transports, classify, mcp_session, no_waivers, observe_on, open_window,
    proxied_cases, v3_manifest,
};
use seed::{E2E_PROJECT, MACHINE, Seeded, VECTORS_TOKEN, VECTORS_URL};

const FRONT_DOOR_SECRET: &str = "a1-native-replay-front-door-secret";
/// The recorder's client is a loopback peer.
const PEER: &str = "127.0.0.1:4100";
const HOST: &str = "127.0.0.1:60887";
/// A closed port: the Python backend is down for every native leg.
const DEAD_BACKEND: &str = "127.0.0.1:9";
/// The run home's managed capability signing key, a fixed test key.
const SIGNING_KEY: [u8; 32] = [0x5a; 32];
/// The seed of the operator's API key, the bootstrap key the recorder's operator presents.
const OPERATOR_SEED: [u8; 32] = [0x31; 32];

pub(super) const HANDSHAKE_PATH: &str = "/api/runtime/handshake";
const SIGNED_NONCE_PATH: &str = "/api/runtime/signed-request/nonce";
const PROTECTED_RUNS_PATH: &str = "/api/admin/cron/protected-runs";
const COOKIE_NAME: &str = "gobby_session";
const ALLOWED_ORIGIN: &str = "http://localhost:5173";
const BREAK_GLASS_HEADER: &str = "X-Gobby-Break-Glass";

/// `local_token.AGENT_TOKEN_MAX_TTL_SECONDS`: an untimed run token's and a session token's TTL.
const TOKEN_MAX_TTL_SECONDS: i64 = 86_400;
/// `recorder_v3_credentials.EXPIRED_RUN_TIMEOUT_SECONDS` (-3600) plus the token's 60 s grace.
const EXPIRED_RUN_TTL_SECONDS: i64 = -3_540;
/// `recorder_v3_credentials.TOOL_TIMEOUT_SECONDS`.
const TOOL_TTL_SECONDS: i64 = 300;
/// `recorder_v3_credentials.EXPIRED_GRANT_MARGIN_SECONDS`.
const EXPIRED_GRANT_MARGIN_SECONDS: i64 = 60;

/// The `_GRANT_ROUTES` rows (grant_auth.py:85-163) with Python's requirement that no live family
/// binds yet, for the test claimant that binds the runtime-grant class on them (R38.6). The
/// three code-index rows are left out: the live code-index family declares them itself, and
/// the replay sends those routes to it.
static GRANT_ROWS: [GrantRequirement; 8] = [
    grant_row(
        Method::POST,
        "/api/embeddings",
        true,
        "embed",
        Some("daemon"),
    ),
    grant_row(Method::GET, "/api/embeddings/status", false, "embed", None),
    grant_row(Method::GET, "/api/embeddings/doctor", false, "embed", None),
    grant_row(Method::GET, "/api/llm/status", false, "text_generate", None),
    grant_row(
        Method::POST,
        "/api/llm/generate",
        true,
        "text_generate",
        Some("daemon"),
    ),
    grant_row(
        Method::POST,
        "/api/llm/chat/completions",
        true,
        "tool_chat",
        Some("daemon"),
    ),
    grant_row(
        Method::GET,
        "/api/voice/status",
        false,
        "audio_transcribe",
        None,
    ),
    grant_row(
        Method::POST,
        "/api/voice/transcribe",
        true,
        "audio_transcribe",
        Some("daemon"),
    ),
];

/// One grant row with no broker operation.
const fn grant_row(
    method: Method,
    path: &'static str,
    effectful: bool,
    name: &'static str,
    mode: Option<&'static str>,
) -> GrantRequirement {
    GrantRequirement {
        method,
        path,
        effectful,
        required: RequiredCapability {
            name,
            mode,
            operation: None,
        },
    }
}

/// A fresh test claimant binding [`GRANT_ROWS`], so its record holds one replay run's admissions
/// only. It stands in for the families that do not bind their grant routes yet; the code-index
/// routes are the live code-index family's.
fn grant_claimant() -> &'static GrantClaimant {
    GrantClaimant::leak_with(
        "grant_claimant",
        &["/api/embeddings", "/api/llm", "/api/voice"],
        &GRANT_ROWS,
        &[],
    )
}

/// The admission a claimant-served success must show.
#[derive(Clone, Copy, Debug)]
enum Admits {
    /// A runtime-grant caller whose principal kind and project are the presented grant's.
    PresentedGrant,
    /// A caller of this class.
    Class(CallerClass),
}

/// The grant-group cases Python recorded as a success. The claimant serves them, but no native
/// family serves their bodies yet: the owning family's replay proves those. While the claimant
/// serves one, its body and the body-derived headers are left out of the comparison and the
/// claimant's record must show exactly the listed admission instead.
const CLAIMANT_SUCCESSES: [(&str, Admits); 4] = [
    ("a1_runtime_grant_presented_ok", Admits::PresentedGrant),
    (
        "callers_get_embeddings_doctor_grant_for_seat",
        Admits::PresentedGrant,
    ),
    (
        "callers_get_embeddings_status_grant_for_seat",
        Admits::PresentedGrant,
    ),
    (
        "callers_browser_embeddings_status",
        Admits::Class(CallerClass::BrowserConfined),
    ),
];

/// The headers a success's body decides, which the claimant's own body would decide instead.
const BODY_HEADERS: [&str; 2] = ["content-type", "content-length"];

/// The admission summary [`Admits`] expects of a case sent with `headers`, as the claimant's
/// `summary` writes it: a prefix for a grant (the bearer follows), the whole line for a class.
fn expected_admission(admits: Admits, headers: &[(String, String)]) -> Result<String, String> {
    match admits {
        Admits::PresentedGrant => {
            let raw = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(GRANT_HEADER))
                .map(|(_, value)| value)
                .ok_or("the case presents no grant")?;
            let grant = decode_grant_header(raw).map_err(|error| error.to_string())?;
            Ok(format!(
                "grant {:?} {} ",
                grant.principal.kind, grant.principal.project_id
            ))
        }
        Admits::Class(class) => Ok(format!("{class:?}")),
    }
}

/// Whether the claimant served exactly one request, admitted as `expected` says.
fn served_once(served: &[Served], expected: &str) -> Result<(), String> {
    let [(summary, _)] = served else {
        return Err(format!(
            "the claimant served {} requests, not one",
            served.len()
        ));
    };
    let matches = if expected.ends_with(' ') {
        summary.starts_with(expected)
    } else {
        summary == expected
    };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "the claimant admitted {summary:?}, not {expected:?}"
        ))
    }
}

/// The replay groups, each turned green by its own later commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Challenge,
    HandshakeManaged,
    Renewal,
    Maintenance,
    Config,
    ConfigSchema,
    ConfigReads,
    ConfigExport,
    ConfigPatch,
    ConfigDocuments,
    GrantRoutes,
    Nonce,
}

/// Every group, in the order the case map pins them.
const GROUPS: [Group; 12] = [
    Group::Challenge,
    Group::HandshakeManaged,
    Group::Renewal,
    Group::Maintenance,
    Group::Config,
    Group::ConfigSchema,
    Group::ConfigReads,
    Group::ConfigExport,
    Group::ConfigPatch,
    Group::ConfigDocuments,
    Group::GrantRoutes,
    Group::Nonce,
];

/// Where a case sits: in one group, or excluded for a named reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    In(Group),
    Deferred(&'static str),
    Excluded(&'static str),
}

/// The expired-seat renewal cases (`agent_run_expired` handshakes) and the maintenance-principal
/// handshake, which sit in their own groups.
const RENEWAL_PREFIX: &str = "a1_runtime_handshake_renewal_";
const MAINTENANCE_PREFIX: &str = "a1_runtime_handshake_maintenance_";

/// The A1 and callers HTTP cases this harness owns, in manifest order.
fn owned_cases() -> Vec<Case> {
    corpus::load_manifest(&v3_manifest())
        .expect("v3 manifest")
        .into_iter()
        .filter(|case| {
            case.family == "a1_config"
                || case.name == "config_values_patch"
                || (case.kind == Kind::Http
                    && (case.family == "a1_runtime"
                        || (case.family == "callers" && callers_owned(case))))
        })
        .collect()
}

fn method_and_path(case: &Case) -> (Method, String) {
    let spec = case
        .request
        .as_ref()
        .expect("an http case carries a request");
    let method =
        Method::from_bytes(spec["method"].as_str().expect("method").as_bytes()).expect("a method");
    (method, spec["path"].as_str().expect("path").to_owned())
}

/// A callers case on a runtime route or a runtime-grant route, or a signed request on the
/// protected-runs route (the `callers_signed_*` spenders).
fn callers_owned(case: &Case) -> bool {
    let (method, path) = method_and_path(case);
    path.starts_with("/api/runtime/")
        || path.starts_with("/api/config/")
        || match_grant_route(&method, &path).is_some()
        || (path == PROTECTED_RUNS_PATH && signed_credential(case))
}

/// Whether the case's recorded credential is a signed request, valid or invalid.
fn signed_credential(case: &Case) -> bool {
    let credential = recording(&case.name)["credential"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    credential.starts_with("signed:") || credential.starts_with("invalid:signed_")
}

fn config_placement(case: &Case) -> Placement {
    use Group::*;
    use Placement::{Deferred, Excluded, In};

    if case.name == "a1_config_build_root_refused" {
        return Deferred("build-root refusal");
    }
    match case.ledger_key.as_deref() {
        Some("HTTP GET /api/config/schema") => In(ConfigSchema),
        Some(
            "HTTP GET /api/config/values"
            | "HTTP GET /api/config/ui-settings"
            | "HTTP GET /api/config/tool-approvals/global"
            | "HTTP GET /api/config/effective",
        ) => In(ConfigReads),
        Some("HTTP GET /api/config/template" | "HTTP POST /api/config/export") => In(ConfigExport),
        Some("HTTP PATCH /api/config/values") => In(ConfigPatch),
        Some("HTTP PUT /api/config/template" | "HTTP POST /api/config/import") => {
            In(ConfigDocuments)
        }
        Some(
            "HTTP GET /api/config/prompts"
            | "HTTP GET /api/config/prompts/{path:path}"
            | "HTTP PUT /api/config/prompts/{path:path}"
            | "HTTP DELETE /api/config/prompts/{path:path}",
        ) => Excluded("prompt routes belong to their own family"),
        Some(
            "HTTP GET /api/config/secrets"
            | "HTTP POST /api/config/secrets"
            | "HTTP DELETE /api/config/secrets/{name}",
        ) => Excluded("secret routes belong to their own family"),
        Some("HTTP POST /api/config/validation-detection/preview") => {
            Excluded("validation preview belongs to its own family")
        }
        Some("HTTP PUT /api/config/generation-endpoints/{endpoint_name}/activate") => {
            Excluded("generation routes belong to their own family")
        }
        Some(
            "MCP gobby-config:get_config_schema"
            | "MCP gobby-config:get_config_values"
            | "MCP gobby-hub:get_machine_id",
        ) => Excluded("MCP config and hub tools belong to the tool port"),
        _ => panic!("{} has no config group: {:?}", case.name, case.ledger_key),
    }
}

fn placement(case: &Case) -> Placement {
    if case.target == "backend" {
        return Placement::Excluded(
            "sent to the Python listener directly, never through the front door",
        );
    }
    if case.family == "a1_config" || case.name == "config_values_patch" {
        return config_placement(case);
    }
    let (method, path) = method_and_path(case);
    if path.starts_with("/api/config/") {
        return config_placement(case);
    }
    let group = match path.as_str() {
        "/api/runtime/handshake/challenge" => Group::Challenge,
        HANDSHAKE_PATH if case.name.starts_with(RENEWAL_PREFIX) => Group::Renewal,
        HANDSHAKE_PATH if case.name.starts_with(MAINTENANCE_PREFIX) => Group::Maintenance,
        HANDSHAKE_PATH => Group::HandshakeManaged,
        "/api/runtime/config" => Group::Config,
        SIGNED_NONCE_PATH | PROTECTED_RUNS_PATH => Group::Nonce,
        _ if match_grant_route(&method, &path).is_some() => Group::GrantRoutes,
        _ => panic!("{} on {method} {path} has no group", case.name),
    };
    Placement::In(group)
}

fn group_cases(group: Group) -> Vec<Case> {
    owned_cases()
        .into_iter()
        .filter(|case| placement(case) == Placement::In(group))
        .collect()
}

/// The raw recording file of a case, for the seed steps the loader does not keep.
fn recording(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/v3")
        .join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(&path).expect("a recording file")).expect("json")
}

/// The outcome of one native replay.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Match,
    /// No native family answered: the request, or the request that mints or seeds its
    /// credential, reached the down backend.
    NotNative(String),
    /// The native answer differs from the recording at this pointer.
    Diff(String),
    /// The harness could not replay the case as the recorder did.
    Gap(String),
}

/// One answer from the door: the status, every header and the body bytes.
pub(super) struct Answer {
    pub(super) status: u16,
    headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

impl Answer {
    fn header(&self, wanted: &str) -> Option<String> {
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_str())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// Whether this is the front door's own backend-down answer: the request was proxied, so no
    /// native family claimed it.
    fn proxied(&self) -> bool {
        let body = self.json();
        self.status == 503 && body["status"] == "unavailable" && body["backend"]["state"] == "down"
    }

    /// The recorded answer shape: the status, the allowlisted headers (and the CORS headers
    /// when the case keeps them) and the body by its content type.
    fn document(&self, cors_headers: bool) -> Result<Value, String> {
        let mut headers = serde_json::Map::new();
        for name in RESPONSE_HEADER_ALLOWLIST {
            if let Some(value) = self.header(name) {
                headers.insert((*name).to_owned(), Value::String(value));
            }
        }
        if cors_headers {
            let names: BTreeSet<String> = self
                .headers
                .iter()
                .map(|(name, _)| name.to_ascii_lowercase())
                .filter(|name| name.starts_with("access-control-"))
                .collect();
            for name in names {
                if let Some(value) = self.header(&name) {
                    headers.insert(name, Value::String(value));
                }
            }
        }
        let content_type = self.header("content-type");
        let body = if self.body.is_empty() {
            Value::Null
        } else if is_json(content_type.as_deref()) {
            serde_json::from_slice(&self.body).map_err(|error| format!("a JSON body: {error}"))?
        } else {
            Value::String(String::from_utf8_lossy(&self.body).into_owned())
        };
        Ok(json!({"status": self.status, "headers": headers, "body": body}))
    }
}

/// Sends one request through the door: the replay's Host, then `headers`, then the request's own
/// headers, with a JSON body as the recorder's client sends one.
pub(super) async fn exchange(
    door: &FrontDoor,
    spec: &Value,
    headers: &[(String, String)],
) -> Answer {
    let mut spec = spec.clone();
    if spec.get("query").is_none_or(Value::is_null) {
        spec["query"] = json!({});
    }
    let method =
        Method::from_bytes(spec["method"].as_str().unwrap_or("GET").as_bytes()).expect("a method");
    let (body, json_body) = match &spec["body"] {
        Value::Null => (Vec::new(), false),
        other => (serde_json::to_vec(other).expect("a body"), true),
    };
    let mut request = Request::builder()
        .method(method)
        .uri(request_target(&spec))
        .body(Body::from(body))
        .expect("a request");
    let map = request.headers_mut();
    map.insert("host", HeaderValue::from_static(HOST));
    if json_body {
        map.insert("content-type", HeaderValue::from_static("application/json"));
    }
    let recorded = spec["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned()));
    for (name, value) in headers.iter().cloned().chain(recorded) {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(&value).expect("a header value"),
        );
    }
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("a response body")
        .to_bytes()
        .to_vec();
    Answer {
        status,
        headers,
        body,
    }
}

pub(super) fn bearer(value: &str) -> (String, String) {
    ("Authorization".to_owned(), format!("Bearer {value}"))
}

fn header(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

fn now_seconds() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs(),
    )
    .expect("the clock fits in an i64")
}

/// `secrets.token_urlsafe(48)`: a run-generated value no daemon holds.
fn random_text() -> String {
    let mut bytes = [0_u8; 48];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A credential as built for a case: its headers, or the reason it could not be built natively
/// because the request that mints it reached the down backend.
enum Minted {
    Headers(Vec<(String, String)>),
    Proxied(String),
}

/// What a recipe reads: the door to mint through, the run database, the home, the operator's
/// key, the break-glass value, the door's class B registry and the case's seeds.
struct Recipe<'a> {
    door: &'a FrontDoor,
    db: &'a Client,
    class_b: &'a BrowserTestingRegistry,
    home: &'a Path,
    operator: &'a str,
    break_glass: &'a str,
    seeded: &'a Seeded,
}

impl Recipe<'_> {
    fn principal(&self, label: &str) -> Result<&seed::Principal, String> {
        self.seeded
            .principals
            .get(label)
            .ok_or_else(|| format!("no seeded principal {label:?}"))
    }

    /// The case's one seeded agent-run principal, which a signed invalid form signs as.
    fn signing_seat(&self) -> Result<&seed::Principal, String> {
        let seats: Vec<&seed::Principal> = self
            .seeded
            .principals
            .values()
            .filter(|principal| principal.run_id.is_some())
            .collect();
        match seats.as_slice() {
            [seat] => Ok(seat),
            _ => Err(format!(
                "a signed form signs as one agent-run seat, not {}",
                seats.len()
            )),
        }
    }

    fn token(&self, principal: &seed::Principal, kind: &str, ttl: i64) -> String {
        let now = now_seconds();
        let (run, execution) = match kind {
            "agent_run" => (principal.run_id.as_deref(), None),
            "tool_chat" => (
                None,
                Some(
                    principal
                        .execution_id
                        .as_deref()
                        .or(principal.run_id.as_deref())
                        .unwrap_or(&principal.session_id),
                ),
            ),
            // `issue_maintenance_api_token`: the execution is both owner and session.
            "maintenance" => (None, principal.execution_id.as_deref()),
            _ => (None, None),
        };
        let session = match kind {
            "maintenance" => execution.unwrap_or_default(),
            _ => principal.session_id.as_str(),
        };
        let project = if matches!(kind, "tool_chat" | "maintenance") {
            self.seeded.project_id.as_str()
        } else {
            principal.project_id.as_str()
        };
        mint_agent_token(
            &SIGNING_KEY,
            &AgentTokenClaims {
                session_id: session,
                project_id: project,
                machine_id: MACHINE,
                iat: now,
                exp: now + ttl,
                agent_run_id: run,
                managed_execution_id: execution,
                kind: Some(kind),
            },
        )
    }

    /// A run token's headers: the bearer, the run and session, and the caller project when bound.
    /// The recorder names the project in `X-Gobby-Project-Id`, which a case's own header replaces.
    fn run_headers(
        &self,
        principal: &seed::Principal,
        ttl: i64,
        bound: bool,
    ) -> Vec<(String, String)> {
        let mut headers = vec![
            bearer(&self.token(principal, "agent_run", ttl)),
            header(
                AGENT_RUN_HEADER,
                principal.run_id.as_deref().unwrap_or_default(),
            ),
            header(SESSION_HEADER, &principal.session_id),
        ];
        if bound {
            headers.push(header(TARGET_PROJECT_HEADER, &principal.project_id));
        }
        headers
    }

    /// The headers `credential`'s recipe sends (`recorder_v3_credentials.credential_headers`).
    async fn headers(&self, credential: &str) -> Result<Minted, String> {
        let (kind, label) = credential.split_once(':').unwrap_or((credential, ""));
        let headers = match (kind, label) {
            ("none", _) => vec![],
            // "operator" and "machine:bootstrap" are the recordings' labels for the bootstrap key.
            ("operator", _) | ("machine", "bootstrap") => vec![bearer(self.operator)],
            ("api_key", "minted") => vec![bearer(&self.minted_key().await?)],
            ("break_glass", _) => vec![header(BREAK_GLASS_HEADER, self.break_glass)],
            ("grant", _) => match self.operator_grant().await? {
                Ok(grant) => vec![
                    bearer(self.operator),
                    header(GRANT_HEADER, &encode(&grant)?),
                ],
                Err(reason) => return Ok(Minted::Proxied(reason)),
            },
            ("invalid", "grant_foreign") => vec![header(GRANT_HEADER, &random_text())],
            ("invalid", form) if form.starts_with("grant_") => {
                return self.invalid_grant(form).await;
            }
            ("invalid", "signed_bad_mac" | "signed_reused_nonce") => {
                return self.signed(self.signing_seat()?).await;
            }
            ("signed", label) => return self.signed(self.principal(label)?).await,
            ("cookie" | "cookie_revoked", _) => {
                return self.class_a_cookie(kind == "cookie_revoked").await;
            }
            ("browser", label) => return Ok(self.class_b_cookie(self.principal(label)?)),
            ("session", label) => {
                let principal = self.principal(label)?;
                vec![
                    bearer(&self.token(principal, "session", TOKEN_MAX_TTL_SECONDS)),
                    header(SESSION_HEADER, &principal.session_id),
                    header(TARGET_PROJECT_HEADER, &principal.project_id),
                ]
            }
            ("agent_run", label) => {
                self.run_headers(self.principal(label)?, TOKEN_MAX_TTL_SECONDS, true)
            }
            ("agent_run_unbound", label) => {
                self.run_headers(self.principal(label)?, TOKEN_MAX_TTL_SECONDS, false)
            }
            ("agent_run_expired", label) => {
                self.run_headers(self.principal(label)?, EXPIRED_RUN_TTL_SECONDS, true)
            }
            ("grant_for", label) => {
                let principal = self.principal(label)?;
                let mut run = self.run_headers(principal, TOKEN_MAX_TTL_SECONDS, true);
                match self.handshake_grant(&run, &principal.project_id).await? {
                    Ok(grant) => run.push(header(GRANT_HEADER, &encode(&grant)?)),
                    Err(reason) => return Ok(Minted::Proxied(reason)),
                }
                run
            }
            ("tool", label) => {
                let principal = self.principal(label)?;
                if principal.kind != "tool" {
                    return Err(format!("principal {label:?} is not a tool seat"));
                }
                vec![
                    bearer(&self.token(principal, "tool_chat", TOOL_TTL_SECONDS)),
                    header(
                        MANAGED_EXECUTION_HEADER,
                        principal.execution_id.as_deref().unwrap_or_default(),
                    ),
                    header(SESSION_HEADER, &principal.session_id),
                    header(TARGET_PROJECT_HEADER, &principal.project_id),
                ]
            }
            // `recorder_v3_credentials._maintenance_token`: the bearer alone.
            ("maintenance", label) => {
                let principal = self.principal(label)?;
                if principal.kind != "maintenance" {
                    return Err(format!("principal {label:?} is not a maintenance seat"));
                }
                vec![bearer(&self.token(
                    principal,
                    "maintenance",
                    TOOL_TTL_SECONDS,
                ))]
            }
            _ => return Err(format!("no native recipe for credential {credential}")),
        };
        Ok(Minted::Headers(headers))
    }

    /// A second API key of the machine's owner, beside the bootstrap key.
    async fn minted_key(&self) -> Result<String, String> {
        let mut seed = [0; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        let key = api_key_format::encode(&seed);
        self.db
            .execute(
                "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'minted')",
                &[
                    &seed::TEST_USER,
                    &seed::MACHINE,
                    &api_key_format::hash(&key),
                    &api_key_format::hint(&key),
                ],
            )
            .await
            .map_err(|error| format!("insert a minted key: {error}"))?;
        Ok(key)
    }

    /// A grant the handshake issues to `headers` for `project` on this machine
    /// (`recorder_v3_support.mint_runtime_grant`); the inner error names a proxied mint.
    async fn handshake_grant(
        &self,
        headers: &[(String, String)],
        project: &str,
    ) -> Result<Result<GrantBundle, String>, String> {
        let spec = json!({
            "method": "POST",
            "path": HANDSHAKE_PATH,
            "headers": {},
            "body": {"machine_id": MACHINE, "project_id": project},
        });
        let answer = exchange(self.door, &spec, headers).await;
        if answer.proxied() {
            return Ok(Err(
                "proxied while minting the credential's runtime grant".to_owned()
            ));
        }
        if answer.status != 200 {
            return Err(format!(
                "the minting handshake answered HTTP {}",
                answer.status
            ));
        }
        let grant =
            serde_json::to_vec(&answer.json()["grant"]).map_err(|error| error.to_string())?;
        parse_grant_json(&grant)
            .map(Ok)
            .map_err(|error| format!("the minted grant: {error}"))
    }

    /// The operator's grant for the E2E project, as the `grant` recipe mints it.
    async fn operator_grant(&self) -> Result<Result<GrantBundle, String>, String> {
        self.handshake_grant(&[bearer(self.operator)], E2E_PROJECT)
            .await
    }

    /// The minted grant changed as `form` names (`recorder_v3_credentials._invalid_grant`).
    async fn invalid_grant(&self, form: &str) -> Result<Minted, String> {
        let grant = match self.operator_grant().await? {
            Ok(grant) => grant,
            Err(reason) => return Ok(Minted::Proxied(reason)),
        };
        let presented = if form == "grant_revoked" {
            self.revoke(&grant).await?;
            grant
        } else {
            let secret = self.signing_secret(&grant.deployment.token).await?;
            if form == "grant_tampered" {
                let mut tampered = grant.clone();
                tampered.signature = flip_hex(&grant.signature)?;
                if signature_matches(&tampered, secret.as_bytes()) {
                    return Err("the tampered grant still verifies".to_owned());
                }
                tampered
            } else {
                let changed = changed_grant(grant, form)?;
                sign_grant(&changed, secret.as_bytes()).map_err(|error| error.to_string())?
            }
        };
        Ok(Minted::Headers(vec![
            bearer(self.operator),
            header(GRANT_HEADER, &encode(&presented)?),
        ]))
    }

    /// `deployment_runtime.grant_signing_secret` of the grant's deployment, as the daemon reads it.
    async fn signing_secret(&self, token: &str) -> Result<String, String> {
        let row = self
            .db
            .query_one(
                "SELECT grant_signing_secret FROM deployment_runtime WHERE deployment_token = $1",
                &[&token],
            )
            .await
            .map_err(|error| format!("the grant signing secret: {error}"))?;
        Ok(row.get(0))
    }

    /// Revokes the grant's interactive generation (`ManagedCredentialManager.revoke_interactive`).
    async fn revoke(&self, grant: &GrantBundle) -> Result<(), String> {
        let generation = grant
            .credential_generation()
            .and_then(|generation| i32::try_from(generation).ok())
            .ok_or("the minted grant names no interactive credential generation")?;
        let row = self
            .db
            .query_opt(
                "SELECT managed_execution_id::text FROM \
                 gobby_agent_auth.lookup_interactive_principal($1::text, $2::text::uuid, \
                 $3::text::uuid, $4::integer)",
                &[
                    &grant.deployment.token,
                    &grant.principal.machine_id,
                    &grant.principal.project_id,
                    &generation,
                ],
            )
            .await
            .map_err(|error| format!("look up the grant's principal: {error}"))?
            .ok_or("the minted grant's principal is not bound")?;
        let execution: String = row.get(0);
        let revoked: i32 = self
            .db
            .query_one(
                "SELECT gobby_agent_auth.revoke_principal($1::text::uuid, $2::integer)",
                &[&execution, &generation],
            )
            .await
            .map_err(|error| format!("revoke the grant's principal: {error}"))?
            .get(0);
        if revoked < 1 {
            return Err(format!("the revoke of the minted grant revoked {revoked}"));
        }
        Ok(())
    }

    /// A signed request's headers (`recorder_v3_credentials.signed_headers`): a nonce the door
    /// issues for the seat's run token payload, then a MAC over the request.
    async fn signed(&self, principal: &seed::Principal) -> Result<Minted, String> {
        let token = self.token(principal, "agent_run", TOKEN_MAX_TTL_SECONDS);
        let payload = token
            .split('.')
            .nth(1)
            .ok_or("the run token has no payload")?;
        let spec = json!({
            "method": "POST",
            "path": SIGNED_NONCE_PATH,
            "headers": {},
            "body": {"payload": payload},
        });
        let answer = exchange(self.door, &spec, &[]).await;
        if answer.proxied() {
            return Ok(Minted::Proxied(
                "proxied while minting the signed request's nonce".to_owned(),
            ));
        }
        Err(format!(
            "the nonce route answered HTTP {} natively; the signed MAC recipe lands with the \
             native signed service (plan commit 28)",
            answer.status
        ))
    }

    /// A class A `gobby_session` cookie for the operator, seeded as Python's sign-in exchange
    /// stores it (`AuthStore.create_session`, src/gobby/storage/auth.py:28-52: id, user_id,
    /// token_hash, expires_at and remember_me false) and deleted again when `revoked`, as
    /// logout's `delete_session` leaves it (auth.py:86-91). No native sign-in link exists yet;
    /// when AUTH's lands, this recipe mints through it again and the seed goes. The blocking
    /// `insert_session` helpers (admission_cookie.rs:259, callers_replay.rs:1111) cannot run
    /// inside this harness's runtime, so the same statement runs here on the async client.
    async fn class_a_cookie(&self, revoked: bool) -> Result<Minted, String> {
        let cookie = random_text();
        let hash = token_hash(&cookie);
        self.db
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour', false)",
                &[&seed::TEST_USER, &hash],
            )
            .await
            .map_err(|error| format!("seed the session row: {error}"))?;
        if revoked {
            self.db
                .execute("DELETE FROM auth_sessions WHERE token_hash = $1", &[&hash])
                .await
                .map_err(|error| format!("log the seeded session out: {error}"))?;
        }
        Ok(Minted::Headers(cookie_headers(&cookie)))
    }

    /// A class B cookie for `principal`'s session token, minted by the door's native registry
    /// from the claims Python's exchange verifies (routes/browser_sign_in.py:203-220). Python
    /// keeps class B cookies in memory and writes no row.
    fn class_b_cookie(&self, principal: &seed::Principal) -> Minted {
        let now = now_seconds();
        let claims = AgentClaims {
            kind: SESSION_TOKEN_KIND.to_owned(),
            session_id: principal.session_id.clone(),
            project_id: principal.project_id.clone(),
            machine_id: MACHINE.to_owned(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: now,
            exp: now + TOKEN_MAX_TTL_SECONDS,
        };
        Minted::Headers(cookie_headers(&self.class_b.mint(seed::TEST_USER, &claims)))
    }
}

/// The headers a browser sends with `cookie`.
fn cookie_headers(cookie: &str) -> Vec<(String, String)> {
    vec![
        header("Cookie", &format!("{COOKIE_NAME}={cookie}")),
        header("Origin", ALLOWED_ORIGIN),
    ]
}

fn encode(grant: &GrantBundle) -> Result<String, String> {
    encode_grant_header(grant).map_err(|error| error.to_string())
}

/// `text` with its last hex digit's low bit flipped (`recorder_v3_credentials._flip_hex`).
fn flip_hex(text: &str) -> Result<String, String> {
    let last = text.chars().last().ok_or("an empty value to change")?;
    let digit = last
        .to_digit(16)
        .ok_or("a value that does not end in a hex digit")?;
    let flipped = char::from_digit(digit ^ 1, 16).ok_or("a hex digit")?;
    Ok(format!("{}{flipped}", &text[..text.len() - 1]))
}

/// The minted grant with the one field `form` names changed, not yet re-signed
/// (`recorder_v3_credentials._changed_grant`).
fn changed_grant(mut grant: GrantBundle, form: &str) -> Result<GrantBundle, String> {
    match form {
        "grant_wrong_deployment" => grant.deployment.token = flip_hex(&grant.deployment.token)?,
        "grant_wrong_schema" => grant.schema_identity.latest_version += 1,
        "grant_wrong_api_contract" => grant.api_contract += 1,
        "grant_stale_epoch" => grant.deployment.fencing_epoch -= 1,
        "grant_expired" => {
            let shift = grant.expires_at - grant.issued_at + EXPIRED_GRANT_MARGIN_SECONDS;
            grant.issued_at -= shift;
            grant.expires_at -= shift;
        }
        other => return Err(format!("the invalid form {other} has no native recipe")),
    }
    Ok(grant)
}

/// The request with each seeded placeholder resolved (`recorder_v3_seeds.resolve_placeholders`):
/// a run's id, a session's id, and the payload of a run token minted for the seat.
fn resolved(value: &Value, recipe: &Recipe<'_>) -> Result<Value, String> {
    Ok(match value {
        Value::String(text) => {
            let mut text = text.clone();
            for (label, principal) in &recipe.seeded.principals {
                text = text.replace(&format!("@session_id:{label}@"), &principal.session_id);
                if let Some(run) = &principal.run_id {
                    text = text.replace(&format!("@run_id:{label}@"), run);
                    let marker = format!("@run_payload:{label}@");
                    if text.contains(&marker) {
                        let token = recipe.token(principal, "agent_run", TOKEN_MAX_TTL_SECONDS);
                        let payload = token.split('.').nth(1).unwrap_or_default().to_owned();
                        text = text.replace(&marker, &payload);
                    }
                }
            }
            for marker in ["@run_id:", "@session_id:", "@user_id:", "@run_payload:"] {
                if text.contains(marker) {
                    return Err(format!("an unresolved seed placeholder in {text:?}"));
                }
            }
            Value::String(text)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| resolved(item, recipe))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| Ok((key.clone(), resolved(item, recipe)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

/// A `db_delta` entry's table as the recorder snapshots it (`recorder_v3_delta.snapshot_table`):
/// the entry's columns in its snapshot order, each value in its JSON form.
async fn snapshot(db: &Client, entry: &Value) -> Result<Vec<Row>, String> {
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let columns: Vec<&str> = entry["columns"]
        .as_array()
        .ok_or("a db_delta entry that selects every column has no native snapshot")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let order: Vec<&str> = entry
        .get("order_by")
        .unwrap_or(&entry["key"])
        .as_array()
        .ok_or("a db_delta entry has no key")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let table = entry["table"]
        .as_str()
        .ok_or("a db_delta entry has no table")?;
    let table = table.split('.').map(quote).collect::<Vec<_>>().join(".");
    let pairs = columns
        .iter()
        .map(|column| format!("'{}', {}", column.replace('\'', "''"), quote(column)))
        .collect::<Vec<_>>()
        .join(", ");
    let order = order
        .iter()
        .map(|column| quote(column))
        .collect::<Vec<_>>()
        .join(", ");
    let rows = db
        .query(
            &format!("SELECT json_build_object({pairs})::text FROM {table} ORDER BY {order}"),
            &[],
        )
        .await
        .map_err(|error| format!("snapshot {table}: {error}"))?;
    rows.iter()
        .map(|row| {
            let text: String = row.get(0);
            match serde_json::from_str(&text) {
                Ok(Value::Object(map)) => Ok(map),
                _ => Err(format!("a snapshot row of {table} is not an object")),
            }
        })
        .collect()
}

/// The files a case's side effects watch, before or after its request.
fn side_snapshots(case: &Case, home: &Path) -> Result<Vec<BTreeMap<String, String>>, String> {
    case.side_effects
        .iter()
        .map(|effect| match effect["channel"].as_str() {
            Some("files_home_write") => home_root_snapshot(home, &effect["match"])
                .map_err(|error| format!("a side-effect snapshot: {error}")),
            other => Err(format!("the {other:?} side effect has no native capture")),
        })
        .collect()
}

/// The comparison of one native answer against its recording, as `classify` compares a replay:
/// the recorded side with its masks, the observed side normalized by the case's rules. The
/// recording's vector store token stands for the URL the run published. A `bodiless` comparison
/// leaves the body and [`BODY_HEADERS`] out on both sides.
fn compare(
    case: &Case,
    observed: &Value,
    db_delta: &[Value],
    side_effects: &[Value],
    run_url: &str,
    bodiless: bool,
) -> Result<Option<String>, String> {
    let window = open_window();
    let recorded_db = recorded_db_delta(case).map_err(|error| format!("{error:?}"))?;
    let recorded_side = recorded_side_effects(case).map_err(|error| format!("{error:?}"))?;
    let recorded = case
        .response
        .as_ref()
        .ok_or("the case records no response")?;
    let mut recorded: Value =
        serde_json::from_str(&recorded.to_string().replace(VECTORS_TOKEN, VECTORS_URL))
            .map_err(|error| error.to_string())?;
    // The recorded hub port follows the isolated database selected for this run.
    // Preserve the rest of the recorded DSN, including its redaction placeholders.
    if let Some(dsn) = recorded.pointer_mut("/body/grant/capabilities/postgres/dsn")
        && let Some((prefix, suffix)) = dsn.as_str().and_then(|dsn| dsn.split_once(" port=60892"))
        && (suffix.is_empty() || suffix.starts_with(" "))
    {
        let config = run_url
            .parse::<tokio_postgres::Config>()
            .map_err(|_| "invalid PostgreSQL replay URL")?;
        let [port] = config.get_ports() else {
            return Err("PostgreSQL replay URL must specify one hub port".into());
        };
        *dsn = Value::String(format!("{prefix} port={port}{suffix}"));
    }
    // A grant's schema identity is build-derived: the build that answers decides it, as the v2
    // replay's `REPLAY_BUILD_MASKS` says (tests/contracts/http_corpus.py). The recorded identity
    // is the recording head's, so the expected one is this build's.
    if let Some(identity) = recorded.pointer_mut("/body/grant/schema_identity") {
        *identity =
            serde_json::to_value(expected_schema_identity()).map_err(|error| error.to_string())?;
    }
    // Add Rust-only defaults to the expected copy of the Python values recording.
    if case.name == "a1_config_values_ok" {
        for path in ["/body/desired", "/body/active"] {
            let values = recorded
                .pointer_mut(path)
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("the config values recording must contain {path}"))?;
            for (namespace, defaults) in [
                (
                    "mcp_discovery",
                    json!({"failure_suggestion_timeout_ms": 5000, "vector_page_size": 100}),
                ),
                (
                    "node",
                    json!({
                        "enrollment_max_response_bytes": 65536,
                        "service_command_timeout_seconds": 15,
                    }),
                ),
                (
                    "gobby-daemon",
                    json!({"node_release_manifest_max_bytes": 1048576}),
                ),
            ] {
                if values.contains_key(namespace) {
                    return Err(format!(
                        "the config values recording now contains {path}/{namespace}"
                    ));
                }
                values.insert(namespace.to_owned(), defaults);
            }
            let worker = values
                .get_mut("python_worker")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("the recording must contain {path}/python_worker"))?;
            if worker.insert("place_wait_ms".into(), json!(1000)).is_some() {
                return Err(format!(
                    "the config values recording now contains {path}/python_worker/place_wait_ms"
                ));
            }
        }
    }
    let mut expected = normalize_document(
        &recorded_document(case, &recorded, &recorded_db, &recorded_side),
        &case.mask,
        &[],
        &window,
    )
    .map_err(|error| format!("{error:?}"))?;
    let mut actual = normalized_document(case, observed, db_delta, side_effects, &window)
        .map_err(|error| format!("{error:?}"))?;
    if bodiless {
        for document in [&mut expected, &mut actual] {
            let response = document
                .get_mut("response")
                .and_then(Value::as_object_mut)
                .ok_or("a comparison document carries a response")?;
            response.remove("body");
            if let Some(headers) = response.get_mut("headers").and_then(Value::as_object_mut) {
                for name in BODY_HEADERS {
                    headers.remove(name);
                }
            }
        }
    }
    Ok(first_difference(&expected, &actual).map(|pointer| {
        let at = |document: &Value| document.pointer(&pointer).cloned().unwrap_or(Value::Null);
        format!(
            "{pointer}: recorded {} observed {}",
            at(&expected),
            at(&actual)
        )
    }))
}

/// Replays one case in the recorder's order: seed, snapshot, mint the credential, send, snapshot,
/// compare.
async fn replay_case(case: &Case, recipe_base: &RunContext<'_>) -> Outcome {
    match try_replay_case(case, recipe_base).await {
        Ok(outcome) => outcome,
        Err(gap) => Outcome::Gap(gap),
    }
}

/// The run a group replays in.
pub(super) struct RunContext<'a> {
    pub(super) door: &'a FrontDoor,
    pub(super) db: &'a Client,
    pub(super) home: &'a Path,
    pub(super) run_url: &'a str,
    pub(super) operator: &'a str,
    break_glass: &'a str,
    /// The registry that mints and decides the door's class B cookies.
    class_b: &'a Arc<BrowserTestingRegistry>,
    /// The run's own test claimant, when its door has one.
    claimant: Option<&'static GrantClaimant>,
}

async fn try_replay_case(case: &Case, run: &RunContext<'_>) -> Result<Outcome, String> {
    if case.platform_http {
        return Err("a platform_http case has no native answer document".to_owned());
    }
    let raw = recording(&case.name);
    let steps = raw["seed"].as_array().cloned().unwrap_or_default();
    let seeded = seed::seed_case(run.db, run.home, run.run_url, &case.name, &steps).await?;
    let recipe = Recipe {
        door: run.door,
        db: run.db,
        class_b: run.class_b,
        home: run.home,
        operator: run.operator,
        break_glass: run.break_glass,
        seeded: &seeded,
    };
    for step in &seeded.http {
        let credential = step["credential"].as_str().unwrap_or("none");
        let spec = resolved(step, &recipe)?;
        let headers = match recipe.headers(credential).await? {
            Minted::Headers(headers) => headers,
            Minted::Proxied(reason) => {
                return Ok(Outcome::NotNative(format!("seed step: {reason}")));
            }
        };
        let answer = exchange(run.door, &spec, &headers).await;
        if answer.proxied() {
            return Ok(Outcome::NotNative(format!(
                "proxied while seeding {} {}",
                spec["method"], spec["path"]
            )));
        }
        if answer.status >= 400 {
            return Err(format!("the seed step answered HTTP {}", answer.status));
        }
    }
    let mut before = Vec::new();
    for entry in &case.db_delta {
        before.push(snapshot(run.db, entry).await?);
    }
    let files_before = side_snapshots(case, recipe.home)?;
    let spec = case
        .request
        .as_ref()
        .ok_or("an http case carries a request")?;
    let (spec, _, lengths) = expand_body_placeholders(&resolved(spec, &recipe)?, Value::Null)
        .map_err(|error| format!("{error:?}"))?;
    let credential = raw["credential"].as_str().unwrap_or("none");
    let headers = match recipe.headers(credential).await? {
        Minted::Headers(headers) => headers,
        Minted::Proxied(reason) => return Ok(Outcome::NotNative(reason)),
    };
    if let Some(claimant) = run.claimant {
        claimant.take_served();
    }
    let answer = exchange(run.door, &spec, &headers).await;
    let served = run
        .claimant
        .map(GrantClaimant::take_served)
        .unwrap_or_default();
    if answer.proxied() {
        return Ok(Outcome::NotNative(format!(
            "proxied: no native claim on {} {}",
            spec["method"].as_str().unwrap_or_default(),
            spec["path"].as_str().unwrap_or_default()
        )));
    }
    // A listed success is bodiless only while the claimant served it; a case a production family
    // serves compares in full.
    let admits = CLAIMANT_SUCCESSES
        .iter()
        .find(|(name, _)| *name == case.name)
        .map(|&(_, admits)| admits);
    let bodiless = match admits {
        Some(admits) if !served.is_empty() => {
            if let Err(difference) = served_once(&served, &expected_admission(admits, &headers)?) {
                return Ok(Outcome::Diff(difference));
            }
            true
        }
        _ => false,
    };
    let window = open_window();
    let mut db_delta = Vec::new();
    for (entry, before) in case.db_delta.iter().zip(&before) {
        let after = snapshot(run.db, entry).await?;
        db_delta.push(
            table_delta(before, &after, entry, &window).map_err(|error| format!("{error:?}"))?,
        );
    }
    let files_after = side_snapshots(case, recipe.home)?;
    let side_effects: Vec<Value> = case
        .side_effects
        .iter()
        .zip(files_before.iter().zip(&files_after))
        .map(|(effect, (before, after))| {
            Value::Array(home_captures(before, after, &effect["match"]))
        })
        .collect();
    // The recorder's registry writes the run's deployment token at its confined places
    // (Python `redact_confined`) before a response is stored.
    let held = [(
        "deployment_token".to_owned(),
        gobby_core::grant::deployment_token(recipe.home),
    )];
    let document = write_confined(&answer.document(case.cors_headers)?, declarations(), &held)
        .map_err(|error| format!("{error:?}"))?;
    let observed = contract_body_placeholders(document, &lengths, &case.b64json_answers);
    Ok(
        match compare(
            case,
            &observed,
            &db_delta,
            &side_effects,
            run.run_url,
            bodiless,
        )? {
            None => Outcome::Match,
            Some(difference) => Outcome::Diff(difference),
        },
    )
}

/// A tool seat seeded as `case_name`: its handshake request and its credential's headers.
pub(super) async fn tool_handshake(
    run: &RunContext<'_>,
    case_name: &str,
) -> Result<(Value, Vec<(String, String)>), String> {
    let steps = [
        json!({"project": {}}),
        json!({"principal": {"kind": "tool", "label": "seat"}}),
    ];
    let seeded = seed::seed_case(run.db, run.home, run.run_url, case_name, &steps).await?;
    let recipe = Recipe {
        door: run.door,
        db: run.db,
        class_b: run.class_b,
        home: run.home,
        operator: run.operator,
        break_glass: run.break_glass,
        seeded: &seeded,
    };
    let spec = json!({
        "method": "POST",
        "path": HANDSHAKE_PATH,
        "headers": {},
        "body": {"machine_id": MACHINE, "project_id": seeded.project_id},
    });
    match recipe.headers("tool:seat").await? {
        Minted::Headers(headers) => Ok((spec, headers)),
        Minted::Proxied(reason) => Err(reason),
    }
}

/// [`hub_door`] with the runtime family routed Native and a dead backend.
/// A door with a test claimant also binds its grant rows and presents grants to the run's seeded
/// deployment row signed with `grant_secret`; every other door is [`hub_door`]'s. Every native
/// door decides class B cookies itself, with `class_b`: the test-only native owner, where
/// production proxies class B cookies to Python until the cutover that switches the owner
/// (front_door/mod.rs:105-120).
fn native_door(
    pool: &Arc<Pool>,
    home: &Path,
    claimant: Option<&'static GrantClaimant>,
    grant_secret: &str,
    class_b: &Arc<BrowserTestingRegistry>,
) -> FrontDoor {
    let backend = DEAD_BACKEND.parse().expect("the dead backend address");
    let class_b = Some(Arc::clone(class_b));
    let Some(claimant) = claimant else {
        return door(
            pool,
            home,
            &[],
            backend,
            RouteBackend::Native,
            None,
            class_b,
        );
    };
    let grants = RunGrants {
        deployment_token: gobby_core::grant::deployment_token(home),
        signing_secret: grant_secret.to_owned(),
    };
    door(
        pool,
        home,
        &[claimant],
        backend,
        RouteBackend::Native,
        Some(grants),
        class_b,
    )
}

/// The production front door over the run: every selectable family plus `extra`, the runtime
/// family routed `runtime`, the hub's keys, agent authority and session cookies, and `backend`.
/// A Compare door logs under `home`.
pub(super) fn hub_door(
    pool: &Arc<Pool>,
    home: &Path,
    extra: &[&'static dyn RouteFamily<FrontDoorState>],
    backend: SocketAddr,
    runtime: RouteBackend,
) -> FrontDoor {
    door(pool, home, extra, backend, runtime, None, None)
}

/// [`hub_door`], with `grants` and the grant table of its families in the family context and the
/// code-index family routed Native when `grants` is given, and class B cookies decided natively
/// by `class_b` when it is given.
fn door(
    pool: &Arc<Pool>,
    home: &Path,
    extra: &[&'static dyn RouteFamily<FrontDoorState>],
    backend: SocketAddr,
    runtime: RouteBackend,
    grants: Option<RunGrants>,
    class_b: Option<Arc<BrowserTestingRegistry>>,
) -> FrontDoor {
    let mut state = door_state(pool, home, backend, class_b);
    if runtime == RouteBackend::Compare {
        state.compare_log = Some(Arc::new(CompareLog::open(home).expect("compare log")));
    }
    let mut families = selectable(Some(pool), home);
    if grants.is_some() {
        // The claimant fixture owns the same roots as the dormant AI and voice families.
        families.retain(|family| !matches!(family.name(), "ai" | "voice"));
    }
    families.extend_from_slice(extra);
    let mut routes = BTreeMap::from([("runtime".to_owned(), runtime)]);
    if let Some(grants) = grants {
        let table = GrantTable::build(&families, &surfaces())
            .unwrap_or_else(|error| panic!("the claimants' grant table: {error}"));
        state.context = Arc::new(grant_context(table, grants));
        // The live code-index family answers its own grant routes, so it is routed Native.
        routes.insert("code_index".to_owned(), RouteBackend::Native);
    }
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

/// The run's credentials over a down `backend`: API keys, sessions, agents, the break-glass file
/// and, with `class_b`, class B cookies.
fn door_state(
    pool: &Arc<Pool>,
    home: &Path,
    backend: SocketAddr,
    class_b: Option<Arc<BrowserTestingRegistry>>,
) -> FrontDoorState {
    let resolver: Arc<dyn KeyResolver> = Arc::new(PostgresKeyResolver::new(Arc::clone(pool)));
    let auth = Arc::new(
        AuthState::new(
            FRONT_DOOR_SECRET.to_owned(),
            Some(resolver),
            home.join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth)
        .with_credential_home(home.to_path_buf())
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(pool))))
        .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(pool))));
    if let Some(registry) = class_b {
        state = state.with_browser_testing(
            BrowserTestingOwner::Native,
            registry,
            Arc::new(HubAgentAuthority::new(Arc::clone(pool))),
        );
    }
    state
}

/// The grant service of a door with test claimants: the run's seeded deployment row is its
/// signing context, as Python's grant service holds it. No production grant service exists yet,
/// and Python's durable revocation callback (servers.py:577-595) is not ported, so no generation
/// reads revoked; no grant-group recording presents a revoked generation.
struct RunGrants {
    deployment_token: String,
    signing_secret: String,
}

impl GrantService for RunGrants {
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>> {
        Box::pin(async {
            Ok(Some(GrantContext {
                deployment_token: self.deployment_token.clone(),
                fencing_epoch: seed::FENCING_EPOCH,
                signing_secret: self.signing_secret.clone(),
                local_machine_id: Some(MACHINE.to_owned()),
            }))
        })
    }

    fn principal_revoked<'a>(
        &'a self,
        _grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async { Ok(false) })
    }
}

/// An unconfigured family context carrying `table` and `grants`.
fn grant_context(table: GrantTable, grants: RunGrants) -> FamilyContext {
    let mut extensions = ContextExtensions::new();
    extensions.insert(table);
    let service: Arc<dyn GrantService> = Arc::new(grants);
    extensions.insert(service);
    unconfigured_context(extensions)
}

/// An unconfigured family context carrying `extensions` and no worker.
fn unconfigured_context(extensions: ContextExtensions) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

pub(super) fn run_pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-a1-native-replay-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool"),
    )
}

/// Seeds the run and runs `body` in it; the roles the run created are read back either way.
async fn in_run<T>(
    url: &str,
    home: &Path,
    claimant: Option<&'static GrantClaimant>,
    body: impl AsyncFnOnce(&RunContext<'_>) -> Result<T, String>,
) -> (Result<T, String>, Vec<String>) {
    let (db, connection) = match tokio_postgres::connect(url, NoTls).await {
        Ok(pair) => pair,
        Err(error) => {
            return (
                Err(format!("connect the run database: {error}")),
                Vec::new(),
            );
        }
    };
    let driver = tokio::spawn(connection);
    let operator = api_key_format::encode(&OPERATOR_SEED);
    let break_glass = random_text();
    let outcomes = async {
        db.batch_execute("SET TIME ZONE 'UTC'")
            .await
            .map_err(|error| error.to_string())?;
        let grant_secret = random_text();
        seed::seed_run(&db, home, url, &operator, &grant_secret, &break_glass).await?;
        let pool = run_pool(url);
        let class_b = Arc::new(BrowserTestingRegistry::new());
        let door = native_door(&pool, home, claimant, &grant_secret, &class_b);
        let run = RunContext {
            door: &door,
            db: &db,
            home,
            run_url: url,
            operator: &operator,
            break_glass: &break_glass,
            class_b: &class_b,
            claimant,
        };
        body(&run).await
    }
    .await;
    let roles = seed::role_names(&db).await.unwrap_or_default();
    drop(db);
    driver.abort();
    (outcomes, roles)
}

/// Replays `group` in a fresh migrated run database and tears it down, with the roles it created,
/// before anything is asserted. A `claimant` belongs to this run alone.
fn replay_group(group: Group, claimant: Option<&'static GrantClaimant>) -> Vec<(String, Outcome)> {
    let cases = group_cases(group);
    let outcomes = in_fresh_run(claimant, async |run| {
        let mut outcomes = Vec::new();
        for case in &cases {
            outcomes.push((case.name.clone(), replay_case(case, run).await));
        }
        Ok(outcomes)
    });
    assert_eq!(
        outcomes.len(),
        cases.len(),
        "{group:?}: every case is replayed"
    );
    outcomes
}

/// Runs `body` in a fresh migrated run database and tears it down, with the roles it created,
/// before anything is asserted. The door carries `claimant` when one is given.
pub(super) fn in_fresh_run<T>(
    claimant: Option<&'static GrantClaimant>,
    body: impl AsyncFnOnce(&RunContext<'_>) -> Result<T, String>,
) -> T {
    let hub = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
    let guard = check_test_hub(Some(&hub), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let home = tempfile::tempdir().expect("a Gobby home");
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("the signing key");
    let url = run.url().to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let (outcomes, roles) = runtime.block_on(in_run(&url, home.path(), claimant, body));
    drop(runtime);
    run.teardown().expect("tear down the run database");
    let mut admin = connect_readwrite_without_grant(&hub).expect("connect the test hub");
    for role in roles {
        admin
            .batch_execute(&format!(
                "DROP ROLE IF EXISTS \"{}\"",
                role.replace('"', "\"\"")
            ))
            .expect("drop a seeded role");
    }
    outcomes.expect("seed the run")
}

/// Prints every outcome, then asserts in order: no harness gap and no parity difference (either
/// would make the red mean something else), then no case left without a native answer.
fn assert_native(group: impl std::fmt::Debug, outcomes: &[(String, Outcome)], not_native: &str) {
    for (name, outcome) in outcomes {
        eprintln!("{group:?} {name}: {outcome:?}");
    }
    let broken: Vec<&(String, Outcome)> = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::Gap(_) | Outcome::Diff(_)))
        .collect();
    assert!(
        broken.is_empty(),
        "{group:?}: {} cases fail for a reason other than a missing native claim: {broken:?}",
        broken.len()
    );
    let proxied: Vec<&String> = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::NotNative(_)))
        .map(|(name, _)| name)
        .collect();
    assert!(
        proxied.is_empty(),
        "{group:?}: {} of {} cases have no native answer yet ({not_native}): {proxied:?}",
        proxied.len(),
        outcomes.len()
    );
}

#[test]
fn case_map_places_every_case_once() {
    let cases = owned_cases();
    let mut seen = BTreeSet::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for case in &cases {
        assert!(
            seen.insert(case.name.clone()),
            "{} is listed twice",
            case.name
        );
        let key = match placement(case) {
            Placement::In(group) => format!("{group:?}"),
            Placement::Deferred(reason) => format!("deferred: {reason}"),
            Placement::Excluded(reason) => format!("excluded: {reason}"),
        };
        *counts.entry(key).or_default() += 1;
    }
    let groups: usize = GROUPS
        .into_iter()
        .map(|group| group_cases(group).len())
        .sum();
    let placed_elsewhere = counts
        .iter()
        .filter(|(key, _)| key.starts_with("excluded:") || key.starts_with("deferred:"))
        .map(|(_, count)| count)
        .sum::<usize>();
    assert_eq!(
        groups + placed_elsewhere,
        cases.len(),
        "each case sits in exactly one place"
    );
    let expected: BTreeMap<String, usize> = [
        ("Challenge", 3),
        ("Config", 13),
        ("ConfigSchema", 1),
        ("ConfigReads", 4),
        ("ConfigExport", 3),
        ("ConfigPatch", 11),
        ("ConfigDocuments", 10),
        ("GrantRoutes", 70),
        ("HandshakeManaged", 10),
        ("Maintenance", 1),
        ("Nonce", 10),
        ("Renewal", 6),
        ("deferred: build-root refusal", 1),
        ("excluded: prompt routes belong to their own family", 5),
        ("excluded: secret routes belong to their own family", 5),
        ("excluded: validation preview belongs to its own family", 4),
        ("excluded: generation routes belong to their own family", 3),
        (
            "excluded: MCP config and hub tools belong to the tool port",
            3,
        ),
        (
            "excluded: sent to the Python listener directly, never through the front door",
            6,
        ),
    ]
    .into_iter()
    .map(|(key, count)| (key.to_owned(), count))
    .collect();
    assert_eq!(counts, expected, "the pinned case map");
}

#[test]
fn config_waivers_and_known_bad_rows_parse() {
    use gobby_daemon::front_door::waivers::WaiverManifest;

    let source = include_str!("../../../tests/contracts/a1_config_parity_waivers.json");
    let waivers = WaiverManifest::parse(source).expect("config waiver manifest");
    let raw: Value = serde_json::from_str(source).expect("config waiver JSON");
    let entries = raw["waivers"].as_array().expect("waiver entries");
    assert_eq!(entries.len(), 25);
    let surfaces: BTreeSet<String> = owned_cases()
        .into_iter()
        .filter_map(|case| case.ledger_key)
        .collect();
    for entry in entries {
        let id = entry["id"].as_str().expect("waiver id");
        let waiver = waivers.get(id).expect("parsed waiver");
        assert!(surfaces.contains(&waiver.surface), "{}", waiver.surface);
        // The per-key field-limits waiver is #27173's decision (fix list r4 addendum 2).
        let decision = if id == "a1-config.per-key.field-limits" {
            "#27173"
        } else {
            "#25968"
        };
        assert_eq!(waiver.decision, decision, "{id}");
    }

    let known_bad: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/config_known_bad.json"
    ))
    .expect("config known-bad JSON");
    let rows = known_bad["rows"].as_array().expect("known-bad rows");
    assert_eq!(known_bad["schema_version"], 1);
    assert_eq!(rows.len(), 28);
    let mut ids = BTreeSet::new();
    for row in rows {
        let id = row["id"].as_str().expect("known-bad id");
        assert!(ids.insert(id), "duplicate known-bad row {id}");
        assert_eq!(row["ref"], "#25968");
        assert_eq!(row["entry"], "yaml.safe_load");
        assert_eq!(row["field"], "result");
        assert!(row["input"].is_string(), "{id}");
        assert!(row["dependent_paths"].is_array(), "{id}");
        assert!(row["control"]["input"].is_string(), "{id}");
        assert!(row["control"].get("python_observed").is_some(), "{id}");
        assert!(
            row.get("python_observed").is_some() && row.get("correct").is_some(),
            "{id}"
        );
        assert_ne!(row["python_observed"], row["correct"], "{id}");
    }
}

/// The handshake challenge: the managed proof is answered by gruntime once the challenge
/// commit lands; until then the managed case reaches the down backend.
#[test]
fn native_leg_challenge() {
    let outcomes = replay_group(Group::Challenge, None);
    assert!(!outcomes.is_empty(), "challenge replay has recorded cases");
    assert_native(
        Group::Challenge,
        &outcomes,
        "the managed challenge is still proxied",
    );
}

/// The handshake for every principal: the operator's is native today; the agent-run, tool and
/// rotation handshakes, and the refusals of other callers, answer natively once managed
/// issuance lands.
#[test]
fn native_leg_handshake_managed() {
    let outcomes = replay_group(Group::HandshakeManaged, None);
    assert!(!outcomes.is_empty(), "handshake replay has recorded cases");
    assert_native(
        Group::HandshakeManaged,
        &outcomes,
        "managed handshakes and their refusals are still proxied",
    );
}

/// The expired-seat renewal handshakes: the live seat's renewal, the failed renewal that writes
/// the parent's capability_expired notice, and the refusals of an ended run and of another
/// session, project or run. They answer natively once the renewal class lands (plan commits
/// 14-15).
#[test]
fn native_leg_renewal() {
    let outcomes = replay_group(Group::Renewal, None);
    assert!(!outcomes.is_empty(), "renewal replay has recorded cases");
    assert_native(
        Group::Renewal,
        &outcomes,
        "expired-seat renewal is still proxied",
    );
}

/// The maintenance principal's handshake as the recorder sends it: the bearer alone. Python
/// refuses it at admission with 401 identity_mismatch, because the handshake row binds identity
/// and the bearer carries no project or session header. That refusal comes before any issuance,
/// so O59 does not change it and native admission must answer it the same way. This leg is not
/// where O59's renewal is asserted: [`maintenance_renewal_follows_o59`] asserts the success.
#[test]
fn native_leg_maintenance() {
    let outcomes = replay_group(Group::Maintenance, None);
    assert!(
        !outcomes.is_empty(),
        "maintenance replay has recorded cases"
    );
    assert_native(
        Group::Maintenance,
        &outcomes,
        "the maintenance handshake is still proxied",
    );
}

/// O59 (R15, R27, R38.7): a maintenance child's handshake with its identity headers renews its
/// own live execution natively. Python answers 403 credential_issuance_failed here, a known-bad
/// answer that is not a parity target (docs/port/record.md:5507), so this is asserted on its
/// own and never as a Match against a recording: 200, and the execution's newest live binding is
/// the next generation, still a maintenance binding of the same project.
#[test]
fn maintenance_renewal_follows_o59() {
    let (status, before, after) = in_fresh_run(None, async |run| {
        let name = "a1_native_replay_maintenance_o59";
        let steps = [
            json!({"project": {}}),
            json!({"principal": {"kind": "maintenance", "label": "mnt"}}),
        ];
        let seeded = seed::seed_case(run.db, run.home, run.run_url, name, &steps).await?;
        let principal = &seeded.principals["mnt"];
        let execution = principal
            .execution_id
            .clone()
            .ok_or("the maintenance principal has an execution")?;
        let recipe = Recipe {
            door: run.door,
            db: run.db,
            class_b: run.class_b,
            home: run.home,
            operator: run.operator,
            break_glass: run.break_glass,
            seeded: &seeded,
        };
        let headers = vec![
            bearer(&recipe.token(principal, "maintenance", TOOL_TTL_SECONDS)),
            header(CALLER_PROJECT_HEADER, &seeded.project_id),
            header(SESSION_HEADER, &execution),
            header(MANAGED_EXECUTION_HEADER, &execution),
        ];
        let before = maintenance_bindings(run.db, &execution).await?;
        let spec = json!({
            "method": "POST",
            "path": HANDSHAKE_PATH,
            "headers": {},
            "body": {"machine_id": MACHINE, "project_id": seeded.project_id},
        });
        let answer = exchange(run.door, &spec, &headers).await;
        let after = maintenance_bindings(run.db, &execution).await?;
        Ok((answer.status, before, after))
    });
    assert_eq!(
        status, 200,
        "the native handshake renews a live maintenance execution (O59)"
    );
    let [(generation, kind, project)] = before.as_slice() else {
        panic!("the seed leaves one live binding: {before:?}");
    };
    // The predecessor may still be draining; the successor is the newest live binding.
    let Some((renewed, renewed_kind, renewed_project)) = after.last() else {
        panic!("a live binding after the renewal: {after:?}");
    };
    assert_eq!(*renewed, generation + 1, "the binding rotates once");
    assert_eq!(
        (renewed_kind, renewed_project),
        (kind, project),
        "no widening"
    );
}

/// The execution's unrevoked, unexpired bindings: generation, owner kind and project.
async fn maintenance_bindings(
    db: &Client,
    execution: &str,
) -> Result<Vec<(i32, String, String)>, String> {
    let rows = db
        .query(
            "SELECT credential_generation, owner_kind::text, project_id::text \
             FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1::text::uuid AND revoked_at IS NULL \
             AND expires_at > now() ORDER BY credential_generation",
            &[&execution],
        )
        .await
        .map_err(|error| format!("read the maintenance bindings: {error}"))?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

/// `GET /api/runtime/config` with every grant form and every caller class.
#[test]
fn native_leg_config() {
    let outcomes = replay_group(Group::Config, None);
    assert!(
        !outcomes.is_empty(),
        "configuration replay has recorded cases"
    );
    assert_native(
        Group::Config,
        &outcomes,
        "non-operator callers are still proxied",
    );
}

/// The registry's public schema is served without consulting the worker.
#[test]
fn native_leg_config_schema() {
    let outcomes = replay_group(Group::ConfigSchema, None);
    assert!(
        !outcomes.is_empty(),
        "configuration schema replay has recorded cases"
    );
    assert_native(
        Group::ConfigSchema,
        &outcomes,
        "the public config schema is still proxied",
    );
}

/// Values, UI settings, global approvals, and effective config use the published epoch.
#[test]
fn native_leg_config_reads() {
    let outcomes = replay_group(Group::ConfigReads, None);
    assert!(
        !outcomes.is_empty(),
        "configuration read replay has recorded cases"
    );
    assert_native(
        Group::ConfigReads,
        &outcomes,
        "active configuration reads are still proxied",
    );
}

#[test]
fn config_read_replay_seeds_the_recorder_inputs() {
    let (values, approvals) = in_fresh_run(None, async |run| {
        let token = gobby_core::grant::deployment_token(run.home);
        let mut states = Vec::new();
        for name in ["a1_config_values_ok", "a1_config_tool_approvals_ok"] {
            let raw = recording(name);
            let steps = raw["seed"].as_array().ok_or("missing recorder seed list")?;
            seed::seed_case(run.db, run.home, run.run_url, name, steps).await?;
            let row = run
                .db
                .query_one(
                    "SELECT state::text FROM config_active_state WHERE deployment_token = $1",
                    &[&token],
                )
                .await
                .map_err(|error| format!("read the seeded config state: {error}"))?;
            let state: Value = serde_json::from_str(row.get::<_, &str>(0))
                .map_err(|error| format!("parse the seeded config state: {error}"))?;
            states.push(state);
        }
        let [values, approvals] = states.try_into().expect("one state per recorder case");
        Ok((values, approvals))
    });

    let sockets = ["desired_values", "active_values"].map(|side| {
        values[side]["terminal_host.socket_dir"]
            .as_str()
            .filter(|path| !path.is_empty())
    });
    assert_eq!(
        (
            sockets[0].is_some() && sockets[0] == sockets[1],
            approvals["active_values"].get("tool_approvals.global_rules"),
        ),
        (true, Some(&json!([]))),
        "recorder inputs require matching socket directories ({sockets:?}) and an empty approval list"
    );
}

/// The runtime-grant routes, through the test claimant binding every grant row (R38.6). The
/// listed successes compare without their bodies while the claimant serves them. The class B
/// case (callers_browser_embeddings_status) is proven under the test-only native class B owner;
/// production proxies class B cookies to Python until the cutover that switches the owner
/// (front_door/mod.rs:105-120).
#[test]
fn native_leg_grant_routes() {
    let outcomes = replay_group(Group::GrantRoutes, Some(grant_claimant()));
    assert!(
        !outcomes.is_empty(),
        "grant route replay has recorded cases"
    );
    assert_native(
        Group::GrantRoutes,
        &outcomes,
        "a grant route reached the down backend",
    );
}

/// [`CLAIMANT_SUCCESSES`] is exactly the grant-group cases Python recorded as a 2xx: a recorded
/// success outside it fails, and so does a listed name that is absent or not recorded 2xx.
#[test]
fn claimant_successes_are_the_recorded_grant_successes() {
    let recorded: BTreeSet<String> = group_cases(Group::GrantRoutes)
        .into_iter()
        .filter(|case| {
            let status = case
                .response
                .as_ref()
                .and_then(|response| response["status"].as_u64())
                .expect("a grant case records a status");
            (200..300).contains(&status)
        })
        .map(|case| case.name)
        .collect();
    let listed: BTreeSet<String> = CLAIMANT_SUCCESSES
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    assert_eq!(
        listed.len(),
        CLAIMANT_SUCCESSES.len(),
        "a name is listed twice"
    );
    assert_eq!(listed, recorded);
}

/// The admission check that stands in for body equality refuses each wrong record for its own
/// reason, and accepts the right one.
#[test]
fn served_once_refuses_every_wrong_admission_record() {
    let grant = "grant AgentRun 11111111-0000-4000-8000-000000000001 ";
    let served = |summaries: &[&str]| -> Vec<Served> {
        summaries
            .iter()
            .map(|summary| ((*summary).to_owned(), None))
            .collect()
    };
    let admitted = "grant AgentRun 11111111-0000-4000-8000-000000000001 agent agent_run";
    assert_eq!(served_once(&served(&[admitted]), grant), Ok(()));
    assert_eq!(served_once(&served(&["Browser"]), "Browser"), Ok(()));
    let wrong_kind = "grant Interactive 11111111-0000-4000-8000-000000000001 operator -";
    assert_eq!(
        served_once(&served(&[wrong_kind]), grant),
        Err(format!(
            "the claimant admitted {wrong_kind:?}, not {grant:?}"
        ))
    );
    let wrong_project = "grant AgentRun 22222222-0000-4000-8000-000000000002 agent agent_run";
    assert_eq!(
        served_once(&served(&[wrong_project]), grant),
        Err(format!(
            "the claimant admitted {wrong_project:?}, not {grant:?}"
        ))
    );
    assert_eq!(
        served_once(&served(&["ApiKey"]), "Browser"),
        Err("the claimant admitted \"ApiKey\", not \"Browser\"".to_owned())
    );
    assert_eq!(
        served_once(&served(&[]), grant),
        Err("the claimant served 0 requests, not one".to_owned())
    );
    assert_eq!(
        served_once(&served(&[admitted, admitted]), grant),
        Err("the claimant served 2 requests, not one".to_owned())
    );
}

/// The signed-request nonce and the protected-runs spenders, while no native owner is set
/// (`gobby_runtime::signed::native_owner`). The runtime-signed family then claims nothing: the
/// nonce route, and the nonce every signed credential is minted with, reach the down backend, so
/// every case is proxied and none answers natively, differs or fails to replay. The native
/// expectation for a set owner is plan commit 28's red.
#[test]
fn native_leg_nonce() {
    let outcomes = replay_group(Group::Nonce, None);
    for (name, outcome) in &outcomes {
        eprintln!("Nonce {name}: {outcome:?}");
    }
    let answered: Vec<&(String, Outcome)> = outcomes
        .iter()
        .filter(|(_, outcome)| !matches!(outcome, Outcome::NotNative(_)))
        .collect();
    assert!(!outcomes.is_empty(), "the nonce group has cases");
    assert!(
        answered.is_empty(),
        "Nonce: {} of {} cases did not reach the down backend with no native owner: {answered:?}",
        answered.len(),
        outcomes.len()
    );
}

/// The replay transports select Proxy for each v3 HTTP and non-stdio MCP case, including routes
/// that the selected runtime family would otherwise serve natively.
#[tokio::test]
async fn dormant_leg_replays_unchanged() {
    let home = tempfile::tempdir().expect("home");
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-a1-native-replay-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    let families = selectable(Some(&pool), home.path());
    assert!(
        families.iter().any(|family| family.name() == "runtime"),
        "the pool selects the runtime family"
    );
    let door = Door::of(&families);
    let mut replayed = 0;
    // As the compiled self-replay loads them: a waiver covers only a native answer, so no waiver
    // applies here.
    for case in proxied_cases(&v3_manifest()) {
        let entered = match case.kind {
            Kind::Http => true,
            Kind::Mcp => mcp_session::transport(&case) != Some("stdio"),
            Kind::Ws | Kind::Cli => false,
        };
        if !entered {
            continue;
        }
        let window = open_window();
        let observed = observe_on(&case, home.path(), &window, &Transports::recorded(), &door)
            .await
            .expect("observe");
        let replay = classify(&case, &no_waivers(), &observed, &window).expect("classify");
        assert_eq!(replay, Replay::Match, "{} (dormant leg)", case.name);
        replayed += 1;
    }
    assert!(replayed > 0, "the dormant leg replays the v3 cases");
}

#[test]
fn compare_handshake_dsn_uses_the_run_hub_port() {
    let response = |host, port| {
        json!({
            "status": 200,
            "headers": {},
            "body": {"grant": {"capabilities": {"postgres": {
                "dsn": format!("user=fixture password=fixture-only dbname=fixture host={host} port={port}")
            }}}},
        })
    };
    let case = corpus::parse_case(&json!({
        "schema_version": 3,
        "name": "synthetic_handshake_dsn",
        "kind": "http",
        "family": "a1_runtime",
        "backend": "up",
        "credential": "operator",
        "ledger_key": "HTTP POST /api/runtime/handshake",
        "request": {"method": "POST", "path": HANDSHAKE_PATH},
        "response": response("127.0.0.1", 60892),
        "db_delta": [],
        "mask": [],
    }))
    .expect("a synthetic handshake recording");
    let run_url = "postgresql://gobby_test@127.0.0.1:60895/gobby_test";
    for (host, port) in [("127.0.0.1", 60894), ("localhost", 60895)] {
        let difference = compare(&case, &response(host, port), &[], &[], run_url, false)
            .expect("compare a synthetic handshake");
        assert!(difference.is_some_and(|diff| {
            diff.starts_with("/response/body/grant/capabilities/postgres/dsn:")
        }));
    }
    let difference = compare(
        &case,
        &response("127.0.0.1", 60895),
        &[],
        &[],
        run_url,
        false,
    )
    .expect("compare a synthetic handshake");
    assert!(
        difference.is_none(),
        "the independently selected hub must match"
    );
}
