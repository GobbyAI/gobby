//! Native `POST /api/config/validation-detection/preview`: how a command classifies under
//! the published active configuration, or under the one in the body. The answers are
//! Python's (`src/gobby/servers/routes/configuration_validation_detection.py`), except that
//! an invalid body's 422 has a fixed text, as the prompt and secret routes answer, and that
//! a refused configuration's 400 names each field without pydantic's full text.

use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, LauncherScope, Refusal};
use gobby_core::grant::deployment_token;
use gobby_runtime::RuntimeFamily;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{self, Attributes, Id};
use tracing::{Event, Level, Metadata, Subscriber};

use super::common::{api_key_admission, call, claims, database_case, family, json_body};

pub(super) const PREVIEW: &str = "/api/config/validation-detection/preview";

/// Every key of an active configuration that answers differently from the defaults: pytest
/// is not recognized, and `synthetic-check` is, alone and behind two synthetic wrappers.
pub(super) fn active_values() -> Value {
    json!({
        "validation_detection.enabled": true,
        "validation_detection.builtin_matchers_enabled": true,
        "validation_detection.disabled_builtin_matcher_ids": ["python-tests"],
        "validation_detection.recognized_wrappers": ["synthetic-wrap"],
        "validation_detection.wrapper_rules": [{
            "id": "synthetic-shell",
            "label": "Synthetic shell",
            "prefixes": ["synthetic-shell"],
            "kind": "command_string",
            "delimiter": "--",
            "strip_options_with_values": [],
        }],
        "validation_detection.custom_matchers": [{
            "id": "synthetic-check",
            "label": "Synthetic check",
            "enabled": true,
            "languages": ["python", "rust"],
            "bounded_inputs": false,
            "categories": ["lint", "test"],
            "prefixes": ["synthetic-check"],
            "required_args_all": [],
            "required_args_any": [],
            "forbidden_args_any": [],
            "non_executing_args_any": [],
            "evidence_weakening_args_any": [],
            "evidence_weakening_bare_args_after": [],
        }],
    })
}

fn matched(id: &str, label: &str, categories: &[&str], languages: &[&str]) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({
            "matched": true,
            "matcher_id": id,
            "label": label,
            "categories": categories,
            "languages": languages,
        }),
    )
}

/// The answer for the active configuration's own matcher.
pub(super) fn synthetic_check() -> (StatusCode, Value) {
    matched(
        "synthetic-check",
        "Synthetic check",
        &["lint", "test"],
        &["python", "rust"],
    )
}

fn ruff() -> (StatusCode, Value) {
    matched(
        "python-lint-type",
        "Python lint/type checks",
        &["lint", "type_check"],
        &["python"],
    )
}

pub(super) fn pytest() -> (StatusCode, Value) {
    matched("python-tests", "Python tests", &["test"], &["python"])
}

pub(super) fn unmatched() -> (StatusCode, Value) {
    (StatusCode::OK, json!({"matched": false}))
}

/// Whether the family serves the preview to a caller with this admission.
fn serves_to(family: &RuntimeFamily, admission: Admission) -> Result<bool> {
    let (parts, ()) = Request::builder()
        .method(Method::POST)
        .uri(PREVIEW)
        .extension(admission)
        .body(())?
        .into_parts();
    Ok(claims(family, &parts))
}

async fn answer(family: &RuntimeFamily, request: Request<Body>) -> (StatusCode, Value) {
    let response = call(family, request).await;
    let status = response.status();
    (status, json_body(response).await)
}

/// Previews `body` as it is, declared as `content_type`.
async fn preview_as(
    family: &RuntimeFamily,
    content_type: Option<&str>,
    body: impl Into<Vec<u8>>,
) -> Result<(StatusCode, Value)> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(PREVIEW)
        .extension(api_key_admission());
    if let Some(content_type) = content_type {
        builder = builder.header(CONTENT_TYPE, content_type);
    }
    Ok(answer(family, builder.body(Body::from(body.into()))?).await)
}

pub(super) async fn preview(
    family: &RuntimeFamily,
    body: impl Into<Vec<u8>>,
) -> Result<(StatusCode, Value)> {
    preview_as(family, Some("application/json"), body).await
}

