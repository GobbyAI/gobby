//! The agent caller class against Python's oracle (`auth_service.py`
//! `_classify_agent_token`, `_agent_capability_allows` and `_agent_identity_matches`).
//!
//! The order is observable: the token is verified before the route is looked at, so an
//! expired or forged token off the matrix keeps its verification refusal; then come
//! `route_not_permitted`, `run_inactive` and `identity_mismatch`. The matrix is pinned row
//! for row against the copy of Python's table that the agent-token vector generator
//! emitted. The order cases run through a counting authority; the liveness cases in
//! [`liveness`] run against the isolated test hub, each on its own run database.

#[path = "admission_agent/door.rs"]
mod door;
#[path = "admission_agent/liveness.rs"]
mod liveness;

use std::borrow::Cow;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Refusal};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AgentRequest, AuthorityUnavailable, classify,
};
use gobby_daemon::front_door::admission::matrix::{
    AGENT_CAPABILITY_MATRIX, AgentRoute, NATIVE_ONLY_ROWS, capability_allows,
};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use serde_json::Value;

const VECTORS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gcore/tests/fixtures/agent_token_vectors.json"
));

const KEY: [u8; 32] = [7; 32];
const OTHER_KEY: [u8; 32] = [9; 32];
const NOW: i64 = 1_800_000_000;
const SESSION: &str = "4a000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "4a000000-0000-4000-8000-000000000002";
const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";
const MACHINE: &str = "4c000000-0000-4000-8000-000000000001";
const RUN: &str = "4d000000-0000-4000-8000-000000000001";
const OTHER_RUN: &str = "4d000000-0000-4000-8000-000000000002";
const EXECUTION: &str = "4e000000-0000-4000-8000-000000000001";

/// A bound route: `bind_identity` is true.
const BOUND: &str = "/api/mcp/tools/call";
/// An unbound route: `bind_identity` is false.
const UNBOUND: &str = "/api/providers/models";
/// A protected path outside the matrix.
const OFF_MATRIX: &str = "/api/projects";

/// A Gobby home holding an owner-only signing key file.
pub(crate) struct KeyHome {
    dir: tempfile::TempDir,
}

impl KeyHome {
    pub(crate) fn new(key: &[u8; 32]) -> Self {
        let home = Self {
            dir: tempfile::tempdir().expect("a temporary gobby home"),
        };
        home.write(key);
        home
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Replace the key file with a new inode holding `key`.
    fn write(&self, key: &[u8; 32]) {
        write_capability_signing_key(self.dir.path(), key).expect("write the key file");
    }

    fn remove(&self) {
        std::fs::remove_file(self.dir.path().join("capability_signing_key"))
            .expect("remove the key file");
    }
}

/// The claims of a token minted for the tests.
#[derive(Clone, Copy)]
pub(crate) struct Mint<'a> {
    pub(crate) kind: Option<&'a str>,
    pub(crate) session_id: &'a str,
    pub(crate) project_id: &'a str,
    pub(crate) agent_run_id: Option<&'a str>,
    pub(crate) managed_execution_id: Option<&'a str>,
    pub(crate) exp: i64,
}

pub(crate) fn run_mint() -> Mint<'static> {
    Mint {
        kind: Some("agent_run"),
        session_id: SESSION,
        project_id: PROJECT,
        agent_run_id: Some(RUN),
        managed_execution_id: None,
        exp: NOW + 3600,
    }
}

pub(crate) fn session_mint() -> Mint<'static> {
    Mint {
        kind: Some("session"),
        agent_run_id: None,
        ..run_mint()
    }
}

fn execution_mint() -> Mint<'static> {
    Mint {
        kind: Some("tool_chat"),
        agent_run_id: None,
        managed_execution_id: Some(EXECUTION),
        ..run_mint()
    }
}

pub(crate) fn mint(key: &[u8; 32], claims: Mint<'_>) -> String {
    mint_agent_token(
        key,
        &AgentTokenClaims {
            session_id: claims.session_id,
            project_id: claims.project_id,
            machine_id: MACHINE,
            iat: NOW - 60,
            exp: claims.exp,
            agent_run_id: claims.agent_run_id,
            managed_execution_id: claims.managed_execution_id,
            kind: claims.kind,
        },
    )
}

