#![cfg(unix)]

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use axum::{body::to_bytes, http::Method};
use gobby_core::{
    admission::{
        Admission, Caller, PeerClaimant, PendingSocketPeer, ProcessStart, SocketPeerProbe,
        VerifiedCredentialIssuer, VerifiedSocketPeer,
    },
    capability_signing_key::read_capability_signing_key,
    capability_token::{SESSION_TOKEN_KIND, classify_agent_token},
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    credentials::write_capability_signing_key,
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};

use super::*;

const HUB: &str = "75a00000-0000-4000-8000-000000000001";
const PROJECT: &str = "75a00000-0000-4000-8000-000000000002";
const SESSION: &str = "75a00000-0000-4000-8000-000000000003";
const USER: &str = "75a00000-0000-4000-8000-000000000004";
const THREAD: &str = "codex-thread-exchange-fixture";
const WORKER_PID: u32 = 21;
const WORKER_START: i64 = 100_250_000;

#[test]
fn bound_credential_subjects_round_trip_through_existing_verification() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let key = gobby_core::capability_signing_key::ensure_capability_signing_key(home.path())?;
    let run = Uuid::new_v4().to_string();
    let execution = Uuid::new_v4().to_string();
    for (subject, kind, run_id, execution_id) in [
        (
            SessionTokenSubject::Session {
                kind: SESSION_TOKEN_KIND,
            },
            Some(SESSION_TOKEN_KIND),
            None,
            None,
        ),
        (
            SessionTokenSubject::Run { agent_run_id: &run },
            None,
            Some(run.as_str()),
            None,
        ),
        (
            SessionTokenSubject::Managed {
                managed_execution_id: &execution,
            },
            None,
            None,
            Some(execution.as_str()),
        ),
    ] {
        let token = issue_bound_session_token(&key, (HUB, SESSION, PROJECT), subject, 30)?;
        let claims = classify_agent_token(&token, Some(&key), chrono::Utc::now().timestamp())
            .expect("credential verifies");
        assert_eq!(claims.exp - claims.iat, 30);
        assert_eq!(
            (
                claims.machine_id.as_str(),
                claims.session_id.as_str(),
                claims.project_id.as_str()
            ),
            (HUB, SESSION, PROJECT)
        );
        assert_eq!(
            (
                claims.kind.as_deref(),
                claims.agent_run_id.as_deref(),
                claims.managed_execution_id.as_deref()
            ),
            (kind, run_id, execution_id)
        );
    }
    Ok(())
}

struct FixturePeer(VerifiedSocketPeer);

impl SocketPeerProbe for FixturePeer {
    fn probe(&self) -> Option<VerifiedSocketPeer> {
        Some(self.0.clone())
    }
}

fn request(worker_start: Option<i64>) -> anyhow::Result<Request<Body>> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(CODEX_THREAD_CREDENTIAL_PATH)
        .header("content-type", "application/json")
        .body(Body::from(json!({"thread_id": THREAD}).to_string()))?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::ApiKey {
            user_id: USER.into(),
            machine_id: HUB.into(),
            key_id: "fixture-machine-key".into(),
        }));
    request
        .extensions_mut()
        .insert(VerifiedCredentialIssuer::MachineOwner {
            user_id: USER.into(),
        });
    if let Some(worker_start) = worker_start {
        request
            .extensions_mut()
            .insert(PendingSocketPeer::new(Arc::new(FixturePeer(
                VerifiedSocketPeer::new(
                    22,
                    ProcessStart::from_unix_micros(WORKER_START + 1),
                    Some(PeerClaimant::SharedHost {
                        parent_pid: WORKER_PID,
                        start: ProcessStart::from_unix_micros(worker_start),
                    }),
                ),
            ))));
    }
    Ok(request)
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1::text::uuid, 'thread-owner@example.invalid', 'Fixture', 'unused')", &[&USER])?;
    client.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
        &[&HUB, &USER],
    )?;
    client.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'thread-exchange-fixture')",
        &[&PROJECT],
    )?;
    client.execute("INSERT INTO sessions (id, machine_id, project_id, external_id, source, status, session_type) VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, 'codex', 'active', 'terminal')", &[&SESSION, &HUB, &PROJECT, &THREAD])?;
    client.execute("INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time) VALUES ($1, $2, 21, 100.25)", &[&HUB, &THREAD])?;
    Ok(database)
}

async fn assert_unbound(response: Response) -> anyhow::Result<()> {
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 4_096).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body,
        json!({"success": false, "error_code": "session_credential_unbound"})
    );
    Ok(())
}

