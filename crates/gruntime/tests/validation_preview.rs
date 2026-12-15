//! 5.16.3: the family's check of Python's answer to a proxied validation-detection
//! preview. Every configuration and command here is synthetic.

use anyhow::Result;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, StatusCode};
use gobby_core::grant::deployment_token;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::RuntimeFamily;
use serde_json::{Value, json};

use super::common::{api_key_admission, database_case, family};
use super::preview::{PREVIEW, active_values, preview, pytest, synthetic_check, unmatched};

/// `(label, content type, body, Python's status, Python's body)`.
type Case<'a> = (&'a str, Option<&'a str>, &'a [u8], StatusCode, &'a Value);

/// The family's check of Python's answer `(status, response)` to an API-key preview of
/// `body`, declared as `content_type`.
async fn check_preview(
    family: &RuntimeFamily,
    content_type: Option<&str>,
    body: &[u8],
    status: StatusCode,
    response: &Value,
) -> Result<ProxiedCheck> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(PREVIEW)
        .extension(api_key_admission());
    if let Some(content_type) = content_type {
        builder = builder.header(CONTENT_TYPE, content_type);
    }
    let (parts, ()) = builder.body(())?.into_parts();
    let response = response.to_string();
    Ok(<RuntimeFamily as RouteFamily<()>>::check_proxied(
        family,
        &parts,
        body,
        status,
        response.as_bytes(),
    )
    .await)
}

/// 5.16.3: Python's 200, 400 and 422 answers must be the native preview's status and body,
/// a differing one is a mismatch at its first differing pointer, a native 503 is not
/// checked, and neither is any other status.
#[tokio::test]
async fn proxied_previews_are_checked() -> Result<()> {
    database_case(async |db| {
        // Nothing is published for this deployment, so its preview without a configuration
        // answers 503.
        let starting_home = tempfile::tempdir()?;
        let starting = family(&db.url, starting_home.path())?;
        let home = tempfile::tempdir()?;
        let family = family(&db.url, home.path())?;
        db.publish(&deployment_token(home.path()), &active_values())
            .await?;

        let json_type = Some("application/json");
        let active = br#"{"command": "synthetic-check src"}"#.as_slice();
        let supplied = br#"{"command": "pytest tests", "config": {}}"#.as_slice();
        let lax = br#"{"command": "pytest tests", "config": {"enabled": "yes"}}"#.as_slice();
        let (_, matched) = synthetic_check();
        let (_, pytest) = pytest();
        let (_, unmatched) = unmatched();
        let (refused_status, refused) = preview(&family, lax).await?;
        assert_eq!(refused_status, StatusCode::BAD_REQUEST, "{refused}");
        let mut relabeled = matched.clone();
        relabeled["label"] = json!("Other check");
        let mut reordered = matched.clone();
        reordered["categories"] = json!(["test", "lint"]);
        // A key only Python answered is reported at its object, so its text stays out of the
        // reason; it sorts before every native key.
        let mut extra = matched.clone();
        extra["aa_extra"] = json!(1);
        let detail = |text: &str| json!({"detail": text});
        let invalid = detail("invalid preview request");
        let other = detail("other");
        let unreadable = detail("There was an error parsing the body");
        let server_error = json!({
            "status": "error",
            "message": "Internal server error",
            "error_logged": true,
        });
        let rows: [Case; 18] = [
            (
                "active matched",
                json_type,
                active,
                StatusCode::OK,
                &matched,
            ),
            (
                "supplied matched",
                json_type,
                supplied,
                StatusCode::OK,
                &pytest,
            ),
            (
                "unmatched",
                json_type,
                br#"{"command": "echo synthetic"}"#,
                StatusCode::OK,
                &unmatched,
            ),
            (
                "matched differs",
                json_type,
                active,
                StatusCode::OK,
                &unmatched,
            ),
            (
                "label differs",
                json_type,
                active,
                StatusCode::OK,
                &relabeled,
            ),
            (
                "categories reordered",
                json_type,
                active,
                StatusCode::OK,
                &reordered,
            ),
            ("extra key", json_type, active, StatusCode::OK, &extra),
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
                &other,
            ),
            (
                "undeclared body",
                None,
                supplied,
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "unreadable body",
                json_type,
                b"{\"command\": \"\xff\"}",
                StatusCode::BAD_REQUEST,
                &unreadable,
            ),
            (
                "lax config refused",
                json_type,
                lax,
                StatusCode::BAD_REQUEST,
                &refused,
            ),
            (
                "refused, other detail",
                json_type,
                lax,
                StatusCode::BAD_REQUEST,
                &other,
            ),
            (
                "lax config accepted",
                json_type,
                lax,
                StatusCode::OK,
                &unmatched,
            ),
            (
                "valid preview refused",
                json_type,
                active,
                StatusCode::BAD_REQUEST,
                &other,
            ),
            (
                "valid preview invalid",
                json_type,
                active,
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "server error",
                json_type,
                active,
                StatusCode::INTERNAL_SERVER_ERROR,
                &server_error,
            ),
            (
                "not found",
                json_type,
                active,
                StatusCode::NOT_FOUND,
                &detail("Not Found"),
            ),
        ];
        let mut actual = Vec::new();
        for (label, content_type, body, status, response) in rows {
            let checked = check_preview(&family, content_type, body, status, response).await?;
            actual.push((label, checked));
        }
        // A native 503 cannot confirm or refute Python's answer.
        for (label, status, response) in [
            ("starting, Python matched", StatusCode::OK, &matched),
            ("starting, Python refused", StatusCode::BAD_REQUEST, &other),
        ] {
            let checked = check_preview(&starting, json_type, active, status, response).await?;
            actual.push((label, checked));
        }

        let mismatch = |pointer: &str| ProxiedCheck::Mismatch(pointer.into());
        assert_eq!(
            actual,
            vec![
                ("active matched", ProxiedCheck::Verified),
                ("supplied matched", ProxiedCheck::Verified),
                ("unmatched", ProxiedCheck::Verified),
                ("matched differs", mismatch("/categories")),
                ("label differs", mismatch("/label")),
                ("categories reordered", mismatch("/categories/0")),
                ("extra key", mismatch("")),
                ("invalid body", ProxiedCheck::Verified),
                ("invalid, other detail", mismatch("/detail")),
                ("undeclared body", ProxiedCheck::Verified),
                ("unreadable body", ProxiedCheck::Verified),
                ("lax config refused", ProxiedCheck::Verified),
                ("refused, other detail", mismatch("/detail")),
                ("lax config accepted", mismatch("/detail")),
                ("valid preview refused", mismatch("/categories")),
                ("valid preview invalid", mismatch("/categories")),
                ("server error", ProxiedCheck::Skipped),
                ("not found", ProxiedCheck::Skipped),
                ("starting, Python matched", ProxiedCheck::Skipped),
                ("starting, Python refused", ProxiedCheck::Skipped),
            ]
        );
        Ok(())
    })
    .await
}
