//! Public reads over the active configuration row and the recorded Python responses.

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
