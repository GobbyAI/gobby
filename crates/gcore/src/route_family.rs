//! The route-family seam: a group of HTTP routes the front door can serve itself.
//!
//! gdaemon composes families into its routing table and picks each family's
//! `Proxy | Native | Compare` backend from bootstrap `front_door.routes`. Family
//! crates implement this trait without depending on gdaemon.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};

use crate::admission::BrowserScope;
use crate::admission::grant::GrantRequirement;
use crate::bootstrap::RouteBackend;
use crate::family::FamilyContext;
use crate::family::lifecycle::{Activation, HookError, SpawnKind, StopFailure, StopMode};

pub mod multipart;

/// A body check run before a forward to the proxy: `Some` is the answer that refuses the
/// forward, `None` lets it go. The answer repeats nothing of the body.
pub type ForwardScreen = fn(&[u8]) -> Option<Response<Body>>;

/// A boxed future that may borrow from the family or the request state for `'a`.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Builds a future in this function's own stack frame and moves it to the heap. A dispatcher
/// that awaits one of many futures otherwise reserves stack for all of them on every poll.
#[inline(never)]
pub fn boxed<'a, F>(make: impl FnOnce() -> F) -> BoxFut<'a, F::Output>
where
    F: Future + Send + 'a,
{
    Box::pin(make())
}

/// Compare's read point for one GET or HEAD: the ordered forward-only revision values the
/// family read, compared for equality only. Each value is one the writing transaction
/// advances under a row lock, so equal points mean no write to the rows the route reads
/// committed between them. The values never appear in `Debug`, a log or a response.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadPoint(Vec<i64>);

impl ReadPoint {
    /// The point for `revisions`, in the family's fixed order.
    pub fn new(revisions: Vec<i64>) -> Self {
        Self(revisions)
    }
}

impl std::fmt::Debug for ReadPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadPoint(..)")
    }
}

/// The family could not read its point; Compare records the pair `unstable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadPointUnavailable;

/// Where a claim runs relative to the front door's refusal gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// The claim answers even while the backend refuses requests.
    BeforeRefusal,
    /// The claim runs only for requests the refusal gate lets through.
    AfterRefusal,
}

/// Whether a claim's handler runs before or after the credential check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// The handler runs before any credential check.
    Unchecked,
    /// The handler runs after authentication. Identity may still be absent: a request
    /// without credentials passes authentication with no identity, so a handler that
    /// acts on a caller refuses an absent one.
    AfterAuthenticate,
}

/// How a claim matches the request path, which the front door passes percent-decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathMatch {
    /// The path equals the string.
    Exact(&'static str),
    /// The path equals the string or continues it past a `/` boundary.
    Segment(&'static str),
    /// The path starts with the string.
    RawPrefix(&'static str),
    /// The path has the template's segments, each `{}` standing for exactly one non-empty
    /// segment and every other segment equal to the template's, with nothing past the last.
    Template(&'static str),
    /// Every path.
    Any,
    /// Every path whose [`first_segment`] is none of the listed segments.
    AnyExcept(&'static [&'static str]),
}

impl PathMatch {
    /// Whether the row names a path. A row that names none (`Any`, `AnyExcept`) is a
    /// catch-all: it takes every upgrade, and it does not mark a path as served natively.
    pub const fn names_path(self) -> bool {
        !matches!(self, Self::Any | Self::AnyExcept(_))
    }
}

/// The first non-empty segment of `path`, so `/api/x`, `//api/x` and `api` all give `api`
/// and `/` gives the empty string.
pub fn first_segment(path: &str) -> &str {
    path.trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default()
}

/// Which peers a claim accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRule {
    /// Every peer.
    Any,
    /// Only loopback peers. An IPv4-mapped IPv6 address counts as its IPv4 address, so
    /// the test is `peer.ip().to_canonical().is_loopback()`.
    LoopbackOnly,
}

/// Whether a claim applies to upgrade requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Upgrade and plain requests alike.
    Any,
    /// Upgrade requests only.
    UpgradeOnly,
}

/// One row of a family's claim table: a request shape the family answers itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteClaim {
    /// The method the row answers, or every method when `None`.
    pub method: Option<Method>,
    /// How the row matches the request path.
    pub path: PathMatch,
    /// Where the row runs relative to the refusal gate.
    pub gate: Gate,
    /// Whether the row's handler runs before or after the credential check.
    pub credential: Credential,
    /// Which peers the row accepts.
    pub peer: PeerRule,
    /// Whether the row applies to upgrade requests.
    pub kind: Kind,
}

