//! Functional artifact contracts against the recorded Python answers.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, request::Parts};
use chrono::{DateTime, Utc};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_sessions::token_events::TokenEventClock;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Value, json};

mod support;
use support::{MACHINE, PROJECT, SESSION, USER, with_fixture, with_session};

const CORPUS: &str = include_str!("../../../tests/contracts/sessions_3b/cases/public.json");
const SUMMARY_ROUTE: &str = "/api/sessions/update_summary";
const INITIAL_TIME: &str = "2026-01-01T00:00:00+00:00";
const PATH: &str = "synthetic/summary.md";
const UNKNOWN_SESSION: &str = "58100000-0000-4000-9000-000000000010";
const FOREIGN_PROJECT: &str = "58100000-0000-4000-9000-000000000011";

#[derive(Clone)]
struct Host(Option<SessionServices>);

impl SessionsHost for Host {
    fn session_services(&self) -> Option<SessionServices> {
        self.0.clone()
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _parts: &Parts) -> bool {
        false
    }
}

#[derive(Default)]
struct SilentPublisher;

impl FramePublisher for SilentPublisher {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

fn services(pool: Arc<Pool>, publisher: Arc<dyn FramePublisher>) -> Host {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    Host(SessionServices::from_context(&context))
}

fn forced_router(host: Host) -> Router {
    let router: Router<Host> = SESSIONS.router();
    router.with_state(host)
}

async fn invoke<S>(mut service: S, request: Request<Body>) -> Result<(u16, Value)>
where
    S: axum::ServiceExt<Request<Body>, Response = Response<Body>, Error = Infallible>,
{
    let response = service.call(request).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn request(
    router: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
    clock: Option<TokenEventClock>,
    caller: Caller,
) -> Result<(u16, Value)> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(caller))
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))?;
    if let Some(clock) = clock {
        request.extensions_mut().insert(clock);
    }
    invoke(router.clone(), request).await
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: "synthetic-artifact-caller".into(),
    }
}

fn oracle() -> Result<Value> {
    Ok(serde_json::from_str(CORPUS)?)
}

fn answer(corpus: &Value, name: &str) -> (u16, Value) {
    let response = &corpus[name]["response"];
    let status = response["status"].as_u64().expect("recorded status");
    (
        u16::try_from(status).expect("HTTP status"),
        response["body"].clone(),
    )
}

fn token_answer(corpus: &Value, name: &str) -> (u16, Value) {
    let (status, mut body) = answer(corpus, name);
    body["session_id"] = json!(SESSION);
    for event in body["events"].as_array_mut().expect("recorded events") {
        event["session_id"] = json!(SESSION);
        event["project_id"] = json!(PROJECT);
    }
    (status, body)
}

async fn seed_events(pool: &Pool) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO token_events (
                id, session_id, project_id, message_id, source, origin, model,
                input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                event_at, created_at, api_calls
             ) OVERRIDING SYSTEM VALUE
             SELECT v.event_id, s.id, s.project_id, v.message_id, 'claude', 'transcript',
                'synthetic-model', 11, 3, 0, 0, v.at::timestamptz, v.at::timestamptz, v.calls
             FROM sessions s
             CROSS JOIN (VALUES
                (24, 'legacy-message', '2026-01-01T00:00:00Z', NULL::integer),
                (25, 'second', '2026-01-01T00:00:01Z', NULL::integer),
                (26, 'third', '2026-01-01T00:00:01Z', 2)
             ) AS v(event_id, message_id, at, calls)
             WHERE s.id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(())
}

async fn token_events(
    router: &Router,
    query: &str,
    clock: Option<TokenEventClock>,
) -> Result<(u16, Value)> {
    let path = format!("/api/sessions/{SESSION}/token-events{query}");
    request(router, Method::GET, &path, None, clock, api_key()).await
}

