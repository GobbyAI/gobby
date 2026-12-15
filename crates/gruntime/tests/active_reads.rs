//! Public reads over the active configuration row and the recorded Python responses.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header::CONTENT_TYPE};
use gobby_core::grant::deployment_token;
use gobby_runtime::RuntimeFamily;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_postgres::NoTls;

use super::common::{TestDb, api_key_admission, call, database_case, family, pool};

const ROUTES: [&str; 3] = ["values", "ui-settings", "tool-approvals/global"];

fn vectors() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/active_read_vectors.json"))
        .expect("Python active read vectors")
}

fn vector(name: &str) -> Value {
    vectors()
        .into_iter()
        .find(|row| row["name"] == name)
        .expect("named vector")
}

async fn publish(db: &TestDb, token: &str, revision: i64, state: &Value) -> Result<()> {
    let (client, connection) = tokio_postgres::connect(&db.url, NoTls).await?;
    let driver = tokio::spawn(connection);
    let result = client
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state) \
             VALUES ($1, $2, $3::text::jsonb)",
            &[&token, &revision, &state.to_string()],
        )
        .await;
    drop(client);
    driver.await??;
    result?;
    Ok(())
}

async fn assert_answer(
    family: &RuntimeFamily,
    route: &str,
    expected: &Value,
    label: &str,
) -> Result<()> {
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/config/{route}"))
        .extension(api_key_admission())
        .body(Body::empty())?;
    let response = call(family, request).await;
    assert_eq!(
        response.status().as_u16() as u64,
        expected["status"].as_u64().expect("status"),
        "{label}: {route}"
    );
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let bytes = response.into_body().collect().await?.to_bytes();
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body, expected["body"], "{label}: {route}");
    assert!(
        !String::from_utf8_lossy(&bytes).contains("synthetic-read-redaction-marker"),
        "{label}: submitted plaintext must never reach the response"
    );
    Ok(())
}

async fn assert_vector(db: &TestDb, row: &Value, routes: &[&str]) -> Result<()> {
    let home = tempfile::tempdir()?;
    if let Some(state) = row.get("state") {
        publish(
            db,
            &deployment_token(home.path()),
            row["revision"].as_i64().expect("revision"),
            state,
        )
        .await?;
    }
    let family = family(&db.url, home.path())?;
    let label = row["name"].as_str().expect("name");
    for route in routes {
        assert_answer(&family, route, &row["responses"][*route], label).await?;
    }
    Ok(())
}

