use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode};
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::attention_family::{AttentionFamily, normalize_roster_comparison};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, ObjectScope, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{Credential, Gate, PathMatch, RouteFamily};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::NoTls;
use uuid::Uuid;

const ROSTER: &str = "/api/attention/roster";
const PROJECT: Uuid = Uuid::from_u128(101);
const FOREIGN_PROJECT: Uuid = Uuid::from_u128(102);
const SESSION: Uuid = Uuid::from_u128(201);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(202);
const TERMINAL_ONLY_SESSION: Uuid = Uuid::from_u128(203);
const USER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);

fn route(family: &AttentionFamily) -> &dyn RouteFamily<()> {
    family
}

fn request(method: Method, path: &str, admission: Option<Admission>) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-gobby-project-id", FOREIGN_PROJECT.to_string())
        .body(Body::empty())
        .unwrap();
    if let Some(admission) = admission {
        request.extensions_mut().insert(admission);
    }
    request
}

async fn send(family: &AttentionFamily, request: Request<Body>) -> Response<Body> {
    route(family)
        .serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 8080)), request)
        .await
        .expect_err("roster claim should answer")
}

async fn body(response: Response<Body>) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 64 * 1024).await?,
    )?)
}

fn operator() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: Uuid::from_u128(3).to_string(),
    })
}

#[test]
fn family_claims_roster_and_updates_but_defaults_to_proxy() {
    let family = AttentionFamily::new(None);
    let route = route(&family);
    assert_eq!(route.name(), "attention");
    assert_eq!(route.default_backend(), RouteBackend::Proxy);
    assert_eq!(route.prefixes(), &["/api/attention"]);
    assert_eq!(route.route_claims().len(), 4);
    let claim = &route.route_claims()[0];
    assert_eq!(claim.path, PathMatch::Exact(ROSTER));
    assert_eq!(claim.method, Some(Method::GET));
    assert_eq!(claim.credential, Credential::AfterAuthenticate);
    assert_eq!(claim.gate, Gate::AfterRefusal);
    for (method, path, claimed) in [
        (Method::GET, ROSTER, true),
        (Method::POST, ROSTER, false),
        (Method::GET, "/api/attention/roster-extra", false),
        (Method::GET, "/api/attention/session:x/seen", false),
        (Method::POST, "/api/attention/session:x/metadata", true),
        (Method::POST, "/api/attention/session:x/seen", true),
        (Method::POST, "/api/attention/run:x/respond", true),
        (Method::POST, "/api/attention/session:x/respond/more", false),
    ] {
        let (parts, _) = request(method, path, None).into_parts();
        assert_eq!(route.claims(&parts), claimed, "{path}");
    }
}

#[test]
fn confined_browser_scope_covers_only_the_roster_read() {
    let family = AttentionFamily::new(None);
    let scope = route(&family)
        .browser_scope()
        .expect("roster browser scope");
    assert_eq!(
        scope.object_scope(&Method::GET, ROSTER),
        Some(ObjectScope::ProjectSelector)
    );
    assert_eq!(scope.object_scope(&Method::POST, ROSTER), None);
    assert_eq!(
        scope.object_scope(&Method::GET, "/api/attention/extra"),
        None
    );
}

