//! Record-route admission (memory-family 8.1, #26993): which requests the family claims on
//! the 11 record rows, and what each caller class gets from the read handlers. Python's
//! permissions decide every row; the write rows live in `writes.rs` beside their effect probes.

use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::Response,
};
use gobby_core::{
    admission::{
        ADMISSION_UNAVAILABLE, Admission, AgentClaims, Caller, Confinement, LauncherScope, Refusal,
        grant::{GrantBearer, RuntimeGrantCaller},
    },
    grant::{DirectConnections, managed_direct_grant},
    route_family::RouteFamily,
};
use gobby_memory::MemoryFamily;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{MEMORY, PROJECT, context, database, execute, pool};

const FOREIGN_PROJECT: &str = "00000000-0000-4000-8000-0000000000f1";
const FOREIGN_MEMORY: &str = "f1c532a9-91d3-55d0-8bd2-534f4e767e42";
const AGENT_SESSION: &str = "00000000-0000-4000-8000-000000000a01";

/// The 11 record rows of owners.tsv MEM-1, with a concrete id where the route takes one.
fn record_rows() -> [(Method, String); 11] {
    let member = format!("/api/memories/{MEMORY}");
    [
        (Method::GET, "/api/memories".into()),
        (Method::GET, "/api/memories/search?q=Corpus".into()),
        (Method::GET, "/api/memories/stats".into()),
        (Method::GET, member.clone()),
        (Method::POST, "/api/memories".into()),
        (Method::PUT, member.clone()),
        (Method::DELETE, member.clone()),
        (Method::POST, format!("{member}/restore")),
        (Method::POST, format!("{member}/promote")),
        (Method::POST, format!("{member}/demote")),
        (Method::POST, format!("{member}/move")),
    ]
}

fn claims(project_id: &str) -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: AGENT_SESSION.into(),
        project_id: project_id.into(),
        machine_id: "memory-fixture-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

pub(super) fn api_key() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "fixture-user".into(),
        machine_id: "fixture-machine".into(),
        key_id: "fixture-key".into(),
    })
}

pub(super) fn browser() -> Admission {
    Admission::Admitted(Caller::Browser {
        user_id: "fixture-user".into(),
    })
}

pub(super) fn managed_browser() -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.into(),
        session_id: Some(AGENT_SESSION.into()),
        run_id: None,
        expires_at: i64::MAX,
    }))
}

fn runtime_grant() -> Admission {
    let grant = managed_direct_grant(
        PROJECT,
        "memory-fixture-machine",
        &DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
    );
    Admission::Admitted(Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer: GrantBearer::Agent(claims(PROJECT)),
    })))
}

/// Every caller class Python refuses on the record reads, named, with no admission last.
pub(super) fn refused_readers() -> Vec<(&'static str, Option<Admission>)> {
    vec![
        (
            "agent",
            Some(Admission::Admitted(Caller::Agent(claims(PROJECT)))),
        ),
        (
            "agent renewal",
            Some(Admission::Admitted(Caller::AgentRenewal(claims(PROJECT)))),
        ),
        ("runtime grant", Some(runtime_grant())),
        (
            "internal",
            Some(Admission::Admitted(Caller::Internal {
                family: "other",
                on_behalf: None,
            })),
        ),
        (
            "daemon owned",
            Some(Admission::Admitted(Caller::DaemonOwned {
                pipeline_execution_id: None,
                launcher: LauncherScope::unbound(),
            })),
        ),
    ]
}

async fn answer(response: Response) -> (StatusCode, Value) {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("read the reply");
    (
        parts.status,
        serde_json::from_slice(&bytes).expect("a JSON reply"),
    )
}

async fn read(
    family: &dyn RouteFamily<()>,
    path: &str,
    admission: Option<Admission>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(path);
    if let Some(admission) = admission {
        request = request.extension(admission);
    }
    let request = request.body(Body::empty()).expect("a read request");
    answer(family.router().oneshot(request).await.expect("a reply")).await
}