/// One caller of every class, then the requests that were not admitted.
fn admissions() -> Vec<(&'static str, Admission)> {
    let callers = [
        (
            "browser",
            Caller::Browser {
                user_id: "user-1".into(),
            },
        ),
        ("break_glass", Caller::BreakGlass),
        (
            "browser_confined",
            Caller::BrowserConfined(Confinement {
                user_id: "user-1".into(),
                project_id: "project-1".into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }),
        ),
        (
            "agent",
            Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: "session-1".into(),
                project_id: "project-1".into(),
                machine_id: "machine-1".into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            }),
        ),
        (
            "internal",
            Caller::Internal {
                family: "runtime",
                on_behalf: None,
            },
        ),
        (
            "daemon_owned",
            Caller::DaemonOwned {
                pipeline_execution_id: None,
                launcher: LauncherScope::unbound(),
            },
        ),
    ];
    let mut admissions = vec![("api_key", api_key_admission())];
    admissions.extend(
        callers
            .into_iter()
            .map(|(label, caller)| (label, Admission::Admitted(caller))),
    );
    admissions.push(("unauthenticated", Admission::Unauthenticated));
    admissions.push((
        "rejected",
        Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth"))),
    ));
    admissions
}

#[tokio::test]
async fn active_config_matches() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let token = deployment_token(home.path());
        let family = family(&db.url, home.path())?;
        db.publish(&token, &active_values()).await?;

        assert!(
            serves_to(&family, api_key_admission())?,
            "the family does not serve a preview of the active configuration"
        );

        for (command, expected) in [
            ("synthetic-check src", synthetic_check()),
            ("synthetic-wrap synthetic-check src", synthetic_check()),
            ("synthetic-shell 'synthetic-check src'", synthetic_check()),
            ("ruff check src", ruff()),
            ("pytest tests", unmatched()),
            ("echo synthetic", unmatched()),
            ("", unmatched()),
        ] {
            for body in [
                json!({"command": command}),
                json!({"command": command, "config": null}),
            ] {
                assert_eq!(
                    preview(&family, body.to_string()).await?,
                    expected,
                    "{body}"
                );
            }
        }
        // A lone surrogate in the command is classified as any other character is.
        assert_eq!(
            preview(&family, br#"{"command": "synthetic-check a\ud800b"}"#).await?,
            synthetic_check()
        );

        // Each switch of the published configuration is followed.
        for (switch, custom, builtin) in [
            ("builtin_matchers_enabled", synthetic_check(), unmatched()),
            ("enabled", unmatched(), unmatched()),
        ] {
            let mut values = active_values();
            values[format!("validation_detection.{switch}")] = json!(false);
            db.unpublish(&token).await?;
            db.publish(&token, &values).await?;
            for (command, expected) in
                [("synthetic-check src", custom), ("ruff check src", builtin)]
            {
                let body = json!({"command": command}).to_string();
                assert_eq!(
                    preview(&family, body).await?,
                    expected,
                    "{command} without {switch}"
                );
            }
        }

        // API-key and unconfined browser callers only; every other request is Python's.
        let mut served = Vec::new();
        for (label, admission) in admissions() {
            if serves_to(&family, admission)? {
                served.push(label);
            }
        }
        assert_eq!(served, ["api_key", "browser"]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn supplied_config_strict_400() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let family = family(&db.url, home.path())?;

        assert!(
            serves_to(&family, api_key_admission())?,
            "the family does not serve a preview of a supplied configuration"
        );

        // A supplied configuration is completed with the model's defaults, never with the
        // active one, so an empty one recognizes pytest. The second round has an active
        // configuration that recognizes nothing.
        let custom = json!({
            "command": "synthetic-check src",
            "config": {"custom_matchers": [{
                "id": " synthetic-check ",
                "label": "Synthetic check",
                "prefixes": ["synthetic-check"],
            }]},
        });
        let mut disabled = active_values();
        disabled["validation_detection.enabled"] = json!(false);
        for published in [false, true] {
            if published {
                db.publish(&deployment_token(home.path()), &disabled)
                    .await?;
            }
            for (body, expected) in [
                (
                    custom.to_string(),
                    matched("synthetic-check", "Synthetic check", &[], &[]),
                ),
                (
                    r#"{"command": "pytest tests", "config": {}, "extra": 1}"#.to_owned(),
                    pytest(),
                ),
                (
                    r#"{"command": "pytest a\ud800b", "config": {}}"#.to_owned(),
                    pytest(),
                ),
                (
                    r#"{"command": "pytest tests", "config": {"enabled": false}}"#.to_owned(),
                    unmatched(),
                ),
            ] {
                assert_eq!(
                    preview(&family, body.as_str()).await?,
                    expected,
                    "{body}, published: {published}"
                );
            }
        }

        // What a configuration PATCH refuses is refused here, and the detail names the field.
        for (config, field) in [
            (r#"{"enabled": "false"}"#, "enabled"),
            (r#"{"enabled": 1}"#, "enabled"),
            (r#"{"enabled": null}"#, "enabled"),
            (r#"{"enabled": NaN}"#, "enabled"),
            (r#"{"enabled": Infinity}"#, "enabled"),
            (r#"{"enabled": -Infinity}"#, "enabled"),
            (r#"{"not_a_field": []}"#, "not_a_field"),
            (r#"{"not_a_field": NaN}"#, "not_a_field"),
            (
                r#"{"custom_matchers": [{"id": "synthetic-check"}]}"#,
                "custom_matchers.0.label",
            ),
        ] {
            let body = format!(r#"{{"command": "pytest", "config": {config}}}"#);
            let (status, refused) = preview(&family, body).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{config}: {refused}");
            let detail = refused["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(field), "{config}: {refused}");
            assert_eq!(refused, json!({"detail": detail}), "{config}");
        }

        // Python cannot encode a lone surrogate of the configuration to validate it. That is
        // an unhandled error, whose body is the server's, not a route's `detail`.
        for config in [
            r#"{"recognized_wrappers": ["a\ud800b"]}"#,
            r#"{"a\ud800b": 1}"#,
            r#"{"custom_matchers": [{"\udfff": 1}]}"#,
        ] {
            let body = format!(r#"{{"command": "pytest", "config": {config}}}"#);
            assert_eq!(
                preview(&family, body).await?,
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "status": "error",
                        "message": "Internal server error",
                        "error_logged": true,
                    })
                ),
                "{config}"
            );
        }

        // The request model is checked before the configuration it holds.
        let invalid = (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "invalid preview request"}),
        );
        for body in [
            "{}",
            r#"{"config": {"enabled": 1}}"#,
            r#"{"command": null, "config": {}}"#,
            r#"{"command": 1, "config": {}}"#,
            r#"{"command": ["pytest"], "config": {}}"#,
            r#"{"command": "pytest", "config": []}"#,
            r#"{"command": "pytest", "config": "{}"}"#,
            r#"{"command": "pytest", "config": false}"#,
            r#"{"command": "pytest""#,
            "command=pytest",
            r#"["pytest"]"#,
            "null",
            "",
        ] {
            assert_eq!(preview(&family, body).await?, invalid, "{body}");
        }
        for content_type in [None, Some("text/plain")] {
            let body = r#"{"command": "pytest", "config": {}}"#;
            assert_eq!(
                preview_as(&family, content_type, body).await?,
                invalid,
                "{content_type:?}"
            );
        }

        // Python's JSON reader refuses undecodable bytes and an integer past its digit limit
        // before there is a body to check.
        let digits = "1".repeat(4301);
        for body in [
            b"{\"command\": \"\xff\"}".to_vec(),
            format!(r#"{{"command": "pytest", "config": {{"enabled": {digits}}}}}"#).into_bytes(),
        ] {
            assert_eq!(
                preview(&family, body).await?,
                (
                    StatusCode::BAD_REQUEST,
                    json!({"detail": "There was an error parsing the body"})
                )
            );
        }
        Ok(())
    })
    .await
}

/// Python encodes a supplied configuration 255 levels deep, itself included, and answers
/// its unhandled error past that, before it looks at any field.
#[tokio::test]
async fn deeply_nested_config_is_refused() -> Result<()> {
    let home = tempfile::tempdir()?;
    // A supplied configuration reads no row, so no hub is needed.
    let family = family(
        "postgresql://gobby_test@127.0.0.1:1/gobby_test",
        home.path(),
    )?;
    let nested = |open: &str, inner: &str, close: &str, containers: usize| {
        format!(
            r#"{{"command": "pytest", "config": {{"deep": {}{inner}{}}}}}"#,
            open.repeat(containers),
            close.repeat(containers)
        )
    };
    for (open, inner, close, allowed) in [
        ("[", "1", "]", 253),
        ("[", "", "]", 254),
        (r#"{"a": "#, "1", "}", 253),
    ] {
        let (status, refused) = preview(&family, nested(open, inner, close, allowed)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{open}{inner}: {refused}");
        assert_eq!(
            refused,
            json!({"detail": "deep: Extra inputs are not permitted"}),
            "{open}{inner}"
        );
        for containers in [allowed + 1, 100_000] {
            assert_eq!(
                preview(&family, nested(open, inner, close, containers)).await?,
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "status": "error",
                        "message": "Internal server error",
                        "error_logged": true,
                    })
                ),
                "{open}{inner} {containers}"
            );
        }
    }
    Ok(())
}

/// One recorded event: its target, its level and its message, followed by any other field.
type Record = (String, Level, String);

/// Keeps every event under a `gobby` target, the only ones the daemon records.
struct Recorder(Arc<Mutex<Vec<Record>>>);

impl Subscriber for Recorder {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target().starts_with("gobby.")
    }

    fn event(&self, event: &Event<'_>) {
        let mut text = Text(String::new());
        event.record(&mut text);
        let metadata = event.metadata();
        self.0.lock().expect("no holder panics").push((
            metadata.target().to_owned(),
            *metadata.level(),
            text.0,
        ));
    }

    // No span is enabled, so none of these does anything.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        } else {
            self.0.push_str(&format!(" {field}={value:?}"));
        }
    }
}

/// Each failing request logs one event, which names the cause and no value of the request.
#[tokio::test]
async fn server_errors_are_logged() -> Result<()> {
    let records = Arc::new(Mutex::new(Vec::new()));
    // The test's runtime polls on this thread only, so the thread's default sees every event.
    let _recording = tracing::subscriber::set_default(Recorder(Arc::clone(&records)));

    let home = tempfile::tempdir()?;
    // Nothing listens there, so every read of the hub fails.
    let family = family(
        "postgresql://gobby_test@127.0.0.1:1/gobby_test",
        home.path(),
    )?;
    let save = "/api/config/prompts/synthetic/prompt";
    for (method, path, body, status, level, message) in [
        (
            Method::POST,
            PREVIEW,
            r#"{"command": "pytest", "config": {"\ud800": 1}}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            Level::ERROR,
            "failed to preview validation detection: a lone surrogate has no UTF-8 form",
        ),
        (
            Method::POST,
            PREVIEW,
            r#"{"command": "pytest"}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            Level::ERROR,
            "failed to preview validation detection: \
             the Gobby PostgreSQL hub at 127.0.0.1:1/gobby_test is unavailable",
        ),
        (
            Method::GET,
            "/api/config/effective",
            "",
            StatusCode::INTERNAL_SERVER_ERROR,
            Level::ERROR,
            "config active state read failed: \
             the Gobby PostgreSQL hub at 127.0.0.1:1/gobby_test is unavailable",
        ),
        (
            Method::PUT,
            save,
            r#"{"content": NaN}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            Level::ERROR,
            "a refused prompt save body does not render",
        ),
        (
            Method::PUT,
            save,
            r#"{"content": "Body", "variables": {"v": NaN}}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            Level::WARN,
            "refused a prompt save: `variables` holds a value PostgreSQL cannot store",
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(CONTENT_TYPE, "application/json")
            .extension(api_key_admission())
            .body(Body::from(body))?;
        let (answered, refused) = answer(&family, request).await;
        assert_eq!(answered, status, "{path} {body}: {refused}");
        assert_eq!(
            std::mem::take(&mut *records.lock().expect("no holder panics")),
            [("gobby.runtime".to_owned(), level, message.to_owned())],
            "{path} {body}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn config_unavailable_503() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let family = family(&db.url, home.path())?;
        // Another deployment's state is not this one's.
        db.publish(&deployment_token(other.path()), &active_values())
            .await?;

        assert!(
            serves_to(&family, api_key_admission())?,
            "the family does not serve a preview before a configuration is published"
        );

        let starting = (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": {
                    "code": "runtime_unavailable",
                    "message": "Configuration runtime is still starting",
                    "path": [],
                    "retryable": true,
                },
            }),
        );
        for body in [
            r#"{"command": "synthetic-check src"}"#,
            r#"{"command": "synthetic-check src", "config": null}"#,
            r#"{"command": ""}"#,
        ] {
            assert_eq!(preview(&family, body).await?, starting, "{body}");
        }
        let effective = Request::builder()
            .uri("/api/config/effective")
            .extension(api_key_admission())
            .body(Body::empty())?;
        assert_eq!(answer(&family, effective).await, starting);
        Ok(())
    })
    .await
}
