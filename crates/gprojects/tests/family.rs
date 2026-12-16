//! Dispatch and service-state contracts of the Projects family.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use axum::http::{Method, Request};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteFamily};
use gobby_projects::inventory::ROUTES;
use gobby_projects::{PROJECTS, ProjectServices};

/// The three prefixes the family owns.
const OWNED_PREFIXES: [&str; 3] = ["/api/projects", "/api/files", "/api/chat/attachments"];

/// Prefixes the other registered families own. Literal: gdaemon's table is out of reach
/// here, and gdaemon's own registry test checks the real one.
const OTHER_FAMILY_PREFIXES: [&str; 3] = ["/api/health", "/api/runtime", "/api/config"];

fn family() -> &'static dyn RouteFamily<()> {
    &PROJECTS
}

fn parts(method: Method, uri: &str) -> Parts {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(())
        .expect("a valid request")
        .into_parts()
        .0
}

/// True when `path` is `prefix` or sits below it on a whole segment.
fn under(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Every `HTTP <METHOD> <path>` key of the parity ledger under the owned prefixes.
fn ledger_keys() -> BTreeSet<(String, String)> {
    let ledger = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/port/ledger.md");
    let text = std::fs::read_to_string(ledger).expect("the parity ledger is readable");
    text.lines()
        .filter_map(|line| line.strip_prefix("| `HTTP "))
        .filter_map(|rest| rest.split_once('`').map(|(key, _)| key))
        .filter_map(|key| key.split_once(' '))
        .filter(|(_, path)| OWNED_PREFIXES.iter().any(|prefix| under(path, prefix)))
        .map(|(method, path)| (method.to_owned(), path.to_owned()))
        .collect()
}

/// A ledger path with each `{param}` segment replaced by a concrete value.
fn concrete(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "p1"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn canonical_hub_routes_are_inventoried_while_default_is_proxy() {
    assert_eq!(family().default_backend(), RouteBackend::Proxy);

    let expected = BTreeSet::from([
        ("GET", "/api/hub/user"),
        ("PUT", "/api/hub/user"),
        ("GET", "/api/hub/chat/attachments/limits"),
        ("GET", "/api/hub/chat/attachments/{attachment_id}/content"),
        ("POST", "/api/hub/chat/attachments"),
        ("DELETE", "/api/hub/chat/attachments/{attachment_id}"),
    ]);
    let actual: Vec<_> = ROUTES
        .iter()
        .filter(|row| {
            under(row.path, "/api/hub/user") || under(row.path, "/api/hub/chat/attachments")
        })
        .map(|row| (row.method, row.path))
        .collect();
    assert_eq!(
        actual.iter().copied().collect::<BTreeSet<_>>(),
        expected,
        "prepared hub inventory must match the canonical methods and paths"
    );
    assert_eq!(actual.len(), expected.len(), "duplicate hub inventory rows");
}

#[test]
fn canonical_user_document_is_claimed_for_compare() {
    let mut put = parts(Method::PUT, "/api/hub/user");
    put.extensions
        .insert(Admission::Admitted(Caller::BreakGlass));
    assert!(
        family().claims(&put),
        "the route table must select the Projects verifier for a canonical PUT"
    );

    put.uri = "/api/hub/user/unknown".parse().unwrap();
    assert!(!family().claims(&put));
}

#[test]
fn dispatch_is_exact() {
    let family = family();
    assert_eq!(family.name(), "projects");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    let claims = family.route_claims();
    let rows = [
        (Method::POST, PathMatch::Exact("/api/nodes/admission")),
        (Method::GET, PathMatch::Exact("/api/files/user-md")),
        (Method::PUT, PathMatch::Exact("/api/files/user-md")),
        (
            Method::GET,
            PathMatch::Exact("/api/chat/attachments/limits"),
        ),
        (Method::POST, PathMatch::Exact("/api/chat/attachments")),
        (Method::GET, PathMatch::RawPrefix("/api/chat/attachments/")),
        (
            Method::DELETE,
            PathMatch::RawPrefix("/api/chat/attachments/"),
        ),
        (Method::GET, PathMatch::Exact("/api/projects")),
        (Method::GET, PathMatch::RawPrefix("/api/projects/")),
        (Method::GET, PathMatch::Exact("/api/files/projects")),
        (Method::POST, PathMatch::RawPrefix("/api/projects/")),
        (Method::GET, PathMatch::Exact("/api/files/tree")),
        (Method::GET, PathMatch::Exact("/api/files/read")),
        (Method::GET, PathMatch::Exact("/api/files/image")),
        (Method::GET, PathMatch::Exact("/api/files/git-status")),
        (Method::GET, PathMatch::Exact("/api/files/git-diff")),
        (Method::POST, PathMatch::Exact("/api/files/write")),
    ];
    assert_eq!(claims.len(), rows.len(), "exactly the listed rows");
    for (row, (method, path)) in claims.iter().zip(rows) {
        assert_eq!(row.method, Some(method));
        assert_eq!(row.path, path);
        assert!(matches!(row.gate, Gate::AfterRefusal));
        assert!(matches!(row.credential, Credential::AfterAuthenticate));
        assert!(matches!(row.peer, PeerRule::Any));
        assert!(matches!(row.kind, Kind::Any));
    }

    let prefixes: BTreeSet<&str> = family.prefixes().iter().copied().collect();
    assert_eq!(
        family.prefixes().len(),
        3,
        "exactly three prefixes, no duplicates"
    );
    assert_eq!(
        prefixes,
        OWNED_PREFIXES.into_iter().collect::<BTreeSet<_>>()
    );

    for prefix in family.prefixes() {
        for other in OTHER_FAMILY_PREFIXES {
            assert!(
                !under(prefix, other) && !under(other, prefix),
                "{prefix} must not equal or nest with {other}"
            );
        }
    }

    let expected = ledger_keys();
    assert_eq!(
        expected.len(),
        23,
        "the ledger holds 23 keys under the owned prefixes"
    );
    let inventory: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|row| (row.method.to_owned(), row.path.to_owned()))
        .collect();
    assert_eq!(
        inventory.len(),
        ROUTES.len(),
        "the inventory has no duplicate rows"
    );
    assert_eq!(
        inventory, expected,
        "the inventory equals the ledger's keys"
    );
    for row in ROUTES {
        let method = Method::from_bytes(row.method.as_bytes()).expect("a valid method");
        let uri = concrete(row.path);
        assert!(
            !family.claims(&parts(method, &uri)),
            "{} {uri} is unclaimed",
            row.method
        );
    }
    for prefix in OWNED_PREFIXES {
        for method in [Method::OPTIONS, Method::TRACE] {
            assert!(
                !family.claims(&parts(method.clone(), prefix)),
                "{method} {prefix}"
            );
        }
        let unknown = format!("{prefix}/p1/unknown-sub-path");
        assert!(
            !family.claims(&parts(Method::GET, &unknown)),
            "GET {unknown}"
        );
    }
}

/// A publisher that refuses every frame; the family publishes none.
struct Refusing;

impl FramePublisher for Refusing {
    fn publish_frames(
        &self,
        _filter: &serde_json::Value,
        _frames: Vec<String>,
    ) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

fn context_with_pool(pool: Arc<Pool>, home: PathBuf) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(Refusing),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home,
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    })
}