#[test]
fn token_event_listing_matches_python() -> Result<()> {
    let corpus = oracle()?;
    let cases = [
        ("token_events.since_valid", "?since=2026-01-01T00:00:01Z"),
        ("token_events.tied_order", "?limit=2"),
        ("token_events.api_calls", "?limit=3"),
        ("token_events.legacy_columns", "?since=2026-01-01T00:00:00Z"),
    ];
    let mut actual = Vec::new();
    with_session("active", async |pool| {
        seed_events(&pool).await?;
        let router = forced_router(services(Arc::new(pool), Arc::new(SilentPublisher)));
        for (_, query) in cases {
            actual.push(token_events(&router, query, None).await?);
        }
        Ok(())
    })?;
    let expected: Vec<_> = cases
        .iter()
        .map(|(name, _)| token_answer(&corpus, name))
        .collect();
    assert_eq!(actual, expected, "token event boundary, order and columns");
    Ok(())
}

#[test]
fn invalid_since_uses_python_ingestion_time() -> Result<()> {
    let corpus = oracle()?;
    let clock = TokenEventClock(
        DateTime::parse_from_rfc3339(
            corpus["token_events.since_malformed"]["fixture"]["clock"]
                .as_str()
                .expect("recorded frozen clock"),
        )?
        .with_timezone(&Utc),
    );
    let cases = [
        ("token_events.since_malformed", "?since=synthetic-invalid"),
        ("token_events.since_empty", "?since="),
        ("token_events.since_whitespace", "?since=%20%20"),
    ];
    let actual = with_fixture("active", async |pool, _| {
        seed_events(&pool).await?;
        let router = forced_router(services(Arc::new(pool), Arc::new(SilentPublisher)));
        let mut actual = Vec::new();
        for (_, query) in cases {
            actual.push(token_events(&router, query, Some(clock)).await?);
        }
        Ok(actual)
    })?;
    let expected: Vec<_> = cases
        .iter()
        .map(|(name, _)| token_answer(&corpus, name))
        .collect();
    assert_eq!(
        actual, expected,
        "malformed and whitespace use the inclusive frozen second; empty omits the filter"
    );
    Ok(())
}

async fn seed_summary(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE projects SET name = 'sessions_http_update_summary' WHERE id = $1",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET external_id = 'sessions_http_update_summary/subject',
             source = 'claude', seq_num = 1, chat_mode = 'plan',
             created_at = '2026-01-01T00:00:00Z', updated_at = '2026-01-01T00:00:00Z',
             last_activity = '2026-01-01T00:00:00Z' WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(())
}

async fn seed_provenance(pool: &Pool, corpus: &Value) -> Result<()> {
    let row = &corpus["update_summary.preserve_markdown_and_provenance"]["effects"][0]["before"];
    let markdown = row["summary_markdown"].as_str().expect("recorded markdown");
    let hash = row["summary_source_context_hash"]
        .as_str()
        .expect("recorded hash");
    let mode = row["summary_generation_mode"]
        .as_str()
        .expect("recorded mode");
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET summary_path = $2, summary_markdown = $3,
             summary_source_context_hash = $4, summary_generation_mode = $5,
             summary_generated_at = '2026-01-01T00:00:00Z' WHERE id = $1",
            &[&SESSION, &PATH, &markdown, &hash, &mode],
        )
        .await?;
    Ok(())
}

fn summary_answer(corpus: &Value, name: &str) -> (u16, Value) {
    let (status, mut body) = answer(corpus, name);
    if let Some(row) = body.get_mut("session") {
        row["id"] = json!(SESSION);
        row["project_id"] = json!(PROJECT);
        row["machine_id"] = json!(MACHINE);
    }
    (status, body)
}

fn mask_updated_at(answer: &mut (u16, Value), mask: &str) {
    // Only a real timestamp later than the seed may take the recording's marker.
    if let Some(row) = answer.1.get_mut("session")
        && let Some(value) = row["updated_at"].as_str()
        && let Ok(time) = DateTime::parse_from_rfc3339(value)
        && time > DateTime::parse_from_rfc3339(INITIAL_TIME).expect("seed timestamp")
    {
        row["updated_at"] = json!(mask);
    }
}