/// The admitted caller for a token minted from `claims`.
pub(crate) fn admitted(claims: Mint<'_>) -> Admission {
    Admission::Admitted(Caller::Agent(AgentClaims {
        kind: claims.kind.unwrap_or_default().to_owned(),
        session_id: claims.session_id.to_owned(),
        project_id: claims.project_id.to_owned(),
        machine_id: MACHINE.to_owned(),
        agent_run_id: claims.agent_run_id.map(str::to_owned),
        managed_execution_id: claims.managed_execution_id.map(str::to_owned),
        iat: NOW - 60,
        exp: claims.exp,
    }))
}

pub(crate) fn refused(code: &'static str) -> Admission {
    Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some(code)))
}

pub(crate) fn authority_unavailable() -> Admission {
    Admission::Rejected(Refusal {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: Some("key_resolver_unavailable"),
        message: Cow::Borrowed("API key resolver unavailable"),
    })
}

pub(crate) fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            *name,
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    map
}

/// The project, session and run headers a bound run token presents.
fn bound_run_headers() -> HeaderMap {
    headers(&[
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", RUN),
    ])
}

pub(crate) async fn decide(
    token: &str,
    home: &KeyHome,
    authority: &dyn AgentAuthority,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Admission {
    classify(
        token,
        home.path(),
        NOW,
        authority,
        &AgentRequest {
            method,
            path,
            headers,
        },
    )
    .await
}

/// An authority whose liveness is fixed and whose session references come from a table,
/// counting every read.
struct Counting {
    live: Result<bool, AuthorityUnavailable>,
    references: Vec<(&'static str, Option<&'static str>)>,
    live_reads: AtomicUsize,
    resolved: Mutex<Vec<(String, String)>>,
}

impl Counting {
    fn live() -> Self {
        Self::with(Ok(true))
    }

    fn with(live: Result<bool, AuthorityUnavailable>) -> Self {
        Self {
            live,
            references: Vec::new(),
            live_reads: AtomicUsize::new(0),
            resolved: Mutex::new(Vec::new()),
        }
    }

    fn live_reads(&self) -> usize {
        self.live_reads.load(Ordering::SeqCst)
    }

    fn resolved(&self) -> Vec<(String, String)> {
        self.resolved.lock().expect("resolved lock").clone()
    }
}

impl AgentAuthority for Counting {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            self.live_reads.fetch_add(1, Ordering::SeqCst);
            self.live
        })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.resolved
                .lock()
                .expect("resolved lock")
                .push((reference.to_owned(), project_id.to_owned()));
            Ok(self
                .references
                .iter()
                .find(|(known, _)| *known == reference)
                .and_then(|(_, session)| session.map(str::to_owned)))
        })
    }
}

#[test]
fn the_matrix_has_python_s_39_rows_and_8_of_them_unbound() {
    assert_eq!(AGENT_CAPABILITY_MATRIX.len(), 39, "row count");
    let unbound = AGENT_CAPABILITY_MATRIX
        .iter()
        .filter(|row| !row.bind_identity)
        .count();
    assert_eq!(unbound, 8, "rows with bind_identity false");
}

#[test]
fn every_matrix_row_equals_python_s_table_in_order() {
    let vectors: Value = serde_json::from_str(VECTORS).expect("the vectors file parses");
    let python: Vec<(String, String, bool)> = vectors["capability_matrix"]
        .as_array()
        .expect("the vectors file carries Python's matrix")
        .iter()
        .map(|row| {
            (
                row["method"].as_str().expect("method").to_owned(),
                row["route"].as_str().expect("route").to_owned(),
                row["bind_identity"].as_bool().expect("bind_identity"),
            )
        })
        .collect();
    let native: Vec<(String, String, bool)> = AGENT_CAPABILITY_MATRIX
        .iter()
        .map(|row| {
            (
                row.method.to_owned(),
                row.route.to_owned(),
                row.bind_identity,
            )
        })
        .collect();
    assert_eq!(native, python);
}

fn matched(method: &[u8], path: &str) -> Option<&'static AgentRoute> {
    capability_allows(&Method::from_bytes(method).expect("a method"), path)
}