impl RouteClaim {
    /// Whether this row claims a request with the given method, path and upgrade flag. The
    /// front door passes the path percent-decoded, as Python's router reads it.
    pub fn matches(&self, method: &Method, path: &str, upgrade: bool) -> bool {
        let method_matches = self.method.as_ref().is_none_or(|claimed| claimed == method);
        let path_matches = match self.path {
            PathMatch::Exact(exact) => path == exact,
            PathMatch::Segment(segment) => path
                .strip_prefix(segment)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
            PathMatch::RawPrefix(prefix) => path.starts_with(prefix),
            PathMatch::Template(template) => {
                let mut segments = path.split('/');
                template.split('/').all(|expected| {
                    segments.next().is_some_and(|segment| match expected {
                        "{}" => !segment.is_empty(),
                        literal => segment == literal,
                    })
                }) && segments.next().is_none()
            }
            PathMatch::Any => true,
            PathMatch::AnyExcept(excluded) => !excluded.contains(&first_segment(path)),
        };
        let kind_matches = match self.kind {
            Kind::Any => true,
            Kind::UpgradeOnly => upgrade,
        };
        method_matches && path_matches && kind_matches
    }
}

/// A group of routes that gdaemon can serve itself, over router state `S`.
///
/// A family with its own state returns `Router::new().route(..).with_state(own)`,
/// which is a `Router<S>` for any `S`.
pub trait RouteFamily<S>: Send + Sync {
    /// The family name used as the key in `front_door.routes`.
    fn name(&self) -> &'static str;
    /// Path prefixes the family owns; matched on whole path segments.
    fn prefixes(&self) -> &'static [&'static str];
    /// Native handlers. Requests under a claimed prefix that no handler matches are
    /// proxied.
    fn router(&self) -> Router<S>;
    /// The backend used when `front_door.routes` has no entry for this family.
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }
    /// WebSocket ports installed when the effective family backend is Native.
    fn websocket(&self, _state: &S) -> crate::family::websocket::WsFamilyPorts {
        crate::family::websocket::WsFamilyPorts::default()
    }
    /// False sends the request to the proxy unchanged, whatever the backend.
    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
    /// Compare mode, claimed non-GET/HEAD request: check the proxied response against
    /// the request that produced it. `request` is the body bytes compare already
    /// buffered.
    fn check_proxied<'a>(
        &'a self,
        _parts: &'a Parts,
        _request: &'a [u8],
        _status: StatusCode,
        _response: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = ProxiedCheck> + Send + 'a>> {
        Box::pin(async { ProxiedCheck::Skipped })
    }
    /// Compare mode, claimed GET/HEAD from an admitted caller: a probe of the read point
    /// for the rows this request reads, taken once before the paired legs and once after
    /// both answer. `None`, the default, means the route has no probe.
    ///
    /// An override parses its selector with the same family function its read handler
    /// calls, reads only the verified scope `Admission` carries in `parts`, and copies both
    /// into owned values before returning, so the future borrows only the family.
    /// A failure returns the unit error: the probe never formats a probe value or a
    /// value-bearing error into panic text, because a caught panic's message still
    /// reaches the runtime log through the default panic hook.
    fn read_point(
        &self,
        _parts: &Parts,
    ) -> Option<BoxFut<'_, Result<ReadPoint, ReadPointUnavailable>>> {
        None
    }
    /// Whether the front door answers a CORS preflight for `method` on `path` itself. A
    /// route-table family's `claims` may depend on the caller, which a preflight does not
    /// carry, so the family declares preflight ownership here without reference to any
    /// caller. False sends the preflight on its usual path.
    fn preflight_owned(&self, _method: &Method, _path: &str) -> bool {
        false
    }
    /// The check `method` on the decoded `path` must pass before any forward to the proxy.
    /// The front door reads the body within its bound and answers with the check's refusal
    /// instead of forwarding; a native handler of a claimed request reads the body unchanged.
    /// `None`, the default, forwards the request unread.
    fn forward_screen(&self, _method: &Method, _path: &str) -> Option<ForwardScreen> {
        None
    }
    /// What the family's routes serve to a caller confined to one project by a class B
    /// cookie. `None` refuses that caller on every route of the family.
    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        None
    }
    /// The rows of the family's claim table. A family with none is reached through its
    /// prefixes alone.
    fn route_claims(&self) -> &'static [RouteClaim] {
        &[]
    }
    /// The runtime-grant routes the family binds. The front door admits a caller presenting a
    /// grant on a bound route as `Caller::RuntimeGrant` while the family serves it natively;
    /// a family with none leaves every grant route to the proxy.
    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        &[]
    }
    /// False leaves the family's claims unanswered, whatever their rows say.
    fn claim_enabled(&self, _state: &S) -> bool {
        true
    }
    /// Whether a matching claim owns the preflight for this request path and method.
    /// The requested method may be absent if its header did not parse.
    fn claim_preflight(&self, _state: &S, _method: Option<&Method>, _path: &str) -> bool {
        true
    }
    /// Answers a request that one of the family's rows claimed. `Ok(request)` continues
    /// to the next phase; `Err(response)` answers the request.
    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
            Err(response)
        })
    }
    /// Lower ranks start first; families with equal ranks keep their registry order.
    /// Deactivation runs in the reverse of start order.
    fn start_rank(&self) -> u8 {
        0
    }
    /// Runs once per process, before admission.
    fn start<'a>(&'a self, _ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    /// Runs once per lease acquisition, before the supervised lifetime's entry heartbeat.
    /// An effect that needs the lease's authority (a write, a spawned task, a call a peer daemon
    /// must not repeat) must carry its own fence, by stopping on the context's lease state or by
    /// guarding the effect in its own SQL. Heartbeats verify that lease state only from the
    /// admission to the lifetime's last heartbeat before its release; outside that interval it
    /// can read Active with nothing verifying it, so an effect that must not outlive the lease
    /// needs its own SQL guard there.
    fn activate<'a>(
        &'a self,
        _activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    /// Runs once per lease release or drain, in reverse start order. It also unwinds a
    /// fatal `start` or `activate`, the failing family's own included, so it must be safe
    /// on a family that is only partly started or activated: it releases what was
    /// acquired and skips what was not.
    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async { Ok(()) })
    }
    /// Runs before each worker spawn.
    fn before_spawn<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _spawn: SpawnKind,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    /// Runs after each healthy start or respawn of the worker.
    fn after_healthy<'a>(&'a self, _ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    /// Runs once, when recovery completes.
    fn recovery_complete<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }

    /// A family whose claims are a fallback yields them to any route table entry for the path.
    fn claims_yield_to_route_table(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(path: &'static str) -> RouteClaim {
        RouteClaim {
            method: None,
            path: PathMatch::Template(path),
            gate: Gate::AfterRefusal,
            credential: Credential::AfterAuthenticate,
            peer: PeerRule::Any,
            kind: Kind::Any,
        }
    }

    /// An `AnyExcept` row claims every path except those whose first non-empty segment it
    /// lists, and names no path.
    #[test]
    fn an_any_except_row_skips_only_its_listed_first_segments() {
        let claim = RouteClaim {
            path: PathMatch::AnyExcept(&["api"]),
            ..template("/unused")
        };
        let get = Method::GET;
        assert!(!claim.matches(&get, "/api/voice/status", false));
        assert!(!claim.matches(&get, "//api/voice/status", false));
        assert!(!claim.matches(&get, "/api", false));
        assert!(claim.matches(&get, "/some/spa/route", false));
        assert!(claim.matches(&get, "/apiary", false));
        assert!(claim.matches(&get, "/", false));
        assert!(!claim.path.names_path());
        assert!(!PathMatch::Any.names_path());
        assert!(PathMatch::Segment("/api").names_path());
    }

    /// A template claims exactly one non-empty segment for each `{}`, its literal segments
    /// as written, and nothing past its last segment.
    #[test]
    fn a_template_claims_one_non_empty_segment_per_placeholder_and_nothing_more() {
        let (server, tool) = (
            template("/api/mcp/{}/tools"),
            template("/api/mcp/{}/tools/{}"),
        );
        let paths = [
            "/api/mcp/fixture/tools",
            "/api/mcp/tools/tools",
            "/api/mcp/fixture/tools/probe",
            "/api/mcp//tools",
            "/api/mcp/fixture/tools/",
            "/api/mcp/fixture/tools/probe/extra",
            "/api/mcp/fixture//tools",
            "/api/mcp/tools",
            "/api/mcp/servers",
            "/api/mcp/tools/recommend",
            "/api/mcp/tools/search",
            "/api/mcp/tools/embed",
            "/api/mcp/tools/call",
            "/api/mcp/fixture/tool",
            "/api/mcpx/fixture/tools",
            "/api/mcp/a/b/tools",
        ];
        let observed: Vec<(&str, bool, bool)> = paths
            .iter()
            .map(|path| {
                (
                    *path,
                    server.matches(&Method::GET, path, false),
                    tool.matches(&Method::POST, path, false),
                )
            })
            .collect();
        let claimed = |path: &str| match path {
            "/api/mcp/fixture/tools" | "/api/mcp/tools/tools" => (true, false),
            "/api/mcp/fixture/tools/probe" => (false, true),
            _ => (false, false),
        };
        let expected: Vec<(&str, bool, bool)> = paths
            .iter()
            .map(|path| {
                let (server, tool) = claimed(path);
                (*path, server, tool)
            })
            .collect();
        assert_eq!(observed, expected);
    }
}

/// The outcome of [`RouteFamily::check_proxied`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxiedCheck {
    /// The family does not check this request.
    Skipped,
    /// The proxied response is consistent with the request.
    Verified,
    /// A JSON pointer or reason naming the inconsistency, never request or response
    /// values.
    Mismatch(String),
}