async fn update(router: &Router, body: Value) -> Result<(u16, Value)> {
    request(
        router,
        Method::POST,
        SUMMARY_ROUTE,
        Some(body),
        None,
        api_key(),
    )
    .await
}

async fn provenance(pool: &Pool) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT summary_path, summary_markdown, summary_source_context_hash,
                summary_generation_mode, summary_generated_at IS NOT NULL
         FROM sessions WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(json!({
        "summary_path": row.try_get::<_, Option<String>>(0)?,
        "summary_markdown": row.try_get::<_, Option<String>>(1)?,
        "summary_source_context_hash": row.try_get::<_, Option<String>>(2)?,
        "summary_generation_mode": row.try_get::<_, Option<String>>(3)?,
        "has_generated_at": row.try_get::<_, bool>(4)?,
    }))
}

#[test]
fn summary_path_update_matches_python() -> Result<()> {
    let corpus = oracle()?;
    let preserve = &corpus["update_summary.preserve_markdown_and_provenance"];
    let path = preserve["request"]["body"]["summary_path"]
        .as_str()
        .expect("recorded path");
    let (mut responses, before, after) = with_fixture("active", async |pool, _| {
        seed_summary(&pool).await?;
        let pool = Arc::new(pool);
        let router = forced_router(services(Arc::clone(&pool), Arc::new(SilentPublisher)));
        let no_service = forced_router(Host(None));
        let mut responses = vec![
            update(&router, json!({})).await?,
            update(
                &router,
                json!({"session_id": UNKNOWN_SESSION, "summary_path": PATH}),
            )
            .await?,
            update(
                &no_service,
                json!({"session_id": SESSION, "summary_path": PATH}),
            )
            .await?,
            update(
                &router,
                json!({"session_id": SESSION, "summary_path": PATH}),
            )
            .await?,
        ];
        seed_provenance(&pool, &corpus).await?;
        let before = provenance(&pool).await?;
        responses.push(
            update(
                &router,
                json!({"session_id": SESSION, "summary_path": path}),
            )
            .await?,
        );
        Ok((responses, before, provenance(&pool).await?))
    })?;
    let expected: Vec<_> = [
        "update_summary.missing_fields",
        "update_summary.unknown_session",
        "update_summary.no_service",
        "update_summary.success",
        "update_summary.preserve_markdown_and_provenance",
    ]
    .iter()
    .map(|name| summary_answer(&corpus, name))
    .collect();
    mask_updated_at(&mut responses[3], "@mask@");
    mask_updated_at(&mut responses[4], "<update_time>");
    assert_eq!(
        responses, expected,
        "summary route error and success answers"
    );
    assert_eq!(before, preserve["effects"][0]["before"]);
    assert_eq!(after, preserve["effects"][0]["after"]);
    Ok(())
}

struct RecordingPublisher {
    database_url: String,
    observed: Mutex<Vec<(Value, Option<String>)>>,
}

impl FramePublisher for RecordingPublisher {
    fn publish_frames(&self, _filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        // A second connection on a joined thread sees only committed rows when publication occurs.
        let committed = std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<Option<String>> {
                    let mut client = connect_readwrite_without_grant(&self.database_url)?;
                    let row = client.query_one(
                        "SELECT summary_path FROM sessions WHERE id = $1",
                        &[&SESSION],
                    )?;
                    Ok(row.try_get(0)?)
                })
                .join()
        })
        .map_err(|_| PublishRefused)?
        .map_err(|_| PublishRefused)?;
        let mut observed = self.observed.lock().map_err(|_| PublishRefused)?;
        for frame in frames {
            let event = serde_json::from_str(&frame).map_err(|_| PublishRefused)?;
            observed.push((event, committed.clone()));
        }
        Ok(())
    }
}

