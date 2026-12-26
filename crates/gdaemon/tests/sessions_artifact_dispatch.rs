//! The shared front door in front of the session artifact routes, with synthetic rows
//! in an isolated hub database.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use hyper::Request;
use serde_json::{Value, json};

use super::fixture_database::migrated_database;

const CORPUS: &str = include_str!("../../../tests/contracts/sessions_3b/cases/public.json");
pub(super) const API_KEY: &str = "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";
pub(super) const USER: &str = "85000000-0000-4000-8000-000000000001";
pub(super) const MACHINE: &str = "85000000-0000-4000-8000-000000000002";
pub(super) const PROJECT: &str = "85000000-0000-4000-8000-000000000003";
pub(super) const SESSION: &str = "85000000-0000-4000-8000-000000000004";
const RUN: &str = "85000000-0000-4000-8000-000000000005";
const KEY_ID: &str = "85000000-0000-4000-8000-000000000006";
pub(super) const PEER: &str = "127.0.0.1:4000";
const SUMMARY_PATH: &str = "synthetic/summary.md";
const FOREIGN_PROJECT: &str = "85000000-0000-4000-8000-000000000007";
const FOREIGN_SESSION: &str = "85000000-0000-4000-8000-000000000008";

pub(super) struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: USER.into(),
                machine_id: MACHINE.into(),
                key_id: KEY_ID.into(),
            }))
        })
    }
}

pub(super) struct FixtureCapability;

impl AgentAuthority for FixtureCapability {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok((reference == SESSION && project_id == PROJECT).then(|| SESSION.to_owned()))
        })
    }
}

impl CapabilityLiveness for FixtureCapability {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }
}

#[derive(Default)]
struct RecordingPublisher(Mutex<Vec<String>>);

impl FramePublisher for RecordingPublisher {
    fn publish_frames(&self, _filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0.lock().expect("test recorder").extend(frames);
        Ok(())
    }
}

impl RecordingPublisher {
    /// The frames published since the last call, with each valid timestamp masked as the
    /// recordings mask it.
    fn take_events(&self) -> anyhow::Result<Vec<Value>> {
        let frames = std::mem::take(&mut *self.0.lock().expect("test recorder"));
        let mut events = Vec::new();
        for frame in frames {
            let mut event: Value = serde_json::from_str(&frame)?;
            if let Some(timestamp) = event["timestamp"].as_str()
                && chrono::DateTime::parse_from_rfc3339(timestamp).is_ok()
            {
                event["timestamp"] = json!("<event_time>");
            }
            events.push(event);
        }
        Ok(events)
    }
}

pub(super) fn claims() -> AgentClaims {
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: now,
        exp: now + 3600,
    }
}

async fn answer(
    door: &FrontDoor,
    method: &str,
    path: &str,
    credential: (&str, &str),
    body: Body,
) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", PEER)
        .header("content-type", "application/json")
        .header(credential.0, credential.1)
        .body(body)
        .expect("request");
    let response = door.handle(request, PEER.parse().unwrap(), false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn update_summary(door: &FrontDoor, credential: (&str, &str)) -> (u16, Value) {
    let body = json!({"session_id": SESSION, "summary_path": SUMMARY_PATH});
    let body = Body::from(body.to_string());
    answer(
        door,
        "POST",
        "/api/sessions/update_summary",
        credential,
        body,
    )
    .await
}

async fn summary_row(pool: &Pool) -> anyhow::Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT row_to_json(s)::text FROM sessions s WHERE id = $1::text::uuid",
            &[&SESSION],
        )
        .await?;
    Ok(serde_json::from_str(row.try_get(0)?)?)
}

fn changed_columns(before: &Value, after: &Value) -> Vec<String> {
    let columns = before.as_object().expect("a row object");
    let mut changed: Vec<String> = columns
        .iter()
        .filter(|(column, value)| after[column.as_str()] != **value)
        .map(|(column, _)| column.clone())
        .collect();
    changed.sort();
    changed
}