async fn seeded_family(db: &gobby_test_support::database::RunDatabase) -> MemoryFamily {
    execute(
        db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{FOREIGN_PROJECT}', 'foreign project');
             INSERT INTO memories (id, project_id, memory_type, content, created_at, updated_at)
             VALUES ('{FOREIGN_MEMORY}', '{FOREIGN_PROJECT}', 'fact',
                     'Corpus memory of another project.', '2026-01-02 00:00:00+00',
                     '2026-01-02 00:00:00+00');"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("start the record fixture");
    family
}

fn request(
    method: &Method,
    path: &str,
    admission: Option<Admission>,
) -> axum::http::request::Parts {
    let mut request = Request::builder().method(method.clone()).uri(path);
    if let Some(admission) = admission {
        request = request.extension(admission);
    }
    request.body(()).expect("a request").into_parts().0
}

/// The family claims the 11 record rows for every attached admission, so the handlers decide
/// each caller class; it leaves every other memory request, and any request without an
/// admission, to Python, which checks credentials itself.
#[tokio::test]
async fn record_claims_cover_the_11_rows() {
    let db = database(true).await;
    let family = seeded_family(&db).await;
    let family: &dyn RouteFamily<()> = &family;
    let admissions = [
        ("break glass", Admission::Admitted(Caller::BreakGlass)),
        ("api key", api_key()),
        ("browser", browser()),
        ("managed browser", managed_browser()),
        ("agent", Admission::Admitted(Caller::Agent(claims(PROJECT)))),
        ("unauthenticated", Admission::Unauthenticated),
        (
            "rejected",
            Admission::Rejected(Refusal::new(
                StatusCode::UNAUTHORIZED,
                Some("invalid_token"),
            )),
        ),
    ];
    for (method, path) in record_rows() {
        for (name, admission) in &admissions {
            assert!(
                family.claims(&request(&method, &path, Some(admission.clone()))),
                "{name} {method} {path} is claimed"
            );
        }
        assert!(
            !family.claims(&request(&method, &path, None)),
            "{method} {path} without an admission stays with Python"
        );
    }

    let member = format!("/api/memories/{MEMORY}");
    let unclaimed = [
        // Memory 2: graph reads and jobs, maintenance.
        (Method::GET, "/api/memories/graph".to_owned()),
        (Method::GET, "/api/memories/graph/counts".into()),
        (Method::GET, "/api/memories/graph/entities".into()),
        (
            Method::GET,
            "/api/memories/graph/entities/key/neighbors".into(),
        ),
        (Method::POST, "/api/memories/graph/rebuild".into()),
        (Method::GET, "/api/memories/graph/rebuild/status".into()),
        (Method::POST, "/api/memories/graph/clear".into()),
        (Method::POST, "/api/memories/crossrefs/rebuild".into()),
        (Method::POST, "/api/memories/reconcile".into()),
        (Method::POST, "/api/memories/invalidate".into()),
        (Method::POST, "/api/memories/embeddings/reindex".into()),
        // Literal routes are never read as a record id, whatever the method.
        (Method::PUT, "/api/memories/graph".into()),
        (Method::DELETE, "/api/memories/search".into()),
        // Methods no record row serves.
        (Method::HEAD, "/api/memories".into()),
        (Method::HEAD, "/api/memories/search?q=Corpus".into()),
        (Method::HEAD, "/api/memories/stats".into()),
        (Method::HEAD, member.clone()),
        (Method::PATCH, member.clone()),
        (Method::PUT, "/api/memories".into()),
        (Method::DELETE, "/api/memories".into()),
        (Method::POST, "/api/memories/search".into()),
        (Method::POST, member.clone()),
        (Method::GET, format!("{member}/restore")),
        (Method::POST, format!("{member}/archive")),
        (Method::POST, format!("{member}/restore/extra")),
    ];
    for (method, path) in unclaimed {
        assert!(
            !family.claims(&request(
                &method,
                &path,
                Some(Admission::Admitted(Caller::BreakGlass))
            )),
            "{method} {path} stays with Python"
        );
    }
    // The dream routes keep their own claim through the full family.
    assert!(family.claims(&request(&Method::POST, "/memory/dream", None)));
}

/// The reply without the counters an admitted search bumps after answering, so two admitted
/// reads compare by what they return rather than by when they ran.
fn stable((status, mut body): (StatusCode, Value)) -> (StatusCode, Value) {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("surfaced_count");
                map.remove("last_surfaced_at");
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut body);
    (status, body)
}