#[tokio::test]
async fn request_without_verified_admission_fails_closed() {
    let response = send(
        &AttentionFamily::new(None),
        request(Method::GET, ROSTER, None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body(response).await.unwrap()["code"],
        "admission_unavailable"
    );
}

#[tokio::test]
async fn preserves_front_door_refusal() {
    let denied = Admission::Rejected(Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("session_invalid"),
    ));
    let response = send(
        &AttentionFamily::new(None),
        request(Method::GET, ROSTER, Some(denied)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body(response).await.unwrap()["code"], "session_invalid");
}

#[tokio::test]
async fn agent_bearer_cannot_read_machine_roster() {
    let caller = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: SESSION.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: MACHINE.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    let response = send(
        &AttentionFamily::new(None),
        request(Method::GET, ROSTER, Some(Admission::Admitted(caller))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body(response).await.unwrap()["code"], "route_not_permitted");
}

#[tokio::test]
async fn admitted_caller_gets_attention_unavailable_when_store_is_absent() {
    let response = send(
        &AttentionFamily::new(None),
        request(Method::GET, ROSTER, Some(operator())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body(response).await.unwrap()["detail"]["code"],
        "attention_unavailable"
    );
}

#[tokio::test]
async fn operator_roster_returns_current_entries_and_claimed_task() -> Result<()> {
    let (family, _db) = seeded_family().await?;
    let response = send(&family, request(Method::GET, ROSTER, Some(operator()))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let roster = body(response).await?;
    assert!(
        roster["epoch"]
            .as_str()
            .and_then(|epoch| Uuid::parse_str(epoch).ok())
            .is_some()
    );
    assert_eq!(roster["seq"], 0);
    let entries = roster["entries"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        2,
        "omit the unclaimed session whose terminal cannot be projected"
    );
    assert_eq!(entries[0]["entry_id"], format!("session:{SESSION}"));
    assert_eq!(entries[0]["status_line"], "ready for review");
    assert_eq!(entries[0]["task"]["title"], "owned claim");
    assert_eq!(entries[0]["task"]["claim_holder"], true);
    assert_eq!(entries[0]["attention"], Value::Null);
    assert_eq!(entries[0]["terminal"], Value::Null);
    assert_eq!(entries[1]["entry_id"], format!("session:{FOREIGN_SESSION}"));
    Ok(())
}

#[tokio::test]
async fn operator_roster_groups_blocked_reasons_from_the_full_snapshot() -> Result<()> {
    let (family, db) = seeded_family().await?;
    seed_blocked_snapshot(&db).await?;
    let response = send(&family, request(Method::GET, ROSTER, Some(operator()))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let roster = body(response).await?;
    let entries = roster["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["entry_id"], format!("session:{SESSION}"));
    assert_eq!(entries[0]["attention"]["reason"], "Review");
    assert_eq!(entries[1]["entry_id"], format!("session:{FOREIGN_SESSION}"));
    assert_eq!(entries[1]["provider_error"]["message"], "Provider error");
    assert_eq!(
        roster["blocked_reasons_by_session"],
        json!({
            (SESSION.to_string()): ["  ", "Approval", "Review"],
            (TERMINAL_ONLY_SESSION.to_string()): ["Attention required"],
        })
    );
    Ok(())
}

#[tokio::test]
async fn non_api_key_rosters_omit_the_blocked_summary() -> Result<()> {
    let (family, db) = seeded_family().await?;
    seed_blocked_snapshot(&db).await?;
    for caller in [
        Caller::Browser {
            user_id: USER.to_string(),
        },
        Caller::BrowserConfined(Confinement {
            user_id: USER.to_string(),
            project_id: PROJECT.to_string(),
            session_id: Some(SESSION.to_string()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        Caller::BreakGlass,
    ] {
        let response = send(
            &family,
            request(Method::GET, ROSTER, Some(Admission::Admitted(caller))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let roster = body(response).await?;
        assert_eq!(roster["entries"][0]["attention"]["reason"], "Review");
        assert!(roster.get("blocked_reasons_by_session").is_none());
    }
    Ok(())
}

#[test]
fn legacy_roster_comparison_ignores_the_native_blocked_summary() {
    let mut legacy =
        json!({"epoch": "old", "seq": 1, "entries": [{"entry_id": "session:fixture"}]});
    let mut native = legacy.clone();
    native["blocked_reasons_by_session"] = json!({"fixture": ["Review"]});
    normalize_roster_comparison(&mut legacy);
    normalize_roster_comparison(&mut native);
    assert_eq!(native, legacy);

    native["entries"][0]["entry_id"] = json!("session:other");
    normalize_roster_comparison(&mut native);
    assert_ne!(native, legacy, "entry changes must still be compared");
}

#[tokio::test]
async fn confined_browser_uses_verified_project_over_request_headers() -> Result<()> {
    let (family, _db) = seeded_family().await?;
    let caller = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: Some(SESSION.to_string()),
        run_id: None,
        expires_at: i64::MAX,
    });
    let response = send(
        &family,
        request(Method::GET, ROSTER, Some(Admission::Admitted(caller))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let roster = body(response).await?;
    let entries = roster["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["project_id"], json!(PROJECT));
    assert_eq!(entries[0]["entry_id"], format!("session:{SESSION}"));
    Ok(())
}

async fn seeded_family() -> Result<(AttentionFamily, RunDatabase)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('{USER}', 'roster@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
            ('{MACHINE}', 'roster-test', '{USER}');
         INSERT INTO projects (id, name) VALUES
            ('{PROJECT}', 'own'), ('{FOREIGN_PROJECT}', 'foreign');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, status_line) VALUES
            ('{SESSION}', 'own', '{MACHINE}', 'codex', '{PROJECT}', 'idle', 'ready for review'),
            ('{FOREIGN_SESSION}', 'foreign', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'idle', NULL),
            ('{TERMINAL_ONLY_SESSION}', 'terminal-only', '{MACHINE}', 'codex', '{PROJECT}', 'idle', NULL);
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id) VALUES
            ('{terminal}', 'native', 'gobby', 'pending', 'fixture-terminal', '{MACHINE}', '{PROJECT}', '{TERMINAL_ONLY_SESSION}');
         INSERT INTO tasks (id, project_id, title, claimed_by_session_id) VALUES
            ('{own_task}', '{PROJECT}', 'owned claim', '{SESSION}'),
            ('{foreign_task}', '{FOREIGN_PROJECT}', 'foreign claim', '{FOREIGN_SESSION}');",
        own_task = Uuid::from_u128(301),
        foreign_task = Uuid::from_u128(302),
        terminal = Uuid::from_u128(401),
    )).await?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-attention-family-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let store = AttentionStore::new(
        pool,
        || (Utc::now(), Instant::now()),
        |_| Box::pin(async {}),
    );
    Ok((AttentionFamily::new(Some(Arc::new(store))), database))
}

async fn seed_blocked_snapshot(db: &RunDatabase) -> Result<()> {
    let (client, connection) = tokio_postgres::connect(db.url(), NoTls).await?;
    tokio::spawn(connection);
    client.batch_execute(&format!(
        r#"INSERT INTO attention_states
            (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, since, payload)
         VALUES
            ('session:{SESSION}', NULL, '{SESSION}', 'fixture-session', 'blocked', 'Review', 'actionable', 'review', now(), '{{}}'),
            ('run:{run}', '{run}', '{SESSION}', 'fixture-run', 'blocked', 'Approval', 'actionable', 'approval', now(), '{{}}'),
            ('run:{duplicate}', '{duplicate}', '{SESSION}', 'fixture-duplicate', 'blocked', 'Review', 'actionable', 'review-copy', now(), '{{}}'),
            ('run:{whitespace}', '{whitespace}', '{SESSION}', 'fixture-whitespace', 'blocked', '  ', 'actionable', 'space', now(), '{{}}'),
            ('session:{TERMINAL_ONLY_SESSION}', NULL, '{TERMINAL_ONLY_SESSION}', 'fixture-hidden', 'blocked', '', 'actionable', 'default', now(), '{{}}'),
            ('run:{unassociated}', '{unassociated}', NULL, 'fixture-unassociated', 'blocked', 'Unassociated', 'actionable', 'no-session', now(), '{{}}'),
            ('session:{FOREIGN_SESSION}', NULL, '{FOREIGN_SESSION}', 'fixture-provider', NULL, 'Provider error', NULL, NULL, NULL,
                '{{"turn_lifecycle": {{"provider_error": {{"error_type": "provider_error", "message": "Provider error",
                    "attempts": 1, "retryable": false, "generation": 1}}}}}}');"#,
        run = Uuid::from_u128(501),
        duplicate = Uuid::from_u128(502),
        whitespace = Uuid::from_u128(503),
        unassociated = Uuid::from_u128(504),
    )).await?;
    Ok(())
}