#[test]
fn summary_path_notifies_after_commit() -> Result<()> {
    let corpus = oracle()?;
    let record = &corpus["update_summary.notify_after_commit"];
    let path = record["request"]["body"]["summary_path"]
        .as_str()
        .expect("recorded path");
    let (statuses, mut observed, final_state) = with_fixture("active", async |pool, url| {
        seed_summary(&pool).await?;
        seed_provenance(&pool, &corpus).await?;
        let recorder = Arc::new(RecordingPublisher {
            database_url: url.into(),
            observed: Mutex::new(Vec::new()),
        });
        let pool = Arc::new(pool);
        let router = forced_router(services(Arc::clone(&pool), recorder.clone()));
        let mut statuses = [
            update(
                &router,
                json!({"session_id": SESSION, "summary_path": path}),
            )
            .await?
            .0,
            update(
                &router,
                json!({"session_id": UNKNOWN_SESSION, "summary_path": path}),
            )
            .await?
            .0,
            0,
        ];
        // The fixture pool has two connections. Hold the row lock on one and
        // give the other a bounded lock timeout; no schema ownership is needed.
        let mut locker = pool.get().await?;
        let lock = locker.transaction().await?;
        lock.query_one(
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&SESSION],
        )
        .await?;
        let writer = pool.get().await?;
        writer.batch_execute("SET lock_timeout = '100ms'").await?;
        drop(writer);
        let refused = update(
            &router,
            json!({"session_id": SESSION, "summary_path": "synthetic/rollback.md"}),
        )
        .await;
        lock.rollback().await?;
        drop(locker);
        statuses[2] = refused?.0;
        let observed = recorder.observed.lock().expect("test recorder").clone();
        Ok((statuses, observed, provenance(&pool).await?))
    })?;
    let mut event = record["effects"][0]["notification"].clone();
    event["session_id"] = json!(SESSION);
    event["project_id"] = json!(PROJECT);
    for (event, _) in &mut observed {
        if let Some(timestamp) = event["timestamp"].as_str()
            && DateTime::parse_from_rfc3339(timestamp).is_ok()
        {
            event["timestamp"] = json!("<event_time>");
        }
    }
    assert_eq!(
        observed,
        vec![(event, Some(path.into()))],
        "exactly one notification observes the committed path"
    );
    assert_eq!(
        statuses,
        [200, 404, 500],
        "missing row and rolled-back write refuse"
    );
    assert_eq!(final_state, record["effects"][0]["committed"]);
    Ok(())
}

/// Declared divergence, held in this lane until activation (D84; ruling d7ea56dd): the
/// waiver id and decision anchor are assigned in the activation commit.
struct DeclaredDivergence {
    case: &'static str,
    python_status: u64,
    candidate: &'static str,
}

const CONFINED_TOKEN_EVENTS: DeclaredDivergence = DeclaredDivergence {
    case: "token_events.confined_foreign_project",
    python_status: 200,
    candidate: "candidate_response",
};