#[test]
fn the_matrix_matches_segment_for_segment_as_python_does() {
    let route = |method: &[u8], path: &str| matched(method, path).map(|row| row.route);
    assert_eq!(route(b"GET", "/api/mcp/servers"), Some("/api/mcp/servers"));
    // `*` stands for exactly one segment.
    assert_eq!(
        route(b"GET", "/api/mcp/srv/tools"),
        Some("/api/mcp/*/tools")
    );
    assert_eq!(route(b"GET", "/api/mcp/a/b/tools"), None);
    assert_eq!(
        route(b"POST", "/api/mcp/srv/tools/one"),
        Some("/api/mcp/*/tools/*")
    );
    // The path is stripped of every leading and trailing slash, and the method uppercased.
    assert_eq!(route(b"GET", "/api/mcp/servers/"), Some("/api/mcp/servers"));
    assert_eq!(
        route(b"GET", "//api/mcp/servers//"),
        Some("/api/mcp/servers")
    );
    assert_eq!(route(b"get", "/api/mcp/servers"), Some("/api/mcp/servers"));
    // An empty segment anywhere matches no row.
    assert_eq!(route(b"GET", "/api//mcp/servers"), None);
    assert_eq!(route(b"GET", "/"), None);
    // The method must be the row's.
    assert_eq!(route(b"POST", "/api/mcp/servers"), None);
    assert_eq!(route(b"HEAD", "/api/mcp/servers"), None);
    // A decoded session reference is one segment.
    assert_eq!(
        route(b"POST", "/api/sessions/#42/variables/get"),
        Some("/api/sessions/*/variables/get")
    );
    assert_eq!(route(b"GET", "/api/mcp/servers/extra"), None);
    assert_eq!(route(b"GET", OFF_MATRIX), None);
}

#[test]
fn the_matched_row_carries_its_bind_identity() {
    assert_eq!(
        matched(b"POST", BOUND).map(|row| row.bind_identity),
        Some(true)
    );
    assert_eq!(
        matched(b"GET", UNBOUND).map(|row| row.bind_identity),
        Some(false)
    );
}

#[tokio::test]
async fn verification_refusals_come_before_the_matrix() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let get = Method::GET;
    let none = HeaderMap::new();
    let expired = mint(
        &KEY,
        Mint {
            exp: NOW,
            ..run_mint()
        },
    );
    let forged = mint(&OTHER_KEY, run_mint());
    let not_a_capability = "gobby-agent-v2.e30.c2ln";
    let outcomes = [
        decide(&expired, &home, &authority, &get, OFF_MATRIX, &none).await,
        decide(&forged, &home, &authority, &get, OFF_MATRIX, &none).await,
        decide(not_a_capability, &home, &authority, &get, OFF_MATRIX, &none).await,
    ];
    assert_eq!(
        outcomes,
        [
            refused("capability_expired"),
            refused("capability_invalid"),
            refused("invalid_token"),
        ]
    );
    home.remove();
    assert_eq!(
        decide(
            &mint(&KEY, run_mint()),
            &home,
            &authority,
            &get,
            OFF_MATRIX,
            &none
        )
        .await,
        refused("signing_key_unavailable")
    );
    assert_eq!(
        authority.live_reads(),
        0,
        "no liveness read for a refused token"
    );
}

#[tokio::test]
async fn an_expired_token_on_a_matrix_route_is_capability_expired() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let expired = mint(
        &KEY,
        Mint {
            exp: NOW - 1,
            ..run_mint()
        },
    );
    assert_eq!(
        decide(
            &expired,
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &bound_run_headers()
        )
        .await,
        refused("capability_expired")
    );
    assert_eq!(authority.live_reads(), 0);
}

#[tokio::test]
async fn a_verified_token_off_the_matrix_is_route_not_permitted_with_no_liveness_read() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    for (method, path) in [
        (Method::GET, OFF_MATRIX),
        (Method::GET, BOUND),
        (Method::POST, "/api/admin/cutover"),
    ] {
        assert_eq!(
            decide(
                &token,
                &home,
                &authority,
                &method,
                path,
                &bound_run_headers()
            )
            .await,
            refused("route_not_permitted"),
            "{method} {path}"
        );
    }
    assert_eq!(authority.live_reads(), 0);
}

#[tokio::test]
async fn an_inactive_capability_is_run_inactive_before_identity_is_read() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::with(Ok(false));
    let wrong_identity = headers(&[
        ("x-gobby-project-id", OTHER_PROJECT),
        ("x-gobby-session-id", "#7"),
    ]);
    assert_eq!(
        decide(
            &mint(&KEY, run_mint()),
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &wrong_identity
        )
        .await,
        refused("run_inactive")
    );
    assert_eq!(authority.live_reads(), 1);
    assert!(authority.resolved().is_empty(), "no session reference read");
}

