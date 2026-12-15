//! The break-glass decision, the selector-header predicate and the grant-route table on
//! their own, against Python's `break_glass_admits` and `break_glass_matches`
//! (auth_service.py, utils/break_glass.py), `presents_session_selector`, and
//! `_GRANT_ROUTES` with `match_grant_route` (grant_auth.py). The code-index family claims its
//! three grant routes for every admission, and no other registered family or surface claims a
//! grant route.

use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{self, Admission, AgentClaims, Caller, Confinement, Refusal};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::grant_route::{GRANT_ROUTES, match_grant_route};
use gobby_daemon::front_door::admission::local::{
    BreakGlassRequest, break_glass_admits, presents_session_selector,
};
use gobby_daemon::front_door::registry::{selectable, surfaces};

use super::{BREAK_GLASS, CredentialHome, REMOTE, request, summary};
use crate::front_door::code_index::{self, Presenter};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    headers
}

fn ip(text: &str) -> IpAddr {
    text.parse().expect("a fixture address")
}

/// One break-glass case: its label, the socket peer, whether it is an upgrade, and the
/// break-glass header values in order.
type PeerCase<'a> = (&'a str, Option<&'a str>, bool, Vec<&'a str>);

#[test]
fn break_glass_admits_only_a_loopback_socket_peer_presenting_the_credential_first() {
    let home = CredentialHome::new(BREAK_GLASS);
    let wrong = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCE";
    let prefix = &BREAK_GLASS[..20];
    let padded = format!("{BREAK_GLASS} ");
    let cases: Vec<PeerCase<'_>> = vec![
        ("ipv4 loopback", Some("127.0.0.1"), false, vec![BREAK_GLASS]),
        (
            "any 127/8 address",
            Some("127.8.9.10"),
            false,
            vec![BREAK_GLASS],
        ),
        ("ipv6 loopback", Some("::1"), false, vec![BREAK_GLASS]),
        (
            "ipv4-mapped loopback",
            Some("::ffff:127.0.0.1"),
            false,
            vec![BREAK_GLASS],
        ),
        ("a remote peer", Some(REMOTE), false, vec![BREAK_GLASS]),
        ("no observed peer", None, false, vec![BREAK_GLASS]),
        (
            "a websocket upgrade",
            Some("127.0.0.1"),
            true,
            vec![BREAK_GLASS],
        ),
        ("no header", Some("127.0.0.1"), false, vec![]),
        ("a wrong value", Some("127.0.0.1"), false, vec![wrong]),
        (
            "a prefix of the credential",
            Some("127.0.0.1"),
            false,
            vec![prefix],
        ),
        (
            "the credential padded",
            Some("127.0.0.1"),
            false,
            vec![&padded],
        ),
        (
            "the credential first",
            Some("127.0.0.1"),
            false,
            vec![BREAK_GLASS, wrong],
        ),
        (
            "the credential second",
            Some("127.0.0.1"),
            false,
            vec![wrong, BREAK_GLASS],
        ),
    ];
    let observed: Vec<(&str, bool)> = cases
        .iter()
        .map(|(label, peer, websocket, values)| {
            let pairs: Vec<(&str, &str)> = values
                .iter()
                .map(|value| ("X-Gobby-Break-Glass", *value))
                .collect();
            let headers = headers(&pairs);
            let request = BreakGlassRequest {
                peer: peer.map(ip),
                websocket: *websocket,
                headers: &headers,
            };
            (*label, break_glass_admits(home.path(), &request))
        })
        .collect();
    let admitted = [
        "ipv4 loopback",
        "any 127/8 address",
        "ipv6 loopback",
        "ipv4-mapped loopback",
        "the credential first",
    ];
    let expected: Vec<(&str, bool)> = cases
        .iter()
        .map(|(label, ..)| (*label, admitted.contains(label)))
        .collect();
    assert_eq!(observed, expected);
}

