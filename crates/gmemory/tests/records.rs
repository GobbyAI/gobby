//! HTTP record contract probes against a private, migrated PostgreSQL database.

#[path = "admission.rs"]
mod admission;
#[path = "backup.rs"]
mod backup;
#[path = "graph_reads.rs"]
mod graph_reads;
#[path = "mark_due.rs"]
mod mark_due;
#[path = "mcp_descriptors.rs"]
mod mcp_descriptors;
#[path = "mcp_memory.rs"]
mod mcp_memory;
#[path = "mcp_reads.rs"]
mod mcp_reads;
#[path = "mcp_review.rs"]
mod mcp_review;
#[path = "mcp_review_closure.rs"]
mod mcp_review_closure;
#[path = "mcp_surface.rs"]
mod mcp_surface;
#[path = "mcp_writes.rs"]
mod mcp_writes;
#[path = "search.rs"]
mod search;
#[path = "search_graph_transport.rs"]
mod search_graph_transport;
#[path = "session_reads.rs"]
mod session_reads;
#[path = "writes.rs"]
mod writes;

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gobby_core::{
    admission::{Admission, Caller},
    bootstrap::RouteBackend,
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{MEMORY as REGISTERED_MEMORY, MemoryFamily};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const CORPUS_LIST: &str = include_str!("../../../tests/contracts/v3/memory_list_ok.json");
const CORPUS_STATS: &str = include_str!("../../../tests/contracts/v3/memory_stats_ok.json");
const CORPUS_GET: &str = include_str!("../../../tests/contracts/v3/memory_get_ok.json");
const CORPUS_ABSENT: &str = include_str!("../../../tests/contracts/v3/memory_get_absent.json");
const SEED: &str = include_str!("../../../tests/contracts/v3/seeds/memory_get_ok.sql");
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const MEMORY: &str = "a1c532a9-91d3-55d0-8bd2-534f4e767e42";
const HIDDEN: &str = "e4c532a9-91d3-55d0-8bd2-534f4e767e42";

struct RefusingPublisher;

impl FramePublisher for RefusingPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

fn pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("build lazy test pool")
        .with_fence(WriteFence::new("memory-record-fixture", 1)),
    )
}

fn context(pool: Arc<Pool>) -> FamilyContext {
    context_with_config(pool, ConfigEpoch::unpublished())
}

fn context_with_config(pool: Arc<Pool>, epoch: ConfigEpoch) -> FamilyContext {
    context_with_extensions(pool, epoch, Extensions::new())
}

fn context_with_extensions(
    pool: Arc<Pool>,
    epoch: ConfigEpoch,
    extensions: Extensions,
) -> FamilyContext {
    context_at_home(pool, epoch, extensions, PathBuf::new())
}

fn context_at_home(
    pool: Arc<Pool>,
    epoch: ConfigEpoch,
    mut extensions: Extensions,
    home: PathBuf,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(epoch);
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(RefusingPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home,
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

async fn database(seed: bool) -> RunDatabase {
    tokio::task::spawn_blocking(move || {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated test database");
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private test database");
        connection.batch_execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('memory-record-fixture', 1, 'fixture')"
        ).expect("seed the current deployment");
        if seed {
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'memory test')",
                    &[&PROJECT],
                )
                .expect("seed memory project");
            connection.batch_execute(SEED).expect("seed corpus memory");
        }
        db
    })
    .await
    .expect("database fixture task")
}

async fn execute(db: &RunDatabase, sql: String) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(&url).expect("open private test database");
        connection.batch_execute(&sql).expect("seed test rows");
    })
    .await
    .expect("seed task");
}

fn request(path: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(Body::empty())
        .expect("valid test request")
}

async fn get(family: &dyn RouteFamily<()>, path: &str) -> (StatusCode, Value) {
    let response = family.router().oneshot(request(path)).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, serde_json::from_slice(&bytes).unwrap())
}

async fn assert_corpus(family: &dyn RouteFamily<()>, source: &str) {
    let fixture: Value = serde_json::from_str(source).unwrap();
    let path = fixture["request"]["path"].as_str().unwrap();
    assert_eq!(
        get(family, path).await,
        (
            StatusCode::from_u16(fixture["response"]["status"].as_u64().unwrap() as u16).unwrap(),
            fixture["response"]["body"].clone(),
        ),
        "{path}",
    );
}