/// What Python shows an operator it shows every reader class Python admits, a managed
/// browser included: with no selector, every project's memories, and a short id resolved
/// across projects. A refused class gets its refusal and no record, and changes no stored
/// state: memory rows, surfaced and access counters included, and the projection journal.
#[tokio::test]
async fn reads_answer_every_caller_class_as_python() {
    let db = database(true).await;
    let family = seeded_family(&db).await;
    let family: &dyn RouteFamily<()> = &family;
    let reads = [
        "/api/memories".to_owned(),
        format!("/api/memories?project_id={PROJECT}"),
        "/api/memories/search?q=Corpus".into(),
        format!("/api/memories/search?q=Corpus&project_id={PROJECT}"),
        "/api/memories/stats".into(),
        format!("/api/memories/stats?project_id={PROJECT}"),
        format!("/api/memories/{FOREIGN_MEMORY}"),
        "/api/memories/f1c532a9".into(),
        format!("/api/memories/{MEMORY}?project_id={PROJECT}"),
    ];
    let forbidden = answer(Refusal::new(StatusCode::FORBIDDEN, None).into_response()).await;
    let unavailable = answer(
        Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(ADMISSION_UNAVAILABLE)).into_response(),
    )
    .await;
    let rejected = Refusal::new(StatusCode::UNAUTHORIZED, Some("invalid_token"));
    let rejected_answer = answer(rejected.clone().into_response()).await;
    // Refusals run first, against rows no read has touched yet.
    let rows = super::writes::memory_rows(&db).await;
    let journal = super::writes::projection_changes(&db).await;
    for path in &reads {
        assert_eq!(
            read(family, path, Some(Admission::Unauthenticated)).await,
            (
                StatusCode::UNAUTHORIZED,
                json!({"detail": "Authentication required"})
            ),
            "unauthenticated {path}"
        );
        assert_eq!(
            read(family, path, Some(Admission::Rejected(rejected.clone()))).await,
            rejected_answer,
            "a rejected admission keeps its refusal on {path}"
        );
        for (name, admission) in refused_readers() {
            assert_eq!(
                read(family, path, admission).await,
                forbidden,
                "{name} is refused {path}"
            );
        }
        assert_eq!(
            read(family, path, None).await,
            unavailable,
            "a read without an admission is refused {path}"
        );
    }
    assert_eq!(
        super::writes::memory_rows(&db).await,
        rows,
        "a refused read changes no memory row"
    );
    assert_eq!(
        super::writes::projection_changes(&db).await,
        journal,
        "a refused read appends no journal entry"
    );

    for path in &reads {
        let operator =
            stable(read(family, path, Some(Admission::Admitted(Caller::BreakGlass))).await);
        assert_eq!(operator.0, StatusCode::OK, "{path}");
        for (name, admission) in [
            ("api key", api_key()),
            ("browser", browser()),
            ("managed browser", managed_browser()),
        ] {
            assert_eq!(
                stable(read(family, path, Some(admission)).await),
                operator,
                "{name} reads {path} as Python shows it"
            );
        }
    }

    // Python's visibility: no selector shows every project; the own selector narrows to that
    // project plus global memories; a short id resolves across projects.
    let ids = |body: &Value| -> Vec<String> {
        body["memories"]
            .as_array()
            .expect("a memory page")
            .iter()
            .map(|row| row["id"].as_str().expect("an id").to_owned())
            .collect()
    };
    let (_, all) = read(family, "/api/memories", Some(managed_browser())).await;
    assert_eq!(ids(&all), [FOREIGN_MEMORY, MEMORY]);
    let (_, own) = read(
        family,
        &format!("/api/memories?project_id={PROJECT}"),
        Some(managed_browser()),
    )
    .await;
    assert_eq!(ids(&own), [MEMORY]);
    let (status, short) = read(family, "/api/memories/f1c532a9", Some(managed_browser())).await;
    assert_eq!(
        (status, short["id"].clone()),
        (StatusCode::OK, json!(FOREIGN_MEMORY))
    );
}

/// Stats keeps Python's collection-wide `vector_count` for a managed browser.
#[tokio::test]
async fn managed_browser_stats_keep_the_vector_count() {
    let db = Arc::new(database(true).await);
    let (context, _transport) = super::writes::vector_projection_context(&db).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(&context)
        .await
        .expect("start the record fixture");
    let operator = read(
        family,
        "/api/memories/stats",
        Some(Admission::Admitted(Caller::BreakGlass)),
    )
    .await;
    assert_eq!(operator.0, StatusCode::OK);
    assert!(
        operator.1.get("vector_count").is_some(),
        "the fixture configures a vector store: {}",
        operator.1
    );
    assert_eq!(
        read(family, "/api/memories/stats", Some(managed_browser())).await,
        operator
    );
}