/// Whether `presented` is break-glass from a loopback peer against `home`.
fn admits(home: &CredentialHome, presented: &str) -> bool {
    let headers = headers(&[("x-gobby-break-glass", presented)]);
    break_glass_admits(
        home.path(),
        &BreakGlassRequest {
            peer: Some(ip("127.0.0.1")),
            websocket: false,
            headers: &headers,
        },
    )
}

#[test]
fn break_glass_reads_an_owner_only_regular_credential_file_on_every_request() {
    let stripped = CredentialHome::new(&format!("  {BREAK_GLASS}\n"));
    let group_readable = CredentialHome::new(BREAK_GLASS);
    group_readable.chmod(0o640);
    let other_readable = CredentialHome::new(BREAK_GLASS);
    other_readable.chmod(0o604);
    let linked = CredentialHome::empty();
    let target = linked.path().join("elsewhere");
    std::fs::write(&target, BREAK_GLASS).expect("write the link target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
        .expect("restrict the link target");
    std::os::unix::fs::symlink(&target, linked.credential()).expect("link the credential");
    let directory = CredentialHome::empty();
    std::fs::create_dir(directory.credential()).expect("a directory in the credential's place");
    let fifo = CredentialHome::empty();
    fifo.mkfifo();
    let missing = CredentialHome::empty();
    let blank = CredentialHome::new(" \n");
    let observed = vec![
        (
            "surrounding whitespace is stripped",
            admits(&stripped, BREAK_GLASS),
        ),
        (
            "a group-readable file",
            admits(&group_readable, BREAK_GLASS),
        ),
        (
            "an other-readable file",
            admits(&other_readable, BREAK_GLASS),
        ),
        ("a symlink to the credential", admits(&linked, BREAK_GLASS)),
        ("a directory", admits(&directory, BREAK_GLASS)),
        ("a fifo", admits(&fifo, BREAK_GLASS)),
        ("a missing file", admits(&missing, BREAK_GLASS)),
        ("a blank file and an empty header", admits(&blank, "")),
    ];
    let expected = vec![
        ("surrounding whitespace is stripped", true),
        ("a group-readable file", false),
        ("an other-readable file", false),
        ("a symlink to the credential", false),
        ("a directory", false),
        ("a fifo", false),
        ("a missing file", false),
        ("a blank file and an empty header", false),
    ];
    assert_eq!(observed, expected);

    // The file is read again for every request, so a rotated credential takes effect at
    // once and the old one stops admitting.
    let rotated = "bg-ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210zyxwv";
    let home = CredentialHome::new(BREAK_GLASS);
    let before = (admits(&home, BREAK_GLASS), admits(&home, rotated));
    home.replace(rotated);
    let after = (admits(&home, BREAK_GLASS), admits(&home, rotated));
    assert_eq!((before, after), ((true, false), (false, true)));
}

#[test]
fn break_glass_refuses_a_credential_file_over_the_core_four_kib_bound() {
    let at_bound = "a".repeat(4096);
    let over_bound = "a".repeat(4097);
    let observed = (
        admits(&CredentialHome::new(&at_bound), &at_bound),
        admits(&CredentialHome::new(&over_bound), &over_bound),
    );
    assert_eq!(observed, (true, false));
}

#[test]
fn every_session_selector_header_counts_even_with_an_empty_value() {
    let cases = [
        ("x-gobby-session-id", "sess-1"),
        ("X-Gobby-Agent-Run-Id", "run-1"),
        ("x-gobby-managed-execution-id", "exec-1"),
        ("X-GOBBY-TERMINAL-CONTEXT", "{}"),
        ("x-gobby-session-id", ""),
        ("x-gobby-terminal-context", ""),
    ];
    let observed: Vec<bool> = cases
        .iter()
        .map(|pair| presents_session_selector(&headers(&[*pair])))
        .collect();
    assert_eq!(observed, vec![true; cases.len()]);
    // Project headers and the owner-free identity headers select no session.
    assert!(!presents_session_selector(&headers(&[
        ("x-gobby-project-id", "proj-a"),
        ("x-gobby-caller-project-id", "proj-a"),
        ("x-gobby-break-glass", BREAK_GLASS),
    ])));
}

#[test]
fn the_grant_routes_are_pythons_eleven_in_order() {
    assert_eq!(GRANT_ROUTES.len(), 11, "grant route count");
    let observed: Vec<(&str, &str)> = GRANT_ROUTES
        .iter()
        .map(|route| (route.method, route.route))
        .collect();
    assert_eq!(
        observed,
        vec![
            ("POST", "/api/embeddings"),
            ("GET", "/api/embeddings/status"),
            ("GET", "/api/embeddings/doctor"),
            ("GET", "/api/llm/status"),
            ("POST", "/api/llm/generate"),
            ("POST", "/api/llm/chat/completions"),
            ("GET", "/api/voice/status"),
            ("POST", "/api/voice/transcribe"),
            ("POST", "/api/code-index/graph/clear"),
            ("POST", "/api/code-index/graph/rebuild"),
            ("POST", "/api/code-index/invalidate"),
        ]
    );
}

#[test]
fn grant_routes_match_segment_for_segment_on_the_stripped_path() {
    let lowercase_post = Method::from_bytes(b"post").expect("an extension method");
    let cases: Vec<(&str, Method, &str)> = vec![
        ("exact", Method::POST, "/api/embeddings"),
        ("a lowercase method", lowercase_post, "/api/embeddings"),
        ("a trailing slash", Method::POST, "/api/embeddings/"),
        ("doubled leading slashes", Method::POST, "//api/embeddings"),
        ("a nested route", Method::GET, "/api/embeddings/status"),
        ("the last route", Method::POST, "/api/code-index/invalidate"),
        (
            "an image status path",
            Method::GET,
            "/api/llm/vision/status",
        ),
        (
            "an image extract path",
            Method::POST,
            "/api/llm/vision/extract",
        ),
        ("another method", Method::GET, "/api/embeddings"),
        ("a longer path", Method::POST, "/api/embeddings/extra"),
        ("an empty segment", Method::POST, "/api//embeddings"),
        ("a shorter path", Method::POST, "/api/llm"),
        ("not a grant route", Method::GET, "/api/projects"),
    ];
    let observed: Vec<(&str, Option<&str>)> = cases
        .iter()
        .map(|(label, method, path)| {
            (
                *label,
                match_grant_route(method, path).map(|route| route.route),
            )
        })
        .collect();
    assert_eq!(
        observed,
        vec![
            ("exact", Some("/api/embeddings")),
            ("a lowercase method", Some("/api/embeddings")),
            ("a trailing slash", Some("/api/embeddings")),
            ("doubled leading slashes", Some("/api/embeddings")),
            ("a nested route", Some("/api/embeddings/status")),
            ("the last route", Some("/api/code-index/invalidate")),
            ("an image status path", None),
            ("an image extract path", None),
            ("another method", None),
            ("a longer path", None),
            ("an empty segment", None),
            ("a shorter path", None),
            ("not a grant route", None),
        ]
    );
}

/// Whether `prefix` covers `path` on a segment boundary, as the routing table matches a
/// family's prefixes.
fn prefix_covers(prefix: &str, path: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A break-glass caller admitted with a runtime grant. Every call returns an equal one.
fn runtime_grant() -> Caller {
    let route = code_index::GRANT_ROUTES[0];
    let mut grant = Presenter::nobody().grant(route.store, route.operation());
    grant.issued_at = 1_700_000_000;
    grant.expires_at = 1_700_003_600;
    Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer: GrantBearer::BreakGlass,
    }))
}