#[tokio::test]
async fn mode_assembly_is_scoped() {
    let bare = ProjectServices::from_context(&FamilyContext::unconfigured());
    assert!(!bare.has_datastore(), "no serve pool, no datastore");
    assert!(bare.serve_pool().is_none());

    let pool = Arc::new(
        Pool::build(
            "postgresql://127.0.0.1:1/none",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-projects-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool builds without connecting"),
    );
    let home = PathBuf::from("/nonexistent/projects-family-home");
    let ctx = context_with_pool(Arc::clone(&pool), home.clone());

    let services = ProjectServices::from_context(&ctx);
    assert!(services.has_datastore(), "the serve pool is carried");
    assert!(
        services
            .serve_pool()
            .is_some_and(|held| Arc::ptr_eq(held, &pool)),
        "the carried pool is the context's pool"
    );
    assert_eq!(services.home(), home.as_path());
    assert_eq!(
        pool.status().size,
        0,
        "building the state opens no connection"
    );

    let family = family();
    family.start(&ctx).await.expect("start succeeds");
    family
        .start(&FamilyContext::unconfigured())
        .await
        .expect("a second start succeeds");
    let started = PROJECTS.services().expect("start sets the services");
    assert!(started.has_datastore(), "the first start's state is kept");
    assert_eq!(started.home(), home.as_path());
    assert_eq!(pool.status().size, 0, "start opens no connection");
}