#[tokio::test]
async fn identity_mismatch_comes_after_a_live_capability() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let wrong_project = headers(&[
        ("x-gobby-project-id", OTHER_PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", RUN),
    ]);
    assert_eq!(
        decide(
            &mint(&KEY, run_mint()),
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &wrong_project
        )
        .await,
        refused("identity_mismatch")
    );
    assert_eq!(authority.live_reads(), 1);
}

#[tokio::test]
async fn a_bound_run_token_with_its_identity_is_admitted_as_an_agent() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    assert_eq!(
        decide(
            &mint(&KEY, run_mint()),
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &bound_run_headers()
        )
        .await,
        admitted(run_mint())
    );
    let execution = headers(&[
        ("x-gobby-caller-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-managed-execution-id", EXECUTION),
    ]);
    assert_eq!(
        decide(
            &mint(&KEY, execution_mint()),
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &execution
        )
        .await,
        admitted(execution_mint())
    );
}

#[tokio::test]
async fn a_bound_route_needs_the_project_session_and_owner_headers() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let cases = [
        (
            "no project",
            headers(&[
                ("x-gobby-session-id", SESSION),
                ("x-gobby-agent-run-id", RUN),
            ]),
        ),
        (
            "no session",
            headers(&[
                ("x-gobby-project-id", PROJECT),
                ("x-gobby-agent-run-id", RUN),
            ]),
        ),
        (
            "no owner",
            headers(&[
                ("x-gobby-project-id", PROJECT),
                ("x-gobby-session-id", SESSION),
            ]),
        ),
        (
            "another run",
            headers(&[
                ("x-gobby-project-id", PROJECT),
                ("x-gobby-session-id", SESSION),
                ("x-gobby-agent-run-id", OTHER_RUN),
            ]),
        ),
        (
            "an execution header on a run token",
            headers(&[
                ("x-gobby-project-id", PROJECT),
                ("x-gobby-session-id", SESSION),
                ("x-gobby-agent-run-id", RUN),
                ("x-gobby-managed-execution-id", EXECUTION),
            ]),
        ),
    ];
    let mut outcomes = Vec::new();
    for (label, presented) in &cases {
        let outcome = decide(&token, &home, &authority, &Method::POST, BOUND, presented).await;
        outcomes.push((*label, outcome));
    }
    let expected: Vec<(&str, Admission)> = cases
        .iter()
        .map(|(label, _)| (*label, refused("identity_mismatch")))
        .collect();
    assert_eq!(outcomes, expected);
    assert_eq!(
        decide(
            &token,
            &home,
            &authority,
            &Method::POST,
            BOUND,
            &bound_run_headers()
        )
        .await,
        admitted(run_mint())
    );
}

#[tokio::test]
async fn an_unbound_route_admits_without_headers_and_still_checks_the_project() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let get = Method::GET;
    assert_eq!(
        decide(&token, &home, &authority, &get, UNBOUND, &HeaderMap::new()).await,
        admitted(run_mint())
    );
    assert_eq!(
        decide(
            &token,
            &home,
            &authority,
            &get,
            UNBOUND,
            &headers(&[("x-gobby-project-id", OTHER_PROJECT)])
        )
        .await,
        refused("identity_mismatch")
    );
}

#[tokio::test]
async fn the_caller_project_header_wins_and_an_empty_one_falls_back() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let get = Method::GET;
    let caller_wins = headers(&[
        ("x-gobby-caller-project-id", PROJECT),
        ("x-gobby-project-id", OTHER_PROJECT),
    ]);
    let wrong_caller = headers(&[
        ("x-gobby-caller-project-id", OTHER_PROJECT),
        ("x-gobby-project-id", PROJECT),
    ]);
    // An empty caller project is falsy in Python's `or`, so the target project decides.
    let empty_caller = headers(&[
        ("x-gobby-caller-project-id", ""),
        ("x-gobby-project-id", PROJECT),
    ]);
    let empty_caller_wrong_target = headers(&[
        ("x-gobby-caller-project-id", ""),
        ("x-gobby-project-id", OTHER_PROJECT),
    ]);
    assert_eq!(
        [
            decide(&token, &home, &authority, &get, UNBOUND, &caller_wins).await,
            decide(&token, &home, &authority, &get, UNBOUND, &wrong_caller).await,
            decide(&token, &home, &authority, &get, UNBOUND, &empty_caller).await,
            decide(
                &token,
                &home,
                &authority,
                &get,
                UNBOUND,
                &empty_caller_wrong_target
            )
            .await,
        ],
        [
            admitted(run_mint()),
            refused("identity_mismatch"),
            admitted(run_mint()),
            refused("identity_mismatch"),
        ]
    );
}