/// One admission of every caller class, an unauthenticated one and a refused one.
fn admissions() -> Vec<Admission> {
    let agent = AgentClaims {
        kind: "session".into(),
        session_id: "sess-1".into(),
        project_id: "proj-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    };
    let callers = [
        Caller::ApiKey {
            user_id: "user-1".into(),
            machine_id: "machine-1".into(),
            key_id: "key-1".into(),
        },
        Caller::BreakGlass,
        Caller::Browser {
            user_id: "user-1".into(),
        },
        Caller::BrowserConfined(Confinement {
            user_id: "user-1".into(),
            project_id: "proj-a".into(),
            session_id: None,
            run_id: None,
            expires_at: 1_700_003_600,
        }),
        Caller::Agent(agent.clone()),
        Caller::AgentRenewal(agent),
        runtime_grant(),
        Caller::Internal {
            family: "grant_claimer",
            on_behalf: None,
        },
        Caller::daemon_owned(None, None, None),
    ];
    callers
        .into_iter()
        .map(Admission::Admitted)
        .chain([
            Admission::Unauthenticated,
            Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth"))),
        ])
        .collect()
}

/// Every claim on a grant route, as the claimant, the route's method and path, and what
/// claims it: the admission a family of the routing table claims it for, or a claim row of
/// a family or surface. As the routing table selects a claim, the rows of a family or
/// surface whose claims yield to the route table are skipped where the path has a route
/// table entry, that is where a prefix of some family in `families` covers it, and counted
/// everywhere else.
fn grant_claims(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    surfaces: &[&'static dyn RouteFamily<FrontDoorState>],
) -> Vec<(&'static str, &'static str, &'static str, String)> {
    let mut claimed = Vec::new();
    for route in GRANT_ROUTES {
        let method = Method::from_bytes(route.method.as_bytes()).expect("a grant method");
        let path = route.route.replace('*', "segment");
        let has_entry = families.iter().any(|family| {
            family
                .prefixes()
                .iter()
                .any(|prefix| prefix_covers(prefix, &path))
        });
        for family in families {
            // The routing table asks a family only about requests under its prefixes.
            if !family
                .prefixes()
                .iter()
                .any(|prefix| prefix_covers(prefix, &path))
            {
                continue;
            }
            for admission in admissions() {
                let caller = summary(&admission);
                let (mut parts, _) = request(method.clone(), &path, &[]).into_parts();
                parts.extensions.insert(admission);
                if family.claims(&parts) {
                    claimed.push((family.name(), route.method, route.route, caller));
                }
            }
        }
        for family in families.iter().chain(surfaces) {
            if has_entry && family.claims_yield_to_route_table() {
                continue;
            }
            for claim in family.route_claims() {
                // An upgrade row that names no path takes every WebSocket upgrade; a grant
                // route is never one, so only a row naming a path is read for upgrades.
                let names_path = claim.path.names_path();
                if claim.matches(&method, &path, false)
                    || (names_path && claim.matches(&method, &path, true))
                {
                    let row = "claim row".to_owned();
                    claimed.push((family.name(), route.method, route.route, row));
                }
            }
        }
    }
    claimed
}

/// A family over the code-index routes that claims a request for one admission only.
struct GrantClaimer(Admission);

impl RouteFamily<FrontDoorState> for GrantClaimer {
    fn name(&self) -> &'static str {
        "grant_claimer"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/code-index"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn claims(&self, parts: &Parts) -> bool {
        admission::of(parts) == &self.0
    }
}

#[test]
fn a_grant_route_claimed_for_any_one_admission_is_reported() {
    for admission in admissions() {
        let caller = summary(&admission);
        let family: &'static GrantClaimer = Box::leak(Box::new(GrantClaimer(admission)));
        let expected: Vec<_> = [
            "/api/code-index/graph/clear",
            "/api/code-index/graph/rebuild",
            "/api/code-index/invalidate",
        ]
        .into_iter()
        .map(|route| ("grant_claimer", "POST", route, caller.clone()))
        .collect();
        assert_eq!(grant_claims(&[family], &[]), expected);
    }
}

/// One catch-all claim row of every method and path, in the last claim phase.
static CATCH_ALL_ROW: [RouteClaim; 1] = [RouteClaim {
    method: None,
    path: PathMatch::Any,
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// A family with no prefixes and one catch-all claim row, whose claims yield to the route
/// table when `yields` is set.
struct CatchAll {
    name: &'static str,
    yields: bool,
}

impl RouteFamily<FrontDoorState> for CatchAll {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CATCH_ALL_ROW
    }

    fn claims_yield_to_route_table(&self) -> bool {
        self.yields
    }
}

/// The prefix of the route table entry [`Covering`] gives the paths under it.
const COVERED: &str = "/api/code-index";

/// A route table family over [`COVERED`] that claims nothing and has no claim rows, so it
/// only gives the paths under its prefix a route table entry.
struct Covering;

impl RouteFamily<FrontDoorState> for Covering {
    fn name(&self) -> &'static str {
        "covering"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[COVERED]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}

static RIVAL: CatchAll = CatchAll {
    name: "rival",
    yields: false,
};
static FALLBACK: CatchAll = CatchAll {
    name: "fallback",
    yields: true,
};

/// A catch-all claim row that does not yield is reported on every grant route whatever the
/// entries; one that yields is reported only where no family of the routing table has a
/// prefix covering the path.
#[test]
fn a_yielding_claim_row_is_reported_only_where_no_route_entry_covers_it() {
    let covering: &'static dyn RouteFamily<FrontDoorState> = &Covering;
    let rows = |name: &'static str, skip_covered: bool| -> Vec<_> {
        GRANT_ROUTES
            .iter()
            .filter(|route| {
                !(skip_covered && prefix_covers(COVERED, &route.route.replace('*', "segment")))
            })
            .map(|route| (name, route.method, route.route, "claim row".to_owned()))
            .collect()
    };
    let everywhere = rows("fallback", false);
    let uncovered = rows("fallback", true);
    assert_eq!(everywhere.len(), GRANT_ROUTES.len());
    assert!(
        !uncovered.is_empty() && uncovered.len() < everywhere.len(),
        "the covered prefix takes some grant routes and leaves others"
    );

    assert_eq!(grant_claims(&[], &[&RIVAL]), rows("rival", false));
    assert_eq!(grant_claims(&[covering], &[&RIVAL]), rows("rival", false));
    assert_eq!(grant_claims(&[&RIVAL], &[]), rows("rival", false));
    assert_eq!(grant_claims(&[covering, &RIVAL], &[]), rows("rival", false));

    assert_eq!(grant_claims(&[], &[&FALLBACK]), everywhere);
    assert_eq!(grant_claims(&[covering], &[&FALLBACK]), uncovered);
    assert_eq!(grant_claims(&[&FALLBACK], &[]), everywhere);
    assert_eq!(grant_claims(&[covering, &FALLBACK], &[]), uncovered);
}

/// The front door answers a refusal only on a claimed request, so the family claims its routes
/// whatever the admission.
#[test]
fn voice_and_code_index_claim_their_grant_routes_for_every_admission() {
    let home = Path::new("/nonexistent/gobby-home");
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-grant-registry-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    let families = selectable(Some(&pool), home);
    let names: Vec<&str> = families.iter().map(|family| family.name()).collect();
    assert!(names.contains(&"runtime"), "the pool selects every family");

    let voice_routes = [
        ("voice", "GET", "/api/voice/status"),
        ("voice", "POST", "/api/voice/transcribe"),
    ];
    let code_index_routes = code_index::GRANT_ROUTES
        .iter()
        .map(|route| ("code_index", "POST", route.path));
    let expected: Vec<_> = voice_routes
        .into_iter()
        .chain(code_index_routes)
        .flat_map(|(family, method, path)| {
            admissions()
                .into_iter()
                .map(move |admission| (family, method, path, summary(&admission)))
        })
        .collect();
    assert_eq!(grant_claims(&families, &surfaces()), expected);
}