#[tokio::test]
async fn list_matches_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    execute(
        &db,
        format!("UPDATE memories SET deleted_at = now() WHERE id = '{MEMORY}'"),
    )
    .await;
    assert_corpus(family, CORPUS_LIST).await;
    let (status, page) = get(
        family,
        &format!("/api/memories?visibility=all&project_id={PROJECT}&limit=0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page, json!({"memories": [], "total_memories": 1}));
}

#[tokio::test]
async fn list_filters_all_any_and_excluded_tags() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    let other = "00000000-0000-0000-0000-0000000000aa";
    execute(
        &db,
        format!(
            r#"UPDATE memories SET tags = '["alpha","beta"]' WHERE id = '{MEMORY}';
               INSERT INTO projects (id, name) VALUES ('{other}', 'other tags project');
               INSERT INTO memories (id, project_id, memory_type, content, tags, updated_at)
               VALUES
                 ('00000000-0000-4000-8000-000000000001', '{PROJECT}', 'fact', 'Only alpha', '["alpha"]', '2026-02-01'),
                 ('00000000-0000-4000-8000-000000000002', '{PROJECT}', 'fact', 'Only beta', '["beta"]', '2026-02-02'),
                 ('00000000-0000-4000-8000-000000000003', '{PROJECT}', 'fact', 'Blocked', '["alpha","beta","blocked"]', '2026-02-03'),
                 ('00000000-0000-4000-8000-000000000004', '{other}', 'fact', 'Other project', '["alpha","beta"]', '2026-02-04');"#
        ),
    )
    .await;
    let seed = "Corpus memory for the get ok case.";
    let cases: [(&str, i64, &[&str]); 4] = [
        ("tags_all=alpha%2C%20beta&limit=1&offset=1", 2, &[seed]),
        (
            "tags_any=beta%2Cmissing",
            3,
            &["Blocked", "Only beta", seed],
        ),
        ("tags_none=blocked", 3, &["Only beta", "Only alpha", seed]),
        ("tags_all=alpha&tags_any=beta&tags_none=blocked", 1, &[seed]),
    ];
    let mut mismatches = Vec::new();
    for (query, total, expected) in cases {
        let (status, reply) = get(
            family,
            &format!("/api/memories?project_id={PROJECT}&{query}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "tag query {query}");
        let contents: Vec<_> = reply["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["content"].as_str().unwrap())
            .collect();
        if reply["total_memories"] != total || contents != expected {
            mismatches.push(format!(
                "{query}: total {}, rows {contents:?}",
                reply["total_memories"]
            ));
        }
    }
    assert!(mismatches.is_empty(), "tag filters: {mismatches:?}");
}

#[tokio::test]
async fn get_matches_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    assert_corpus(family, CORPUS_GET).await;
    assert_corpus(family, CORPUS_ABSENT).await;
    let other_project = "00000000-0000-4000-8000-0000000000aa";
    assert_eq!(
        get(
            family,
            &format!("/api/memories/{MEMORY}?project_id={other_project}")
        )
        .await,
        (StatusCode::NOT_FOUND, json!({"detail": "Memory not found"}))
    );
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, memory_type, content, source_type) \
             VALUES ('{HIDDEN}', '{PROJECT}', 'fact', 'hidden', 'user'); \
             UPDATE memories SET deleted_at = now() WHERE id = '{HIDDEN}'"
        ),
    )
    .await;
    assert_eq!(
        get(family, &format!("/api/memories/{HIDDEN}")).await,
        (StatusCode::NOT_FOUND, json!({"detail": "Memory not found"}))
    );
    assert_eq!(
        get(family, "/api/memories/a1c532a9").await,
        get(family, &format!("/api/memories/{MEMORY}")).await,
    );
}

#[tokio::test]
async fn get_preserves_postgres_uuid_input_forms() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    let canonical = get(family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(canonical.0, StatusCode::OK);
    let mut mismatches = Vec::new();
    for reference in [
        "a1c5-32a9-91d3-55d0-8bd2-534f-4e76-7e42",
        "%7BA1C532A9-91D355D0-8BD2-534F4E767E42%7D",
        "a1c532a991d355d08bd2534f4e767e42",
    ] {
        let actual = get(family, &format!("/api/memories/{reference}")).await;
        if actual != canonical {
            mismatches.push((reference, actual.0));
        }
    }
    assert!(
        mismatches.is_empty(),
        "alternate UUID lookups: {mismatches:?}"
    );
}