/// Runs `test` against the shared door with the sessions family Native, one seeded
/// session and no Python backend. It receives the confined browser's cookie.
fn with_native_door<T>(
    test: impl AsyncFnOnce(&FrontDoor, &Pool, &RecordingPublisher, &str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{USER}', 'sessions-artifacts@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{MACHINE}', 'sessions-artifacts', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'sessions-artifacts');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'sessions-artifacts', '{MACHINE}', 'claude', '{PROJECT}', 1);"
        ))?;
    }
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE)?;

    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-sessions-artifacts".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let auth = AuthState::new(
                "fixture-backend-proof".into(),
                Some(Arc::new(FixtureKey)),
                home.path().join("bootstrap.yaml"),
            )?;
            let browser_testing = Arc::new(BrowserTestingRegistry::new());
            let confined = format!("gobby_session={}", browser_testing.mint(USER, &claims()));
            let mut state =
                FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
                    .with_credential_home(home.path().to_path_buf())
                    .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
                    .with_agent_authority(Arc::new(FixtureCapability))
                    .with_browser_testing(
                        BrowserTestingOwner::Native,
                        browser_testing,
                        Arc::new(FixtureCapability),
                    );
            let publisher = Arc::new(RecordingPublisher::default());
            let mut config = ConfigEpoch::unpublished();
            Arc::make_mut(&mut config.active_values).insert(
                "session_lifecycle.claude_transcript_dir".into(),
                json!(std::env::temp_dir()),
            );
            let (config_publisher, config) = config_channel(config);
            let mut extensions = Extensions::new();
            extensions.insert(TranscriptHost::new(
                Arc::clone(&pool),
                home.path().to_path_buf(),
            ));
            state.context = Arc::new(FamilyContext::new(ContextParts {
                publisher: Arc::clone(&publisher) as Arc<dyn FramePublisher>,
                backend: None,
                lease: None,
                budget: None,
                serve_pool: Some(Arc::clone(&pool)),
                config,
                home: home.path().to_path_buf(),
                degraded: Default::default(),
                config_publisher,
                startup: None,
                extensions,
            }));
            let table = RouteTable::new(
                FAMILIES,
                &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
                &state,
            );
            let door = FrontDoor::new(state, table);

            test(&door, &pool, &publisher, &confined).await
        });
    database.teardown()?;
    outcome
}

#[test]
fn update_summary_confined_post_refused_at_door() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let recorded = &corpus["update_summary.confined_post"]["response"];
    let refusal = (
        u16::try_from(recorded["status"].as_u64().expect("recorded status"))?,
        recorded["body"].clone(),
    );
    let mut event =
        corpus["update_summary.notify_after_commit"]["effects"][0]["notification"].clone();
    event["session_id"] = json!(SESSION);
    event["project_id"] = json!(PROJECT);

    let (refused, admitted) = with_native_door(async |door, pool, publisher, confined| {
        let before = summary_row(pool).await?;
        let refused = update_summary(door, ("cookie", confined)).await;
        let unchanged = changed_columns(&before, &summary_row(pool).await?);
        let silent = publisher.take_events()?;
        // Control: the same door and path serve an operator's key natively. No Python
        // backend exists here, so a relayed call could neither answer 200 nor write.
        let (status, _) = update_summary(door, ("authorization", API_KEY)).await;
        let after = summary_row(pool).await?;
        Ok((
            (refused, unchanged, silent),
            (
                status,
                changed_columns(&before, &after),
                after["summary_path"].clone(),
                publisher.take_events()?,
            ),
        ))
    })?;

    assert_eq!(
        refused,
        (refusal, vec![], vec![]),
        "a confined browser POST is refused at the door with no write and no notification"
    );
    assert_eq!(
        admitted,
        (
            200,
            vec!["summary_path".to_owned(), "updated_at".to_owned()],
            json!(SUMMARY_PATH),
            vec![event],
        ),
        "control: the key caller's POST is written and announced once with no Python backend"
    );
    Ok(())
}

