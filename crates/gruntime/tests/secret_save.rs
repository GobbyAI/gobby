//! 5.10.4: the family's check of Python's answer to a proxied secret save. Every key,
//! home and value here is synthetic.

use anyhow::Result;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, StatusCode};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::RuntimeFamily;
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{api_key_admission, database_case};
use super::secret_routes::{BAD_NAME, Hub, bad_category};

const SECRETS: &str = "/api/config/secrets";

/// `(label, content type, body, Python's status, Python's body)`.
type Case<'a> = (&'a str, Option<&'a str>, &'a [u8], StatusCode, &'a Value);

/// The family's check of Python's answer `(status, response)` to an API-key save of
/// `body`, declared as `content_type`.
async fn check_save(
    hub: &Hub,
    content_type: Option<&str>,
    body: &[u8],
    status: StatusCode,
    response: &Value,
) -> Result<ProxiedCheck> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(SECRETS)
        .extension(api_key_admission());
    if let Some(content_type) = content_type {
        builder = builder.header(CONTENT_TYPE, content_type);
    }
    let (parts, ()) = builder.body(())?.into_parts();
    let response = response.to_string();
    Ok(<RuntimeFamily as RouteFamily<()>>::check_proxied(
        &hub.family,
        &parts,
        body,
        status,
        response.as_bytes(),
    )
    .await)
}

/// 5.10.4: a saved secret must be stored under the body's id with the request's value; a
/// refused save must be refused natively with the same status and body, in a transaction
/// that writes nothing; any other status, and a save that names a project, is not checked.
#[tokio::test]
async fn proxied_saves_are_checked() -> Result<()> {
    database_case(async |db| {
        let hub = Hub::new(db).await?;
        hub.seed_secret("saved_key", "kept").await?;
        let id: Uuid = hub
            .admin
            .query_one("SELECT id FROM secrets WHERE name = 'saved_key'", &[])
            .await?
            .try_get(0)?;
        let before = hub.state().await?;

        let json_type = Some("application/json");
        let saved = |id: &str| json!({"ok": true, "secret": {"id": id, "name": "saved_key"}});
        let ok = saved(&id.to_string());
        let other_id = saved(&Uuid::nil().to_string());
        let detail = |text: &str| json!({"detail": text});
        let invalid = detail("invalid secret request");
        let (_, category) = bad_category("nope");
        let save = br#"{"name": "saved_key", "value": "kept"}"#.as_slice();
        let fresh = br#"{"name": "fresh_key", "value": "lost"}"#.as_slice();
        let rows: [Case; 17] = [
            // Native refuses this body, which Python saves.
            (
                "malformed project",
                json_type,
                br#"{"name": "saved_key", "value": "kept", "project_id": "mine"}"#,
                StatusCode::OK,
                &ok,
            ),
            ("saved", json_type, save, StatusCode::OK, &ok),
            (
                "project named",
                json_type,
                br#"{"name": "saved_key", "value": "kept", "project_id": "00000000-0000-0000-0000-000000000009"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "name normalized",
                json_type,
                br#"{"name": "  Saved_Key ", "value": "kept"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "plaintext differs",
                json_type,
                br#"{"name": "saved_key", "value": "other"}"#,
                StatusCode::OK,
                &ok,
            ),
            ("id differs", json_type, save, StatusCode::OK, &other_id),
            ("row missing", json_type, fresh, StatusCode::OK, &ok),
            (
                "no secret member",
                json_type,
                save,
                StatusCode::OK,
                &json!({"ok": true}),
            ),
            (
                "invalid body",
                json_type,
                b"[]",
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "invalid, other detail",
                json_type,
                b"[]",
                StatusCode::UNPROCESSABLE_ENTITY,
                &detail("other"),
            ),
            (
                "undeclared body",
                None,
                save,
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "unreadable body",
                json_type,
                b"{\"name\": \"fresh_key\", \"value\": \"\xff\"}",
                StatusCode::BAD_REQUEST,
                &detail("There was an error parsing the body"),
            ),
            (
                "bad category",
                json_type,
                br#"{"name": "fresh_key", "value": "lost", "category": "nope"}"#,
                StatusCode::BAD_REQUEST,
                &category,
            ),
            (
                "bad name",
                json_type,
                br#"{"name": "2nd", "value": "lost"}"#,
                StatusCode::BAD_REQUEST,
                &detail(BAD_NAME),
            ),
            (
                "valid save refused",
                json_type,
                fresh,
                StatusCode::BAD_REQUEST,
                &detail(BAD_NAME),
            ),
            (
                "saved 500",
                json_type,
                save,
                StatusCode::INTERNAL_SERVER_ERROR,
                &detail("Internal server error"),
            ),
            (
                "saved 404",
                json_type,
                save,
                StatusCode::NOT_FOUND,
                &detail("Not Found"),
            ),
        ];
        let mut actual = Vec::new();
        for (label, content_type, body, status, response) in rows {
            let checked = check_save(&hub, content_type, body, status, response).await?;
            actual.push((label, checked));
        }

        let mismatch = |pointer: &str| ProxiedCheck::Mismatch(pointer.into());
        assert_eq!(
            actual,
            vec![
                ("malformed project", mismatch("/secret")),
                ("saved", ProxiedCheck::Verified),
                ("project named", ProxiedCheck::Skipped),
                ("name normalized", ProxiedCheck::Verified),
                ("plaintext differs", mismatch("/secret")),
                ("id differs", mismatch("/secret")),
                ("row missing", mismatch("/secret")),
                ("no secret member", mismatch("/secret")),
                ("invalid body", ProxiedCheck::Verified),
                ("invalid, other detail", mismatch("/detail")),
                ("undeclared body", ProxiedCheck::Verified),
                ("unreadable body", ProxiedCheck::Verified),
                ("bad category", ProxiedCheck::Verified),
                ("bad name", ProxiedCheck::Verified),
                ("valid save refused", mismatch("/detail")),
                ("saved 500", ProxiedCheck::Skipped),
                ("saved 404", ProxiedCheck::Skipped),
            ]
        );
        // The checks read, and the native replay of a refused save rolls back.
        assert_eq!(hub.state().await?, before);
        assert_eq!(
            hub.store.secret("saved_key").await?.as_deref(),
            Some("kept")
        );
        Ok(())
    })
    .await
}