#[tokio::test]
async fn get_prefix_distinguishes_absence_and_ambiguity() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    let other = "00000000-0000-0000-0000-0000000000aa";
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{other}', 'other prefix project');
             INSERT INTO memories (id, project_id, memory_type, content, deleted_at)
             VALUES
               ('a1c532a9-aaaa-4000-8000-000000000001', '{other}', 'fact', 'Foreign collision', NULL),
               ('a1c532a9-bbbb-4000-8000-000000000002', '{PROJECT}', 'fact', 'Deleted collision', now());"
        ),
    )
    .await;
    let scoped = format!("/api/memories/a1c532a9?project_id={PROJECT}");
    let visible = get(family, &scoped).await;
    let missing = get(
        family,
        &format!("/api/memories/a1c532a9-aaaa?project_id={PROJECT}"),
    )
    .await;
    let deleted = get(
        family,
        &format!("/api/memories/a1c532a9-bbbb?project_id={PROJECT}"),
    )
    .await;
    let collisions = [
        "a1c532a9-cccc-4000-8000-000000000003",
        "a1c532a9-cccc-4000-8000-000000000004",
        "a1c532a9-cccc-4000-8000-000000000005",
        "a1c532a9-cccc-4000-8000-000000000006",
        "a1c532a9-cccc-4000-8000-000000000007",
    ];
    for id in collisions {
        execute(
            &db,
            format!(
                "INSERT INTO memories (id, project_id, memory_type, content)
                 VALUES ('{id}', '{PROJECT}', 'fact', 'Visible collision')"
            ),
        )
        .await;
        let (status, body) = get(family, &format!("/api/memories/{id}?project_id={PROJECT}")).await;
        assert_eq!((status, &body["id"]), (StatusCode::OK, &json!(id)));
    }
    let ambiguous = get(family, &scoped).await;
    assert_eq!(
        (
            visible.0,
            visible.1["id"].clone(),
            missing,
            deleted,
            ambiguous
        ),
        (
            StatusCode::OK,
            json!(MEMORY),
            (StatusCode::NOT_FOUND, json!({"detail": "Memory not found"})),
            (StatusCode::NOT_FOUND, json!({"detail": "Memory not found"})),
            (
                StatusCode::CONFLICT,
                json!({
                    "detail": "Memory reference is ambiguous",
                    "candidates": [MEMORY, collisions[0], collisions[1], collisions[2], collisions[3]],
                })
            ),
        ),
    );
}

#[tokio::test]
async fn stats_matches_python() {
    let db = database(false).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    let fixture: Value = serde_json::from_str(CORPUS_STATS).unwrap();
    assert_eq!(
        get(family, "/api/memories/stats").await,
        (StatusCode::OK, fixture["response"]["body"].clone())
    );
}

#[tokio::test]
async fn family_shell_and_placement() {
    let db = database(false).await;
    let pool = pool(db.url());
    let node = MemoryFamily::record_fixture();
    let node: &dyn RouteFamily<()> = &node;
    node.start(&FamilyContext::unconfigured()).await.unwrap();
    let (parts, _) = request("/api/memories").into_parts();
    assert_eq!(node.default_backend(), RouteBackend::Native);
    assert!(!node.claims(&parts));

    let registered: &dyn RouteFamily<()> = &REGISTERED_MEMORY;
    assert_eq!(registered.default_backend(), RouteBackend::Native);
    let response = registered
        .router()
        .oneshot(request("/api/memories"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let hub = MemoryFamily::record_fixture();
    let hub: &dyn RouteFamily<()> = &hub;
    hub.start(&context(Arc::clone(&pool))).await.unwrap();
    assert_eq!(hub.default_backend(), RouteBackend::Native);
    assert_eq!(
        pool.status().size,
        0,
        "assembly opened a database connection"
    );
    assert!(
        hub.claims(&parts),
        "explicit native hub requests can be routed"
    );
    assert_corpus(hub, CORPUS_LIST).await;
}

#[tokio::test]
async fn unbound_search_claims_nothing_without_active_credential_source() {
    let db = database(false).await;
    let ctx = context_with_config(
        pool(db.url()),
        ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([
                ("databases.falkordb.host".to_owned(), json!("127.0.0.1")),
                (
                    "databases.falkordb.password".to_owned(),
                    json!("$secret:fixture-memory-graph"),
                ),
            ])),
        },
    );
    let (parts, body) = request("/api/memories/search?q=fixture").into_parts();
    let fixture = MemoryFamily::record_fixture();
    let fixture: &dyn RouteFamily<()> = &fixture;
    fixture.start(&ctx).await.unwrap();
    assert!(
        fixture.claims(&parts),
        "the fixture accepts this search request"
    );

    let production: &dyn RouteFamily<()> = &REGISTERED_MEMORY;
    production.start(&ctx).await.unwrap();
    assert_eq!(production.default_backend(), RouteBackend::Native);
    assert!(!production.claims(&parts));
    let response = production
        .router()
        .oneshot(Request::from_parts(parts, body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unexpected_read_errors_are_safe_and_waived() {
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(&context(pool("postgresql://127.0.0.1:1/unreachable")))
        .await
        .unwrap();
    assert_eq!(
        get(family, "/api/memories").await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Internal server error"}),
        )
    );
}