#[test]
fn thread_exchange_returns_the_client_contract_only_for_the_verified_worker() -> anyhow::Result<()>
{
    let database = database()?;
    let home = tempfile::tempdir()?;
    write_capability_signing_key(home.path(), &[42; 32])?;
    let key = read_capability_signing_key(home.path())?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-codex-thread-exchange-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            assert_unbound(exchange(&pool, HUB, Some(&key), request(None)?).await).await?;
            assert_unbound(
                exchange(
                    &pool,
                    HUB,
                    Some(&key),
                    request(Some(WORKER_START + 2_000_000))?,
                )
                .await,
            )
            .await?;
            assert_unbound(exchange(&pool, HUB, None, request(Some(WORKER_START))?).await).await?;
            let mut selected = request(Some(WORKER_START))?;
            selected
                .headers_mut()
                .insert("x-gobby-session-id", SESSION.parse()?);
            assert_unbound(exchange(&pool, HUB, Some(&key), selected).await).await?;
            let mut delegated = request(Some(WORKER_START))?;
            delegated.headers_mut().insert(AGENT_RUN_HEADER, SESSION.parse()?);
            assert_unbound(exchange(&pool, HUB, Some(&key), delegated).await).await?;
            for payload in ["{", "[]", "{\"thread_id\":12}", "{\"thread_id\":\"\"}"] {
                let mut invalid = request(Some(WORKER_START))?;
                *invalid.body_mut() = Body::from(payload);
                assert_unbound(exchange(&pool, HUB, Some(&key), invalid).await).await?;
            }

            let mut valid = request(Some(WORKER_START))?;
            let padded = json!({"thread_id": THREAD, "padding": "x".repeat(17 * 1024)});
            *valid.body_mut() = Body::from(padded.to_string());
            let response = exchange(&pool, HUB, Some(&key), valid).await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "verified worker can exchange"
            );
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4_096).await?)?;
            assert_eq!(body["success"], true);
            assert_eq!(body["session_id"], SESSION);
            assert_eq!(body["project_id"], PROJECT);
            let token = body["token"].as_str().context("token missing")?;
            let claims = classify_agent_token(token, Some(&key), chrono::Utc::now().timestamp())
                .map_err(|_| anyhow::anyhow!("session credential failed verification"))?;
            assert_eq!(claims.kind.as_deref(), Some(SESSION_TOKEN_KIND));
            assert_eq!(claims.session_id, SESSION);
            assert_eq!(claims.project_id, PROJECT);
            assert_eq!(claims.machine_id, HUB);

            let client = pool.get().await?;
            client.execute("UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid", &[&SESSION]).await?;
            assert_unbound(exchange(&pool, HUB, Some(&key), request(Some(WORKER_START))?).await).await?;
            client.execute("UPDATE sessions SET status = 'active' WHERE id = $1::text::uuid", &[&SESSION]).await?;
            client.execute(
                "INSERT INTO session_startup_marks (machine_id, source, external_id, cli_pid, cli_create_time)
                 VALUES ($1, 'codex', $2, 31, 110.5)",
                &[&HUB, &THREAD],
            ).await?;
            assert_unbound(exchange(&pool, HUB, Some(&key), request(Some(WORKER_START))?).await).await?;
            Ok(())
        })
}

/// A pool over `database` for one exchange row.
fn pool_over(database: &RunDatabase) -> anyhow::Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-codex-thread-door-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// A body over the exchange's bound that records whether anything polled it.
fn watched_body(polled: &Arc<std::sync::atomic::AtomicBool>) -> Body {
    let polled = Arc::clone(polled);
    Body::from_stream(futures_util::stream::once(async move {
        polled.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok::<_, std::convert::Infallible>(bytes::Bytes::from(vec![
            b' ';
            crate::auth_family::body::AUTH_JSON_BODY_LIMIT
                + 1
        ]))
    }))
}

#[test]
fn the_door_returns_the_contract_for_the_verified_worker() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    write_capability_signing_key(home.path(), &[42; 32])?;
    let key = read_capability_signing_key(home.path())?;
    let pool = Arc::new(pool_over(&database)?);
    let port = ThreadCredentialDoor::new(pool, HUB.into(), home.path().to_path_buf()).port();
    runtime()?.block_on(async {
        assert_unbound(port.exchange(request(None)?).await).await?;
        let response = port.exchange(request(Some(WORKER_START))?).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the bound door mints for the verified worker"
        );
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4_096).await?)?;
        assert_eq!(body["success"], true);
        assert_eq!(body["session_id"], SESSION);
        assert_eq!(body["project_id"], PROJECT);
        let token = body["token"].as_str().context("token missing")?;
        let claims = classify_agent_token(token, Some(&key), chrono::Utc::now().timestamp())
            .map_err(|_| anyhow::anyhow!("session credential failed verification"))?;
        assert_eq!(claims.kind.as_deref(), Some(SESSION_TOKEN_KIND));
        assert_eq!(claims.session_id, SESSION);
        assert_eq!(claims.project_id, PROJECT);
        assert_eq!(claims.machine_id, HUB);
        Ok(())
    })
}

#[test]
fn an_oversized_body_is_refused_before_minting() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    write_capability_signing_key(home.path(), &[42; 32])?;
    let key = read_capability_signing_key(home.path())?;
    let pool = pool_over(&database)?;
    let limit = crate::auth_family::body::AUTH_JSON_BODY_LIMIT;
    runtime()?.block_on(async {
        let mut oversized = request(Some(WORKER_START))?;
        let padded = json!({"thread_id": THREAD, "padding": "x".repeat(limit)});
        *oversized.body_mut() = Body::from(padded.to_string());
        assert_unbound(exchange(&pool, HUB, Some(&key), oversized).await).await?;

        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut selected = request(Some(WORKER_START))?;
        selected
            .headers_mut()
            .insert("x-gobby-session-id", SESSION.parse()?);
        *selected.body_mut() = watched_body(&polled);
        assert_unbound(exchange(&pool, HUB, Some(&key), selected).await).await?;

        let unadmitted = Request::builder()
            .method(Method::POST)
            .uri(CODEX_THREAD_CREDENTIAL_PATH)
            .body(watched_body(&polled))?;
        assert_unbound(exchange(&pool, HUB, Some(&key), unadmitted).await).await?;

        let mut keyless = request(Some(WORKER_START))?;
        *keyless.body_mut() = watched_body(&polled);
        assert_unbound(exchange(&pool, HUB, None, keyless).await).await?;

        assert!(
            !polled.load(std::sync::atomic::Ordering::SeqCst),
            "header, admission and key refusals run before any body read"
        );
        Ok(())
    })
}