#[test]
fn token_events_confined_cross_project_returns_not_found() -> Result<()> {
    // The native S3 answer differs from Python's: see CONFINED_TOKEN_EVENTS.
    let corpus = oracle()?;
    let case = &corpus[CONFINED_TOKEN_EVENTS.case];
    assert_eq!(
        case["response"]["status"].as_u64(),
        Some(CONFINED_TOKEN_EVENTS.python_status),
        "the recorded Python answer the divergence declares"
    );
    let candidate = &case[CONFINED_TOKEN_EVENTS.candidate];
    let refused = (
        u16::try_from(candidate["status"].as_u64().expect("candidate status"))?,
        candidate["body"].clone(),
    );
    let foreign = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: FOREIGN_PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let path = format!("/api/sessions/{SESSION}/token-events");
    let (confined, admitted) = with_fixture("active", async |pool, _| {
        seed_events(&pool).await?;
        let pool = Arc::new(pool);
        let router = forced_router(services(Arc::clone(&pool), Arc::new(SilentPublisher)));
        // Event-read probe. The fixture pool has two connections: one holds
        // token_events exclusively, and the other, the only one left for the route,
        // waits at most 100 ms for it, so an event read fails instead of answering.
        let mut locker = pool.get().await?;
        let lock = locker.transaction().await?;
        lock.batch_execute("LOCK TABLE token_events IN ACCESS EXCLUSIVE MODE")
            .await?;
        let reader = pool.get().await?;
        reader.batch_execute("SET lock_timeout = '100ms'").await?;
        drop(reader);
        let confined = request(&router, Method::GET, &path, None, None, foreign).await;
        let admitted = request(&router, Method::GET, &path, None, None, api_key()).await;
        lock.rollback().await?;
        drop(locker);
        Ok((confined?, admitted?))
    })?;
    assert_eq!(
        confined, refused,
        "a confined caller from another project gets 404 before any event read"
    );
    assert!(
        admitted.0 >= 500,
        "probe control: an admitted caller's event read meets the held lock, got {admitted:?}"
    );
    Ok(())
}

/// A session that leaves the confined caller's project after the scope check and before
/// the event read reads as missing. The event read waits on a held table lock, and the
/// transaction that holds it moves the session.
#[test]
fn token_events_confined_answer_follows_a_project_move() -> Result<()> {
    let corpus = oracle()?;
    let declared = &corpus[CONFINED_TOKEN_EVENTS.case][CONFINED_TOKEN_EVENTS.candidate];
    let missing = (
        u16::try_from(declared["status"].as_u64().expect("candidate status"))?,
        declared["body"].clone(),
    );
    let own = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let path = format!("/api/sessions/{SESSION}/token-events");
    let answer = with_fixture("active", async |pool, _| {
        seed_events(&pool).await?;
        let pool = Arc::new(pool);
        let router = forced_router(services(Arc::clone(&pool), Arc::new(SilentPublisher)));
        let mut mover = pool.get().await?;
        let lock = mover.transaction().await?;
        lock.batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{FOREIGN_PROJECT}', 'synthetic-foreign');
             LOCK TABLE token_events IN ACCESS EXCLUSIVE MODE"
        ))
        .await?;
        let move_session = async {
            while !lock
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                     WHERE relation = 'token_events'::regclass AND NOT granted)",
                    &[],
                )
                .await?
                .get::<_, bool>(0)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            lock.batch_execute(&format!(
                "UPDATE sessions SET project_id = '{FOREIGN_PROJECT}' WHERE id = '{SESSION}'"
            ))
            .await?;
            lock.commit().await?;
            anyhow::Ok(())
        };
        let read = request(&router, Method::GET, &path, None, None, own);
        let (answer, moved) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(read, move_session)
        })
        .await?;
        moved?;
        answer
    })?;
    assert_eq!(
        answer, missing,
        "events of a session that left the caller's project are not served"
    );
    Ok(())
}

/// A session in the confined caller's project is found and empty when it has no events or
/// none at or after `since`. The 404 for a missing or moved session must not swallow it.
#[test]
fn token_events_confined_own_session_without_events_is_empty() -> Result<()> {
    let own = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let path = format!("/api/sessions/{SESSION}/token-events");
    let later = format!("{path}?since=2026-01-02T00:00:00Z");
    let answers = with_session("active", async |pool| {
        let pool = Arc::new(pool);
        let router = forced_router(services(Arc::clone(&pool), Arc::new(SilentPublisher)));
        let none = request(&router, Method::GET, &path, None, None, own.clone()).await?;
        seed_events(&pool).await?;
        let filtered = request(&router, Method::GET, &later, None, None, own).await?;
        Ok([none, filtered])
    })?;
    let empty = (
        200,
        json!({ "session_id": SESSION.to_string(), "count": 0, "events": [] }),
    );
    assert_eq!(answers, [empty.clone(), empty]);
    Ok(())
}