/// A confined browser's summary generation is refused at the door before any lookup or
/// model call, as `generate_summary.confined_post` records.
#[test]
fn generate_summary_confined_post_refused_at_door() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let recorded = &corpus["generate_summary.confined_post"]["response"];
    let refusal = (
        u16::try_from(recorded["status"].as_u64().expect("recorded status"))?,
        recorded["body"].clone(),
    );
    let path = format!("/api/sessions/{SESSION}/generate-summary");

    let (refused, admitted) = with_native_door(async |door, pool, publisher, confined| {
        let before = summary_row(pool).await?;
        let refused = answer(door, "POST", &path, ("cookie", confined), Body::empty()).await;
        let unchanged = changed_columns(&before, &summary_row(pool).await?);
        let silent = publisher.take_events()?;
        // Control: the same door and path serve an operator's key natively. The door's
        // context holds no summary model, so the route answers Python's no-model refusal;
        // a relayed call could not answer it with no Python backend.
        let admitted = answer(
            door,
            "POST",
            &path,
            ("authorization", API_KEY),
            Body::empty(),
        )
        .await;
        let after = changed_columns(&before, &summary_row(pool).await?);
        Ok(((refused, unchanged, silent), (admitted, after)))
    })?;

    assert_eq!(
        refused,
        (refusal, vec![], vec![]),
        "a confined browser POST is refused at the door with no write and no notification"
    );
    assert_eq!(
        admitted,
        (
            (503, json!({"detail": "LLM service not available"})),
            Vec::<String>::new()
        ),
        "control: the key caller reaches the native route, which has no model to call"
    );
    Ok(())
}

/// The door serves a confined browser the two session reads natively: its own project's
/// session is answered and another project's session reads as missing.
#[test]
fn confined_browser_reads_only_its_own_project() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let missing = |case: &str| -> anyhow::Result<(u16, Value)> {
        let declared = &corpus[case]["candidate_response"];
        Ok((
            u16::try_from(declared["status"].as_u64().expect("declared status"))?,
            declared["body"].clone(),
        ))
    };
    let reads = [
        (
            "messages",
            "total_count",
            missing("messages.confined_foreign_project")?,
        ),
        (
            "token-events",
            "count",
            missing("token_events.confined_foreign_project")?,
        ),
    ];
    let transcripts = tempfile::tempdir()?;
    let transcript = transcripts.path().join("session.jsonl");
    let line = json!({
        "type": "user", "uuid": "synthetic-1", "timestamp": "2026-01-01T00:00:00Z",
        "message": {"role": "user", "content": "synthetic"},
    });
    std::fs::write(&transcript, format!("{line}\n"))?;
    let transcript = transcript.to_str().expect("a UTF-8 path");

    let answers = with_native_door(async |door, pool, _, confined| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name)
                 VALUES ('{FOREIGN_PROJECT}', 'sessions-artifacts-foreign');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ('{FOREIGN_SESSION}', 'sessions-artifacts-foreign', '{MACHINE}',
                     'claude', '{FOREIGN_PROJECT}', 1);
                 INSERT INTO token_events (session_id, project_id, source, origin, event_at)
                 SELECT id, project_id, source, 'transcript', now() FROM sessions;"
            ))
            .await?;
        client
            .execute("UPDATE sessions SET transcript_path = $1", &[&transcript])
            .await?;
        drop(client);

        let mut answers = Vec::new();
        for (read, count, _) in &reads {
            let own = format!("/api/sessions/{SESSION}/{read}");
            let foreign = format!("/api/sessions/{FOREIGN_SESSION}/{read}");
            let get = async |path: &str, credential| {
                answer(door, "GET", path, credential, Body::empty()).await
            };
            let operator = get(&foreign, ("authorization", API_KEY)).await;
            let served = get(&own, ("cookie", confined)).await;
            answers.push((
                (operator.0, operator.1[*count].clone()),
                (served.0, served.1[*count].clone()),
                get(&foreign, ("cookie", confined)).await,
            ));
        }
        Ok(answers)
    })?;

    let one = (200, json!(1));
    let (operator, confined): (Vec<_>, Vec<_>) = answers
        .into_iter()
        .map(|(operator, own, foreign)| (operator, (own, foreign)))
        .unzip();
    assert_eq!(
        operator,
        [one.clone(), one.clone()],
        "control: an operator reads the other project's session on both routes"
    );
    assert_eq!(
        confined,
        reads.map(|(_, _, missing)| (one.clone(), missing)),
        "a confined browser reads its own project's session only, on both routes"
    );
    Ok(())
}
