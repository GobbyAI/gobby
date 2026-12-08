//! A family whose claims are a fallback yields them to any route table entry for the path,
//! as Python mounts the web UI after every API route (gobby#23088, df459aac). Everything
//! here is decided by the table and the state, before any handler runs.

use super::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::ui_serving::UI;

/// The four claim phases in the order a request passes them.
const PHASES: [(Gate, Credential); 4] = [
    (Gate::BeforeRefusal, Credential::Unchecked),
    (Gate::BeforeRefusal, Credential::AfterAuthenticate),
    (Gate::AfterRefusal, Credential::Unchecked),
    (Gate::AfterRefusal, Credential::AfterAuthenticate),
];

const TABLED: &str = "/fixture-route";
const TABLED_PATH: &str = "/fixture-route/document";
const OWNED_PATH: &str = "/api/fixture-owned/document";
const UNTABLED_PATH: &str = "/fixture-spa/path";

/// Every path, in the last phase, as the web UI's catch-all claims it.
const ANY_ROW: RouteClaim = RouteClaim {
    method: None,
    path: PathMatch::Any,
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
};

static ANY: &[RouteClaim] = &[ANY_ROW];

/// A family with claim rows and no prefixes.
struct Claimer {
    name: &'static str,
    fallback: bool,
    rows: &'static [RouteClaim],
}

impl RouteFamily<FrontDoorState> for Claimer {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        self.rows
    }

    fn claims_yield_to_route_table(&self) -> bool {
        self.fallback
    }
}

/// A route table family with prefixes and no claim rows.
struct Tabled {
    prefixes: &'static [&'static str],
    claims: bool,
}

impl RouteFamily<FrontDoorState> for Tabled {
    fn name(&self) -> &'static str {
        "tabled"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        self.claims
    }
}

static FALLBACK: Claimer = Claimer {
    name: "fallback",
    fallback: true,
    rows: ANY,
};
static RIVAL: Claimer = Claimer {
    name: "rival",
    fallback: false,
    rows: ANY,
};
static SPECIFIC: &[RouteClaim] = &[RouteClaim {
    path: PathMatch::Exact(TABLED_PATH),
    ..ANY_ROW
}];
static SPECIFIC_FALLBACK: Claimer = Claimer {
    rows: SPECIFIC,
    ..FALLBACK
};
static SPECIFIC_RIVAL: Claimer = Claimer {
    rows: SPECIFIC,
    ..RIVAL
};
static TABLE_ENTRY: Tabled = Tabled {
    prefixes: &[TABLED, "/api/fixture-owned"],
    claims: true,
};
static DECLINING_ENTRY: Tabled = Tabled {
    prefixes: &[TABLED],
    claims: false,
};

async fn state() -> FrontDoorState {
    let auth = AuthState::new("boot-secret".into(), None, Default::default()).expect("auth state");
    FrontDoorState::new(
        common::refused_addr().await,
        BackendState::Down,
        Arc::new(auth),
    )
}

fn table(
    state: &FrontDoorState,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    tabled: RouteBackend,
) -> RouteTable {
    let routes = BTreeMap::from([("tabled".to_owned(), tabled)]);
    RouteTable::new(families, &routes, state)
}

/// The family whose claim answers a GET of `path` in each claim phase, in phase order.
fn claimants(table: &RouteTable, state: &FrontDoorState, path: &str) -> [Option<&'static str>; 4] {
    PHASES.map(|(gate, credential)| {
        table
            .claimant(state, &Method::GET, path, false, gate, credential)
            .map(|(family, _)| family.name())
    })
}

/// What decides a GET of `path`: the claimant of each phase, the claim owner, and whether
/// the front door answers its preflight itself.
type Decision = ([Option<&'static str>; 4], Option<&'static str>, [bool; 2]);

fn decided(table: &RouteTable, state: &FrontDoorState, path: &str) -> Decision {
    (
        claimants(table, state, path),
        table.claim_owner(&Method::GET, path, false),
        [Some(&Method::GET), None].map(|method| table.preflight_owned(state, method, path, false)),
    )
}

const NOBODY: [Option<&str>; 4] = [None; 4];

fn last_phase(name: &'static str) -> [Option<&'static str>; 4] {
    [None, None, None, Some(name)]
}

#[tokio::test]
async fn fallback_claims_yield_to_an_entry_under_every_backend() {
    let state = state().await;
    let mut seen = Vec::new();
    for backend in [
        RouteBackend::Native,
        RouteBackend::Compare,
        RouteBackend::Proxy,
    ] {
        let table = table(&state, &[&FALLBACK, &TABLE_ENTRY], backend);
        seen.push((backend, decided(&table, &state, TABLED_PATH)));
    }

    let yielded = (NOBODY, None, [false; 2]);
    assert_eq!(
        seen,
        [
            (RouteBackend::Native, yielded),
            (RouteBackend::Compare, yielded),
            (RouteBackend::Proxy, yielded),
        ]
    );
}

/// The worker flag decides only owned paths that no entry serves, so an entry on an owned
/// first segment keeps its path whatever the flag says.
#[tokio::test]
async fn fallback_claims_yield_to_an_entry_on_an_owned_path() {
    let state = state().await;
    let table = table(&state, &[&FALLBACK, &TABLE_ENTRY], RouteBackend::Native);
    assert_eq!(
        decided(&table, &state, OWNED_PATH),
        (NOBODY, None, [false; 2])
    );
}

#[tokio::test]
async fn fallback_claims_yield_to_an_entry_whose_family_declines() {
    let state = state().await;
    let table = table(&state, &[&FALLBACK, &DECLINING_ENTRY], RouteBackend::Native);
    assert_eq!(
        decided(&table, &state, TABLED_PATH),
        (NOBODY, None, [false; 2])
    );
}

#[tokio::test]
async fn fallback_claims_serve_where_no_entry_matches() {
    let state = state().await;
    let table = table(&state, &[&FALLBACK, &TABLE_ENTRY], RouteBackend::Native);
    assert_eq!(
        decided(&table, &state, UNTABLED_PATH),
        (last_phase("fallback"), Some("fallback"), [true; 2])
    );
}

#[tokio::test]
async fn other_claims_still_beat_an_entry() {
    let state = state().await;
    let table = table(&state, &[&RIVAL, &TABLE_ENTRY], RouteBackend::Native);
    assert_eq!(
        decided(&table, &state, TABLED_PATH),
        (last_phase("rival"), Some("rival"), [true; 2])
    );
}

#[test]
fn the_web_ui_claims_are_a_fallback() {
    assert!(UI.claims_yield_to_route_table());
}

#[tokio::test]
async fn a_fallback_claim_does_not_make_a_tabled_proxy_path_native() {
    let state = state().await;
    // The ambiguous-path guard checks the decoded path via native_path. Use specific
    // claim rows because that guard already ignores catch-all claims.
    let rival = table(
        &state,
        &[&SPECIFIC_RIVAL, &TABLE_ENTRY],
        RouteBackend::Proxy,
    );
    assert!(rival.native_path(&state, &Method::GET, TABLED_PATH, false));

    let fallback = table(
        &state,
        &[&SPECIFIC_FALLBACK, &TABLE_ENTRY],
        RouteBackend::Proxy,
    );
    assert!(!fallback.native_path(&state, &Method::GET, TABLED_PATH, false));
}