#[tokio::test]
async fn an_empty_owner_header_is_present_but_supplies_no_owner() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let empty_run = |path_bound: bool| {
        let mut presented = headers(&[("x-gobby-agent-run-id", "")]);
        if path_bound {
            presented.insert("x-gobby-project-id", HeaderValue::from_static(PROJECT));
            presented.insert("x-gobby-session-id", HeaderValue::from_static(SESSION));
        }
        presented
    };
    let empty_execution = headers(&[("x-gobby-managed-execution-id", "")]);
    assert_eq!(
        [
            // An empty run header is not an owner, so a bound route refuses it.
            decide(
                &token,
                &home,
                &authority,
                &Method::POST,
                BOUND,
                &empty_run(true)
            )
            .await,
            // On an unbound route no owner is needed.
            decide(
                &token,
                &home,
                &authority,
                &Method::GET,
                UNBOUND,
                &empty_run(false)
            )
            .await,
            // An empty execution header is still present, and a run token has no execution.
            decide(
                &token,
                &home,
                &authority,
                &Method::GET,
                UNBOUND,
                &empty_execution
            )
            .await,
        ],
        [
            refused("identity_mismatch"),
            admitted(run_mint()),
            refused("identity_mismatch"),
        ]
    );
}

#[tokio::test]
async fn a_session_token_is_refused_with_any_owner_header() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, session_mint());
    let with = |owner: Option<(&'static str, &'static str)>| {
        let mut presented = headers(&[
            ("x-gobby-project-id", PROJECT),
            ("x-gobby-session-id", SESSION),
        ]);
        if let Some((name, value)) = owner {
            presented.insert(name, HeaderValue::from_static(value));
        }
        presented
    };
    let post = Method::POST;
    assert_eq!(
        [
            decide(&token, &home, &authority, &post, BOUND, &with(None)).await,
            decide(
                &token,
                &home,
                &authority,
                &post,
                BOUND,
                &with(Some(("x-gobby-agent-run-id", RUN)))
            )
            .await,
            decide(
                &token,
                &home,
                &authority,
                &post,
                BOUND,
                &with(Some(("x-gobby-managed-execution-id", EXECUTION)))
            )
            .await,
        ],
        [
            admitted(session_mint()),
            refused("identity_mismatch"),
            refused("identity_mismatch"),
        ]
    );
}

#[tokio::test]
async fn a_session_reference_is_compared_through_its_resolution() {
    let home = KeyHome::new(&KEY);
    let mut authority = Counting::live();
    authority.references = vec![
        ("#42", Some(SESSION)),
        ("#43", Some(OTHER_SESSION)),
        ("#44", None),
    ];
    let token = mint(&KEY, run_mint());
    let with_reference = |reference: &str| {
        headers(&[
            ("x-gobby-project-id", PROJECT),
            ("x-gobby-session-id", reference),
            ("x-gobby-agent-run-id", RUN),
        ])
    };
    let post = Method::POST;
    let mut outcomes = Vec::new();
    for reference in ["#42", "#43", "#44", SESSION] {
        outcomes.push(
            decide(
                &token,
                &home,
                &authority,
                &post,
                BOUND,
                &with_reference(reference),
            )
            .await,
        );
    }
    assert_eq!(
        outcomes,
        [
            admitted(run_mint()),
            refused("identity_mismatch"),
            refused("identity_mismatch"),
            admitted(run_mint()),
        ]
    );
    // References resolve in the token's project; the claimed id itself is never resolved.
    let project = PROJECT.to_owned();
    assert_eq!(
        authority.resolved(),
        [
            ("#42".to_owned(), project.clone()),
            ("#43".to_owned(), project.clone()),
            ("#44".to_owned(), project),
        ]
    );
}