#[tokio::test]
async fn values_match_python_vectors() -> Result<()> {
    database_case(async |db| {
        for name in ["diverged", "empty", "empty-approvals"] {
            assert_vector(db, &vector(name), &["values"]).await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn ui_settings_and_approvals_match_python_vectors() -> Result<()> {
    database_case(async |db| {
        for name in [
            "diverged",
            "empty",
            "empty-approvals",
            "wrong-approval-type",
        ] {
            assert_vector(db, &vector(name), &ROUTES[1..]).await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn missing_row_and_failures_match_python() -> Result<()> {
    database_case(async |db| {
        assert_vector(db, &vector("missing"), &ROUTES).await?;
        // A corrupt row is a native read failure (R18), not Python's startup case.
        let home = tempfile::tempdir()?;
        let mut malformed = vector("empty")["state"].clone();
        malformed["active_values"] = json!("not an object");
        publish(db, &deployment_token(home.path()), 7, &malformed).await?;
        let family = family(&db.url, home.path())?;
        for route in ROUTES {
            let detail = if route == "tool-approvals/global" {
                "Failed to load approval rules"
            } else {
                "Internal server error"
            };
            let expected = json!({"status": 500, "body": {"detail": detail}});
            assert_answer(&family, route, &expected, "malformed row").await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn pool_unavailable_answers_hub_503() -> Result<()> {
    let home = tempfile::tempdir()?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let family = RuntimeFamily::new(
        pool(&format!(
            "postgresql://gobby_test@127.0.0.1:{port}/gobby_test?sslmode=disable"
        ))?,
        home.path().to_owned(),
    );
    let expected = json!({"status": StatusCode::SERVICE_UNAVAILABLE.as_u16(), "body": {
        "status": "error", "message": "Hub temporarily unavailable"
    }});
    for route in ROUTES {
        assert_answer(&family, route, &expected, "pool unavailable").await?;
    }
    Ok(())
}

#[tokio::test]
async fn non_string_approval_item_is_str_coerced() -> Result<()> {
    database_case(async |db| {
        assert_vector(
            db,
            &vector("non-string-approvals"),
            &["tool-approvals/global"],
        )
        .await
    })
    .await
}

#[tokio::test]
async fn no_plaintext_secret_in_values() -> Result<()> {
    database_case(async |db| {
        for (synthetic_input, is_set) in [
            ("synthetic-read-redaction-marker", false),
            ("$secret:fixture_qdrant", true),
            ("${GOBBY_FIXTURE_SECRET}", false),
        ] {
            // Same in-memory inputs and response asserted by the Python oracle test.
            let flat = json!({
                "databases.qdrant.api_key": synthetic_input,
                "voice.openai_compatible_audio": [{"provider": "example", "api_key": synthetic_input}],
            });
            let mut state = vector("empty")["state"].clone();
            state["desired_values"] = flat.clone();
            state["active_values"] = flat;
            let home = tempfile::tempdir()?;
            publish(db, &deployment_token(home.path()), 7, &state).await?;
            let family = family(&db.url, home.path())?;
            let projection = json!({
                "databases": {"qdrant": {"api_key": if is_set { json!("********") } else { Value::Null }}},
                "voice": {"openai_compatible_audio": [{"provider": "example", "api_key": "********"}]},
            });
            let expected = json!({"status": 200, "body": {
                "revision": 7, "desired": projection, "active": projection,
                "secret_set": {"databases.qdrant.api_key": {"desired": is_set, "active": is_set}},
                "pending_restart_keys": [], "failed_live_keys": {},
            }});
            assert_answer(&family, "values", &expected, "synthetic redaction").await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_malformed_masked_value_is_never_served() -> Result<()> {
    database_case(async |db| {
        let marker = "synthetic-read-redaction-marker";
        for (stored, shown) in [
            (json!(marker), Value::Null),
            (json!({"api_key": marker}), Value::Null),
            (
                json!([marker, {"api_key": marker}]),
                json!([null, {"api_key": "********"}]),
            ),
        ] {
            let flat = json!({"voice.openai_compatible_audio": stored});
            let mut state = vector("empty")["state"].clone();
            state["desired_values"] = flat.clone();
            state["active_values"] = flat;
            let home = tempfile::tempdir()?;
            publish(db, &deployment_token(home.path()), 7, &state).await?;
            let family = family(&db.url, home.path())?;
            let projection = json!({"voice": {"openai_compatible_audio": shown}});
            let expected = json!({"status": 200, "body": {
                "revision": 7, "desired": projection, "active": projection,
                "secret_set": {}, "pending_restart_keys": [], "failed_live_keys": {},
            }});
            assert_answer(&family, "values", &expected, "malformed masked value").await?;
        }
        Ok(())
    })
    .await
}

/// Every event logged on this thread while installed, as `field=value` text.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<String>>>);

struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for Logged {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = String::new();
        event.record(&mut Fields(&mut text));
        self.0.lock().expect("log capture").push(text);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_malformed_row_is_logged_without_its_stored_value() -> Result<()> {
    database_case(async |db| {
        let marker = "synthetic-parse-redaction-marker";
        let home = tempfile::tempdir()?;
        let mut malformed = vector("empty")["state"].clone();
        malformed["active_values"] = json!(marker);
        publish(db, &deployment_token(home.path()), 7, &malformed).await?;
        let family = family(&db.url, home.path())?;
        let logged = Logged::default();
        let installed = tracing::subscriber::set_default(logged.clone());
        // `/api/config/effective` reads the same row and logs the same failure.
        let routes: Vec<&str> = ROUTES.into_iter().chain(["effective"]).collect();
        for route in routes.iter().copied() {
            let detail = if route == "tool-approvals/global" {
                "Failed to load approval rules"
            } else {
                "Internal server error"
            };
            let expected = json!({"status": 500, "body": {"detail": detail}});
            assert_answer(&family, route, &expected, "malformed row").await?;
        }
        drop(installed);
        let events = logged.0.lock().expect("log capture").clone();
        let failures = events
            .iter()
            .filter(|event| event.contains("config active state read failed"))
            .count();
        let leaks = events.iter().filter(|event| event.contains(marker)).count();
        assert_eq!((failures, leaks), (routes.len(), 0));
        Ok(())
    })
    .await
}
