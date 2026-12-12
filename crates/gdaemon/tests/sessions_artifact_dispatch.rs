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
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async move { claims.session_id == SESSION && claims.project_id == PROJECT })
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

async fn answer(door: &FrontDoor, credential: (&str, &str)) -> (u16, Value) {
    let body = json!({"session_id": SESSION, "summary_path": "synthetic/summary.md"});
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions/update_summary")
        .header("host", PEER)
        .header("content-type", "application/json")
        .header(credential.0, credential.1)
        .body(Body::from(body.to_string()))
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

async fn summary_row(pool: &Pool) -> anyhow::Result<String> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT row_to_json(s)::text FROM sessions s WHERE id = $1::text::uuid",
            &[&SESSION],
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[test]
fn update_summary_confined_post_refused_at_door() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let recorded = &corpus["update_summary.confined_post"]["response"];
    let refusal = (
        u16::try_from(recorded["status"].as_u64().expect("recorded status"))?,
        recorded["body"].clone(),
    );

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
            let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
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
                extensions: Extensions::new(),
            }));
            let table = RouteTable::new(
                FAMILIES,
                &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
                &state,
            );
            let door = FrontDoor::new(state, table);

            let before = summary_row(&pool).await?;
            let refused = answer(&door, ("cookie", confined.as_str())).await;
            let after = summary_row(&pool).await?;
            let published = publisher.0.lock().expect("test recorder").len();
            // Control: an operator's key on the same door and path passes admission, so
            // the refusal above is the door's own answer for the confined class.
            let admitted = answer(&door, ("authorization", API_KEY)).await;
            anyhow::Ok((refused, before == after, published, admitted))
        });
    database.teardown()?;

    let (refused, unchanged, published, admitted) = outcome?;
    assert_eq!(
        (refused, unchanged, published),
        (refusal.clone(), true, 0),
        "a confined browser POST is refused at the door with no write and no notification"
    );
    assert_ne!(admitted, refusal, "control: the key caller passes the door");
    Ok(())
}