#[tokio::test]
async fn the_signing_key_is_read_again_for_every_request() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let get = Method::GET;
    let none = HeaderMap::new();
    let first = decide(&token, &home, &authority, &get, UNBOUND, &none).await;
    home.write(&OTHER_KEY);
    let after_rotation = decide(&token, &home, &authority, &get, UNBOUND, &none).await;
    let rotated = decide(
        &mint(&OTHER_KEY, run_mint()),
        &home,
        &authority,
        &get,
        UNBOUND,
        &none,
    )
    .await;
    assert_eq!(
        [first, after_rotation, rotated],
        [
            admitted(run_mint()),
            refused("capability_invalid"),
            admitted(run_mint()),
        ]
    );
}

#[tokio::test]
async fn an_unavailable_authority_is_a_503_and_never_an_admission() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::with(Err(AuthorityUnavailable));
    assert_eq!(
        decide(
            &mint(&KEY, run_mint()),
            &home,
            &authority,
            &Method::GET,
            UNBOUND,
            &HeaderMap::new()
        )
        .await,
        authority_unavailable()
    );
    assert_eq!(authority.live_reads(), 1);
}

#[tokio::test]
async fn a_token_without_a_kind_is_admitted_with_an_empty_kind() {
    // The verifier refuses an empty kind, so an empty kind can only mean an absent one.
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let unkinded = Mint {
        kind: None,
        ..run_mint()
    };
    let outcome = decide(
        &mint(&KEY, unkinded),
        &home,
        &authority,
        &Method::GET,
        UNBOUND,
        &HeaderMap::new(),
    )
    .await;
    let expected = Admission::Admitted(Caller::Agent(AgentClaims {
        kind: String::new(),
        session_id: SESSION.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: MACHINE.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
        managed_execution_id: None,
        iat: NOW - 60,
        exp: NOW + 3600,
    }));
    assert_eq!(outcome, expected);
}

/// The native cancel route (ruling R60), which Python's table does not hold.
const CANCEL: &str = "/api/mcp/tools/cancel";

#[test]
fn the_native_only_rows_are_the_bound_cancel_route_and_none_is_in_python_s_table() {
    assert_eq!(
        NATIVE_ONLY_ROWS,
        [AgentRoute {
            method: "POST",
            route: CANCEL,
            bind_identity: true,
        }]
    );
    let vectors: Value = serde_json::from_str(VECTORS).expect("the vectors file parses");
    let python = vectors["capability_matrix"]
        .as_array()
        .expect("the vectors file carries Python's matrix");
    for row in NATIVE_ONLY_ROWS {
        assert!(
            !python.iter().any(|entry| entry["route"] == row.route),
            "{} is in Python's table",
            row.route
        );
    }
}

#[test]
fn the_cancel_route_is_admitted_only_as_post_on_its_own_path() {
    let route = |method: &[u8], path: &str| matched(method, path).map(|row| row.route);
    assert_eq!(route(b"POST", CANCEL), Some(CANCEL));
    assert_eq!(route(b"post", "/api/mcp/tools/cancel/"), Some(CANCEL));
    for method in [&b"GET"[..], b"PUT", b"PATCH", b"DELETE", b"OPTIONS"] {
        assert_eq!(route(method, CANCEL), None, "{method:?}");
    }
    for path in [
        "/api/mcp/tools/cancel/one",
        "/api/mcp/tools//cancel",
        "/api/mcp/tools/cancelled",
        "/api/mcp/tool/cancel",
    ] {
        assert_eq!(route(b"POST", path), None, "{path}");
    }
}

#[tokio::test]
async fn an_agent_bearer_on_the_cancel_route_needs_its_verified_session() {
    let home = KeyHome::new(&KEY);
    let authority = Counting::live();
    let token = mint(&KEY, run_mint());
    let cancel = |headers: HeaderMap| {
        let (home, authority, token) = (&home, &authority, &token);
        async move { decide(token, home, authority, &Method::POST, CANCEL, &headers).await }
    };
    let no_session = headers(&[
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-agent-run-id", RUN),
    ]);
    let other_session = headers(&[
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", OTHER_SESSION),
        ("x-gobby-agent-run-id", RUN),
    ]);
    assert_eq!(
        [
            cancel(bound_run_headers()).await,
            cancel(HeaderMap::new()).await,
            cancel(no_session).await,
            cancel(other_session).await,
        ],
        [
            admitted(run_mint()),
            refused("identity_mismatch"),
            refused("identity_mismatch"),
            refused("identity_mismatch"),
        ]
    );
}
