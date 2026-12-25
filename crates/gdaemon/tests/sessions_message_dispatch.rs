//! The two rendered-message tools at the shared front door and in the production
//! registry, with synthetic rows in an isolated hub database.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::admission::browser::{BrowserTestingOwner, BrowserTestingRegistry};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use hyper::Request;
use serde_json::{Value, json};

use super::fixture_database::migrated_database;
use super::sessions_artifact_dispatch::{
    API_KEY, FixtureCapability, FixtureKey, MACHINE, PEER, PROJECT, SESSION, USER, claims,
};

const CORPUS: &str = include_str!("../../../tests/contracts/sessions_3b/cases/public.json");
const TOOLS: [(&str, &str); 2] = [
    (
        "get_session_messages",
        "mcp_get_messages.confined_tool_door",
    ),
    (
        "search_session_messages",
        "mcp_search_messages.confined_tool_door",
    ),
];

struct SilentPublisher;

impl FramePublisher for SilentPublisher {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

/// An isolated hub with the fixture session, whose transcript the daemon user cannot open:
/// a handler that reads it fails, so an answer that matches a refusal read nothing.
fn with_hub<T>(test: impl AsyncFnOnce(Arc<Pool>, &Path) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE)?;
    let probe = home.path().join("probe.jsonl");
    std::fs::write(&probe, "{\"type\":\"user\"}\n")?;
    #[cfg(unix)]
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000))?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{USER}', 'sessions-messages@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{MACHINE}', 'sessions-messages', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'sessions-messages');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   transcript_path)
             VALUES ('{SESSION}', 'sessions-messages', '{MACHINE}', 'claude', '{PROJECT}', 1,
                     '{}');",
            probe.display()
        ))?;
    }
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-sessions-messages".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            test(pool, home.path()).await
        });
    database.teardown()?;
    outcome
}

async fn post(door: &FrontDoor, tool: &str, credential: (&str, &str)) -> (u16, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/mcp/gobby-sessions/tools/{tool}"))
        .header("host", PEER)
        .header("content-type", "application/json")
        .header(credential.0, credential.1)
        .body(Body::from(
            json!({"session_id": SESSION, "query": "synthetic"}).to_string(),
        ))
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

/// Parity guard (S1, already enforced at ingress): passes on its parent by design.
#[test]
fn confined_browser_message_tools_refused_at_door() -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let answers = with_hub(async |pool, home| {
        let auth = AuthState::new(
            "fixture-backend-proof".into(),
            Some(Arc::new(FixtureKey)),
            home.join("bootstrap.yaml"),
        )?;
        let browser_testing = Arc::new(BrowserTestingRegistry::new());
        let confined = format!("gobby_session={}", browser_testing.mint(USER, &claims()));
        // The backend is down: a relayed call would answer with a backend error.
        let mut state =
            FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
                .with_credential_home(home.to_path_buf())
                .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
                .with_agent_authority(Arc::new(FixtureCapability))
                .with_browser_testing(
                    BrowserTestingOwner::Native,
                    browser_testing,
                    Arc::new(FixtureCapability),
                );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: Arc::new(SilentPublisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.to_path_buf(),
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
        let mut answers = Vec::new();
        for (tool, _) in TOOLS {
            let refused = post(&door, tool, ("cookie", confined.as_str())).await;
            // Control: an operator's key passes the door on the same path.
            let admitted = post(&door, tool, ("authorization", API_KEY)).await;
            answers.push((refused, admitted));
        }
        Ok(answers)
    })?;
    for ((tool, case), (refused, admitted)) in TOOLS.into_iter().zip(answers) {
        let recorded = &corpus[case]["response"];
        let refusal = (
            u16::try_from(recorded["status"].as_u64().expect("recorded status"))?,
            recorded["body"].clone(),
        );
        assert_eq!(
            refused, refusal,
            "{tool}: a confined browser is refused at the door; nothing relays or runs"
        );
        assert_ne!(
            admitted, refusal,
            "{tool}: control, the key caller passes the door"
        );
    }
    Ok(())
}

#[test]
fn message_native_without_caller_refuses() -> anyhow::Result<()> {
    let refusal = json!({
        "success": false,
        "error_code": "forbidden",
        "error": "Session messages require authenticated request context",
    });
    let answers = with_hub(async |pool, _| {
        // Bypasses ingress: the registered native handler, called in process with no
        // verified caller, has no relay path; it must refuse before reading the probe.
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut Extensions::new(),
            pool,
        })?;
        let context = || ToolContext {
            project_id: Some(PROJECT.to_string()),
            machine_id: Some(MACHINE.to_string()),
            caller: None,
            ..ToolContext::default()
        };
        let mut answers = Vec::new();
        for (tool, _) in TOOLS {
            let mut args = json!({"session_id": SESSION});
            if tool == "search_session_messages" {
                args["query"] = json!("synthetic");
            }
            let answer = match registry.call("gobby-sessions", tool, context(), args).await {
                Ok(result) => result,
                Err(error) => json!({"tool_error": error.to_string()}),
            };
            answers.push(answer);
        }
        Ok(answers)
    })?;
    for ((tool, _), answer) in TOOLS.into_iter().zip(answers) {
        assert_eq!(
            answer, refusal,
            "{tool}: no verified caller is a typed refusal before reader I/O"
        );
    }
    Ok(())
}
