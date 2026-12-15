//! Native prompt routes: `GET /api/config/prompts`, and `GET`, `PUT` and `DELETE` on
//! `/api/config/prompts/{*path}`. The answers are Python's
//! (`src/gobby/servers/routes/configuration_prompts.py` over
//! `src/gobby/storage/prompts.py`), except that a save takes a JSON contract: omitted
//! fields inherit from the existing override, else the effective record, and
//! frontmatter-led content is refused.
//!
//! Every case builds its family from an empty working directory, so the daemon
//! project resolves to none and an inserted override is `global`.

use super::common::{TestDb, api_key_admission, call, claims, database_case, family, json_body};
use anyhow::Result;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::RuntimeFamily;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const FRONTMATTER_REFUSAL: &str = "Prompt content must not start with frontmatter; send description, version and variables as JSON fields";

/// One seeded `prompts` row.
struct Row<'a> {
    name: &'a str,
    scope: &'a str,
    description: &'a str,
    content: &'a str,
    version: &'a str,
    variables: Option<Value>,
    enabled: bool,
}

impl<'a> Row<'a> {
    fn new(name: &'a str, scope: &'a str, description: &'a str, content: &'a str) -> Self {
        Self {
            name,
            scope,
            description,
            content,
            version: "1.0",
            variables: None,
            enabled: true,
        }
    }
}

/// An override row as stored: description, content, version, variables, scope and
/// project id.
#[derive(Debug, PartialEq)]
struct Stored {
    description: String,
    content: String,
    version: Option<String>,
    variables: Option<Value>,
    scope: String,
    project_id: Option<String>,
}

/// A client on the case's schema, for seeding and reading rows behind the routes.
async fn hub(db: &TestDb) -> Result<Client> {
    let (client, connection) = tokio_postgres::connect(&db.url, NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

async fn seed(client: &Client, row: Row<'_>) -> Result<()> {
    client
        .execute(
            "INSERT INTO prompts (id, name, description, content, version, variables, scope, enabled) \
             VALUES ($1, $2, $3, $4, $5, $6::text::jsonb, $7, $8)",
            &[
                &Uuid::new_v4(),
                &row.name,
                &row.description,
                &row.content,
                &row.version,
                &row.variables.map(|variables| variables.to_string()),
                &row.scope,
                &row.enabled,
            ],
        )
        .await?;
    Ok(())
}

/// Every non-bundled row stored for `name`.
async fn overrides(client: &Client, name: &str) -> Result<Vec<Stored>> {
    let rows = client
        .query(
            "SELECT description, content, version, variables::text, scope, project_id::text \
             FROM prompts WHERE name = $1 AND scope <> 'bundled' ORDER BY scope",
            &[&name],
        )
        .await?;
    rows.iter()
        .map(|row| -> Result<Stored> {
            let variables: Option<String> = row.try_get(3)?;
            Ok(Stored {
                description: row.try_get(0)?,
                content: row.try_get(1)?,
                version: row.try_get(2)?,
                variables: variables
                    .map(|text| serde_json::from_str(&text))
                    .transpose()?,
                scope: row.try_get(4)?,
                project_id: row.try_get(5)?,
            })
        })
        .collect()
}

async fn bundled_contents(client: &Client, name: &str) -> Result<Vec<String>> {
    let rows = client
        .query(
            "SELECT content FROM prompts WHERE name = $1 AND scope = 'bundled'",
            &[&name],
        )
        .await?;
    rows.iter()
        .map(|row| -> Result<String> { Ok(row.try_get(0)?) })
        .collect()
}

/// The family with no daemon project: built from an empty working directory, which
/// the returned guard keeps alive for the case.
fn projectless_family(
    db: &TestDb,
) -> Result<(tempfile::TempDir, tempfile::TempDir, RuntimeFamily)> {
    let cwd = tempfile::tempdir()?;
    std::env::set_current_dir(cwd.path())?;
    let home = tempfile::tempdir()?;
    let family = family(&db.url, home.path())?;
    Ok((cwd, home, family))
}

fn prompt_request(method: Method, uri: &str, body: Option<&Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(api_key_admission());
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    }
    .expect("static prompt request is valid")
}

async fn send(
    family: &RuntimeFamily,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let response = call(family, prompt_request(method, uri, body)).await;
    let status = response.status();
    (status, json_body(response).await)
}

#[tokio::test]
async fn list_orders_as_python() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed(&client, Row::new("zeta/beta", "bundled", "Bundled beta", "b")).await?;
        seed(&client, Row::new("zeta/beta", "global", "Global beta", "g")).await?;
        seed(&client, Row::new("alpha/one", "bundled", "Alpha one", "a")).await?;
        seed(&client, Row::new("alpha/two", "global", "Global two", "t")).await?;
        seed(&client, Row::new("alphabet", "bundled", "Alphabet", "ab")).await?;
        seed(&client, Row::new("plain", "bundled", "Plain", "p")).await?;
        seed(
            &client,
            Row {
                enabled: false,
                ..Row::new("alpha/off", "bundled", "Disabled", "o")
            },
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let listed = send(&family, Method::GET, "/api/config/prompts", None).await;
        // Python sorts names by code point after the SQL page, so "alpha/two" precedes
        // "alphabet" whatever the collation; an overridden name keeps its first row's
        // (the bundled row's) description.
        assert_eq!(
            listed,
            (
                StatusCode::OK,
                json!({
                    "prompts": [
                        {"path": "alpha/one", "description": "Alpha one", "category": "alpha", "source": "bundled", "has_override": false},
                        {"path": "alpha/two", "description": "Global two", "category": "alpha", "source": "overridden", "has_override": true},
                        {"path": "alphabet", "description": "Alphabet", "category": "general", "source": "bundled", "has_override": false},
                        {"path": "plain", "description": "Plain", "category": "general", "source": "bundled", "has_override": false},
                        {"path": "zeta/beta", "description": "Bundled beta", "category": "zeta", "source": "overridden", "has_override": true},
                    ],
                    "categories": {"alpha": 2, "general": 2, "zeta": 1},
                    "total": 5,
                    "limit": 500,
                    "offset": 0,
                    "count": 5,
                }),
            )
        );

        let (status, capped) = send(
            &family,
            Method::GET,
            "/api/config/prompts?limit=5000&offset=1",
            None,
        )
        .await;
        assert_eq!(
            (status, &capped["limit"], &capped["offset"], &capped["total"], &capped["count"]),
            (StatusCode::OK, &json!(1000), &json!(1), &json!(5), &json!(4))
        );

        // The prompt rows serve API-key and unconfined browser callers only.
        let browser = Caller::Browser {
            user_id: "user-1".into(),
        };
        let mut served = Vec::new();
        for (method, uri) in [
            (Method::GET, "/api/config/prompts"),
            (Method::GET, "/api/config/prompts/area%2Fx"),
            (Method::PUT, "/api/config/prompts/area%2Fx"),
            (Method::DELETE, "/api/config/prompts/area%2Fx"),
        ] {
            for (label, admission) in [
                ("api_key", api_key_admission()),
                ("browser", Admission::Admitted(browser.clone())),
                ("unauthenticated", Admission::Unauthenticated),
            ] {
                let (mut parts, ()) = Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .body(())?
                    .into_parts();
                parts.extensions.insert(admission);
                served.push((format!("{method} {uri} {label}"), claims(&family, &parts)));
            }
        }
        let expected: Vec<(String, bool)> = served
            .iter()
            .map(|(label, _)| (label.clone(), !label.ends_with("unauthenticated")))
            .collect();
        assert_eq!(served, expected);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn detail_override_then_bundled() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let variables = json!({
            "name": {"type": "str", "required": true},
            "tone": null,
            "count": 3,
        });
        seed(
            &client,
            Row {
                variables: Some(variables.clone()),
                ..Row::new("area/greeting", "bundled", "Bundled", "Bundled body")
            },
        )
        .await?;
        seed(
            &client,
            Row {
                variables: Some(variables),
                ..Row::new("area/greeting", "global", "Override desc", "Override body")
            },
        )
        .await?;
        seed(
            &client,
            Row::new("area/only", "bundled", "Only", "Only bundled"),
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let overridden = send(
            &family,
            Method::GET,
            "/api/config/prompts/area%2Fgreeting",
            None,
        )
        .await;
        assert_eq!(
            overridden,
            (
                StatusCode::OK,
                json!({
                    "path": "area/greeting",
                    "description": "Override desc",
                    "content": "Override body",
                    "source": "overridden",
                    "has_override": true,
                    "bundled_content": "Bundled body",
                    "variables": {
                        "name": {"type": "str", "required": true, "default": null},
                        "tone": {"type": "str", "required": false, "default": null},
                        "count": {"type": "str", "required": false, "default": 3},
                    },
                }),
            )
        );

        let bundled = send(&family, Method::GET, "/api/config/prompts/area/only", None).await;
        assert_eq!(
            bundled,
            (
                StatusCode::OK,
                json!({
                    "path": "area/only",
                    "description": "Only",
                    "content": "Only bundled",
                    "source": "bundled",
                    "has_override": false,
                    "bundled_content": null,
                    "variables": {},
                }),
            )
        );

        let missing = send(
            &family,
            Method::GET,
            "/api/config/prompts/area%2Fabsent",
            None,
        )
        .await;
        assert_eq!(
            missing,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": "Prompt 'area/absent' not found"})
            )
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn json_save_inherits_omitted_fields() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let kept_variables = json!({"who": {"type": "str", "default": "x"}});
        seed(
            &client,
            Row {
                version: "1.0",
                ..Row::new("area/kept", "bundled", "Bundled kept", "Bundled")
            },
        )
        .await?;
        seed(
            &client,
            Row {
                version: "2.0",
                variables: Some(kept_variables.clone()),
                ..Row::new("area/kept", "global", "Kept", "Old")
            },
        )
        .await?;
        let fresh_variables = json!({"n": {"type": "int", "default": 1}});
        seed(
            &client,
            Row {
                version: "3.1",
                variables: Some(fresh_variables.clone()),
                ..Row::new("area/fresh", "bundled", "Fresh", "Bundled fresh")
            },
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let ok = (StatusCode::OK, json!({"ok": true}));

        // A UI-style body-only save over an existing override keeps its metadata.
        let saved = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Fkept",
            Some(&json!({"content": "  New body \n"})),
        )
        .await;
        assert_eq!(saved, ok);
        assert_eq!(
            overrides(&client, "area/kept").await?,
            [Stored {
                description: "Kept".into(),
                content: "New body".into(),
                version: Some("2.0".into()),
                variables: Some(kept_variables),
                scope: "global".into(),
                project_id: None,
            }]
        );

        // A present field replaces, explicit null clears, unknown members are ignored.
        let replaced = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Fkept",
            Some(&json!({"content": "Next", "description": "Changed", "variables": null, "unknown": 1})),
        )
        .await;
        assert_eq!(replaced, ok);
        assert_eq!(
            overrides(&client, "area/kept").await?,
            [Stored {
                description: "Changed".into(),
                content: "Next".into(),
                version: Some("2.0".into()),
                variables: None,
                scope: "global".into(),
                project_id: None,
            }]
        );

        // With no override, the effective (bundled) record supplies the metadata and
        // the new override is global, since the daemon has no project.
        let created = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area/fresh",
            Some(&json!({"content": "Override"})),
        )
        .await;
        assert_eq!(created, ok);
        assert_eq!(
            overrides(&client, "area/fresh").await?,
            [Stored {
                description: "Fresh".into(),
                content: "Override".into(),
                version: Some("3.1".into()),
                variables: Some(fresh_variables),
                scope: "global".into(),
                project_id: None,
            }]
        );
        assert_eq!(bundled_contents(&client, "area/fresh").await?, ["Bundled fresh"]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn frontmatter_led_content_is_400() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed(
            &client,
            Row::new("area/fm", "bundled", "Bundled", "Bundled body"),
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let refused = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Ffm",
            Some(&json!({"content": "---\ndescription: Sneaky\n---\nBody"})),
        )
        .await;
        assert_eq!(
            refused,
            (
                StatusCode::BAD_REQUEST,
                json!({"detail": FRONTMATTER_REFUSAL})
            )
        );
        assert_eq!(overrides(&client, "area/fm").await?, []);

        // Frontmatter detection is Python's raw `startswith("---")`, so a block behind leading
        // whitespace is body text, saved stripped.
        let indented = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Ffm",
            Some(&json!({"content": " ---\ndescription: Text\n---\nBody"})),
        )
        .await;
        assert_eq!(indented, (StatusCode::OK, json!({"ok": true})));
        assert_eq!(
            overrides(&client, "area/fm").await?,
            [Stored {
                description: "Bundled".into(),
                content: "---\ndescription: Text\n---\nBody".into(),
                version: Some("1.0".into()),
                variables: None,
                scope: "global".into(),
                project_id: None,
            }]
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn empty_content_is_400() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed(&client, Row::new("area/empty", "global", "Kept", "Keep me")).await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let refused = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Fempty",
            Some(&json!({"content": "  \n\t "})),
        )
        .await;
        assert_eq!(
            refused,
            (
                StatusCode::BAD_REQUEST,
                json!({"detail": "Prompt content must not be empty"})
            )
        );
        assert_eq!(
            overrides(&client, "area/empty").await?,
            [Stored {
                description: "Kept".into(),
                content: "Keep me".into(),
                version: Some("1.0".into()),
                variables: None,
                scope: "global".into(),
                project_id: None,
            }]
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn reset_missing_is_404() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed(
            &client,
            Row::new("area/reset", "bundled", "Bundled", "Bundled body"),
        )
        .await?;
        seed(
            &client,
            Row::new("area/edited", "bundled", "Bundled", "Bundled body"),
        )
        .await?;
        seed(
            &client,
            Row::new("area/edited", "global", "Mine", "My body"),
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let missing = send(
            &family,
            Method::DELETE,
            "/api/config/prompts/area%2Freset",
            None,
        )
        .await;
        assert_eq!(
            missing,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": "No override for 'area/reset'"})
            )
        );
        assert_eq!(
            bundled_contents(&client, "area/reset").await?,
            ["Bundled body"]
        );

        let reset = send(
            &family,
            Method::DELETE,
            "/api/config/prompts/area%2Fedited",
            None,
        )
        .await;
        assert_eq!(reset, (StatusCode::OK, json!({"ok": true})));
        assert_eq!(overrides(&client, "area/edited").await?, []);
        assert_eq!(
            bundled_contents(&client, "area/edited").await?,
            ["Bundled body"]
        );

        let again = send(
            &family,
            Method::DELETE,
            "/api/config/prompts/area%2Fedited",
            None,
        )
        .await;
        assert_eq!(
            again,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": "No override for 'area/edited'"})
            )
        );
        Ok(())
    })
    .await
}

/// Python's pool loader hands a jsonb container on as text but a jsonb scalar on
/// decoded, and `PromptRecord.from_row` then runs `json.loads` on any truthy value.
/// So a falsy scalar reads as no variables, a string holding JSON decodes to what it
/// holds, and a truthy number fails every route that reads the row with Python's 500.
#[tokio::test]
async fn scalar_variables_rows_read_as_python() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let held = json!({"who": {"type": "str"}});
        seed(
            &client,
            Row {
                variables: Some(Value::String(held.to_string())),
                ..Row::new("area/text", "global", "Text", "Text body")
            },
        )
        .await?;
        seed(
            &client,
            Row {
                variables: Some(json!(0)),
                ..Row::new("area/zero", "global", "Zero", "Zero body")
            },
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let ok = (StatusCode::OK, json!({"ok": true}));
        let failed = (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Internal server error"}),
        );

        let (status, listed) = send(&family, Method::GET, "/api/config/prompts", None).await;
        assert_eq!((status, &listed["total"]), (StatusCode::OK, &json!(2)));

        let text = send(
            &family,
            Method::GET,
            "/api/config/prompts/area%2Ftext",
            None,
        )
        .await;
        assert_eq!(
            text,
            (
                StatusCode::OK,
                json!({
                    "path": "area/text",
                    "description": "Text",
                    "content": "Text body",
                    "source": "overridden",
                    "has_override": true,
                    "bundled_content": null,
                    "variables": {"who": {"type": "str", "required": false, "default": null}},
                }),
            )
        );
        let (status, zero) = send(
            &family,
            Method::GET,
            "/api/config/prompts/area%2Fzero",
            None,
        )
        .await;
        assert_eq!((status, &zero["variables"]), (StatusCode::OK, &json!({})));

        // A body-only save inherits the decoded variables and stores them as an object.
        let saved = send(
            &family,
            Method::PUT,
            "/api/config/prompts/area%2Ftext",
            Some(&json!({"content": "New text"})),
        )
        .await;
        assert_eq!(saved, ok);
        assert_eq!(
            overrides(&client, "area/text").await?,
            [Stored {
                description: "Text".into(),
                content: "New text".into(),
                version: Some("1.0".into()),
                variables: Some(held),
                scope: "global".into(),
                project_id: None,
            }]
        );
        let reset = send(
            &family,
            Method::DELETE,
            "/api/config/prompts/area%2Fzero",
            None,
        )
        .await;
        assert_eq!(reset, ok);

        // `json.loads` of a truthy number raises, so every route reading the row fails.
        seed(
            &client,
            Row {
                variables: Some(json!(5)),
                ..Row::new("area/number", "global", "Number", "Number body")
            },
        )
        .await?;
        let body = json!({"content": "Other"});
        let mut answers = Vec::new();
        for (method, uri, body) in [
            (Method::GET, "/api/config/prompts", None),
            (Method::GET, "/api/config/prompts/area%2Fnumber", None),
            (
                Method::PUT,
                "/api/config/prompts/area%2Fnumber",
                Some(&body),
            ),
            (Method::DELETE, "/api/config/prompts/area%2Fnumber", None),
        ] {
            let label = format!("{method} {uri}");
            answers.push((label, send(&family, method, uri, body).await));
        }
        let expected: Vec<_> = answers
            .iter()
            .map(|(label, _)| (label.clone(), failed.clone()))
            .collect();
        assert_eq!(answers, expected);
        // Neither the failed save nor the failed reset changed the row.
        assert_eq!(
            overrides(&client, "area/number").await?,
            [Stored {
                description: "Number".into(),
                content: "Number body".into(),
                version: Some("1.0".into()),
                variables: Some(json!(5)),
                scope: "global".into(),
                project_id: None,
            }]
        );
        Ok(())
    })
    .await
}

/// Seeds a global override `name` whose variables column is the jsonb `text`.
async fn seed_variables(client: &Client, name: &str, text: &str) -> Result<()> {
    client
        .execute(
            "INSERT INTO prompts (id, name, description, content, version, variables, scope) \
             VALUES ($1, $2, $2, 'Body', '1.0', $3::text::jsonb, 'global')",
            &[&Uuid::new_v4(), &name, &text],
        )
        .await?;
    Ok(())
}

/// A route's status and body text.
async fn send_text(
    family: &RuntimeFamily,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, String)> {
    let response = call(family, prompt_request(method, uri, body)).await;
    let status = response.status();
    let bytes = response.into_body().collect().await?.to_bytes();
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

fn prompt_uri(name: &str) -> String {
    format!("/api/config/prompts/{}", name.replace('/', "%2F"))
}

/// Python's detail body for a seeded override with these rendered variables.
fn detail_text(name: &str, variables: &str) -> String {
    format!(
        r#"{{"path":"{name}","description":"{name}","content":"Body","source":"overridden","has_override":true,"bundled_content":null,"variables":{variables}}}"#
    )
}

/// `PromptRecord.from_row` decodes what `json.loads` accepts beyond strict JSON: the
/// `NaN`, `Infinity` and `-Infinity` literals, a float beyond the double range (as an
/// infinity), a lone surrogate escape, and integers of up to 4,300 digits. The pool
/// loader re-dumps a container with sorted keys first. Every route then answers as
/// Python's: the list, a save with explicit variables and a reset 200. Detail renders
/// with Starlette's `allow_nan=False` into UTF-8, so it fails when a non-finite float or
/// a lone surrogate reaches the body. A body-only save fails when the inherited
/// variables have no jsonb form (`json.dumps` writes `NaN`, `Infinity` or the escape).
/// What `json.loads` refuses fails every route. Expectations are Python's own, from
/// the loader, `from_row`, `_normalize_variable_spec` and `JSONResponse` over the same
/// column texts.
#[tokio::test]
async fn python_decodable_variables_rows_read_as_python() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let digits = format!("1{}", "0".repeat(4299));
        let wide = "100000000000000000000000000000";
        let rows: Vec<(&str, String)> = vec![
            ("area/nan", json!("NaN").to_string()),
            ("area/infinity", json!(" Infinity ").to_string()),
            ("area/negative", json!("-Infinity").to_string()),
            ("area/overflow", json!("1.0e400").to_string()),
            ("area/underflow", json!("1e-400").to_string()),
            ("area/nested", json!(r#"{"a": {"default": NaN}}"#).to_string()),
            (
                "area/dropped",
                json!(r#"{"a": {"type": "int", "note": Infinity}}"#).to_string(),
            ),
            ("area/surrogate", json!(r#""\ud800""#).to_string()),
            ("area/surrogate-key", json!(r#"{"\ud800": null}"#).to_string()),
            (
                "area/repeated",
                json!(r#"{"b": 1, "a": {"required": true}, "b": 3}"#).to_string(),
            ),
            ("area/digits", json!(digits).to_string()),
            (
                "area/wide",
                format!(r#"{{"z": {{"default": {wide}}}, "a": null}}"#),
            ),
            (
                "area/huge",
                format!(r#"{{"x": {{"default": 1{}.5}}}}"#, "0".repeat(400)),
            ),
        ];
        for (name, text) in &rows {
            seed_variables(&client, name, text).await?;
        }
        let (_cwd, _home, family) = projectless_family(db)?;
        let failed = (
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"Internal server error"}"#.to_owned(),
        );
        let ok = (StatusCode::OK, r#"{"ok":true}"#.to_owned());

        let (status, listed) = send(&family, Method::GET, "/api/config/prompts", None).await;
        assert_eq!((status, &listed["total"]), (StatusCode::OK, &json!(rows.len())));

        let rendered = |name: &str, variables: &str| (StatusCode::OK, detail_text(name, variables));
        let mut details = Vec::new();
        for (name, _) in &rows {
            details.push((
                *name,
                send_text(&family, Method::GET, &prompt_uri(name), None).await?,
            ));
        }
        let expected = vec![
            ("area/nan", failed.clone()),
            ("area/infinity", failed.clone()),
            ("area/negative", failed.clone()),
            ("area/overflow", failed.clone()),
            ("area/underflow", rendered("area/underflow", "{}")),
            ("area/nested", failed.clone()),
            (
                "area/dropped",
                rendered(
                    "area/dropped",
                    r#"{"a":{"type":"int","required":false,"default":null}}"#,
                ),
            ),
            ("area/surrogate", failed.clone()),
            ("area/surrogate-key", failed.clone()),
            (
                "area/repeated",
                rendered(
                    "area/repeated",
                    r#"{"b":{"type":"str","required":false,"default":3},"a":{"type":"str","required":true,"default":null}}"#,
                ),
            ),
            ("area/digits", failed.clone()),
            (
                "area/wide",
                rendered(
                    "area/wide",
                    &format!(
                        r#"{{"a":{{"type":"str","required":false,"default":null}},"z":{{"type":"str","required":false,"default":{wide}}}}}"#
                    ),
                ),
            ),
            ("area/huge", failed.clone()),
        ];
        assert_eq!(details, expected);

        // A body-only save inherits; a value with no jsonb form fails and leaves the row.
        let body_only = json!({"content": "Kept"});
        let mut saves = Vec::new();
        for (name, _) in &rows {
            let answer =
                send_text(&family, Method::PUT, &prompt_uri(name), Some(&body_only)).await?;
            saves.push((*name, answer.0));
        }
        let saved_names = [
            "area/underflow",
            "area/repeated",
            "area/digits",
            "area/wide",
        ];
        let expected_saves: Vec<_> = rows
            .iter()
            .map(|(name, _)| {
                let status = if saved_names.contains(name) {
                    StatusCode::OK
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                (*name, status)
            })
            .collect();
        assert_eq!(saves, expected_saves);
        let stored = client
            .query(
                "SELECT name, content, variables::text FROM prompts ORDER BY name",
                &[],
            )
            .await?;
        let stored: Vec<(String, String, Option<String>)> = stored
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<Result<_>>()?;
        let mut expected_stored: Vec<(String, String, Option<String>)> = rows
            .iter()
            .map(|(name, text)| {
                let saved = saved_names.contains(name);
                let content = if saved { "Kept" } else { "Body" };
                let variables = match *name {
                    "area/underflow" => None,
                    "area/repeated" => Some(r#"{"a": {"required": true}, "b": 3}"#.to_owned()),
                    "area/digits" => Some(digits.clone()),
                    "area/wide" => Some(format!(r#"{{"a": null, "z": {{"default": {wide}}}}}"#)),
                    _ => Some(text.clone()),
                };
                ((*name).to_owned(), content.to_owned(), variables)
            })
            .collect();
        expected_stored.sort();
        assert_eq!(stored, expected_stored);

        // A save with explicit variables reads the override and replaces them.
        client.execute("DELETE FROM prompts", &[]).await?;
        for (name, text) in &rows {
            seed_variables(&client, name, text).await?;
        }
        let explicit = json!({"content": "New", "variables": {"v": null}});
        let mut answers = Vec::new();
        for (name, _) in &rows {
            answers.push((
                *name,
                send_text(&family, Method::PUT, &prompt_uri(name), Some(&explicit)).await?,
            ));
        }
        let all_ok: Vec<_> = rows.iter().map(|(name, _)| (*name, ok.clone())).collect();
        assert_eq!(answers, all_ok);

        // Reset reads the override before deleting it.
        client.execute("DELETE FROM prompts", &[]).await?;
        for (name, text) in &rows {
            seed_variables(&client, name, text).await?;
        }
        let mut resets = Vec::new();
        for (name, _) in &rows {
            resets.push((
                *name,
                send_text(&family, Method::DELETE, &prompt_uri(name), None).await?,
            ));
        }
        assert_eq!(resets, all_ok);
        let left: i64 = client
            .query_one("SELECT COUNT(*) FROM prompts", &[])
            .await?
            .try_get(0)?;
        assert_eq!(left, 0);

        // `json.loads` refuses `-NaN` and an integer past 4,300 digits, in a string or
        // a container, so every route reading such a row fails.
        let refused = [
            ("area/minus-nan", json!("-NaN").to_string()),
            ("area/long", json!(format!("1{}", "0".repeat(4300))).to_string()),
            ("area/long-member", format!(r#"{{"x": 1{}}}"#, "0".repeat(4300))),
        ];
        for (name, text) in &refused {
            seed_variables(&client, name, text).await?;
        }
        let mut answers = vec![(
            "list".to_owned(),
            send_text(&family, Method::GET, "/api/config/prompts", None).await?,
        )];
        for (name, _) in &refused {
            for (method, body) in [
                (Method::GET, None),
                (Method::PUT, Some(&explicit)),
                (Method::DELETE, None),
            ] {
                let label = format!("{method} {name}");
                answers.push((
                    label,
                    send_text(&family, method, &prompt_uri(name), body).await?,
                ));
            }
        }
        let expected: Vec<_> = answers
            .iter()
            .map(|(label, _)| (label.clone(), failed.clone()))
            .collect();
        assert_eq!(answers, expected);
        Ok(())
    })
    .await
}

fn nested_arrays(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

fn nested_objects(depth: usize) -> String {
    format!("{}{{}}{}", r#"{"a": "#.repeat(depth), "}".repeat(depth))
}

/// A route's status and body text for a body sent exactly as written, so an integer
/// wider than 64 bits reaches the route with all its digits and bytes that are not
/// UTF-8 reach it as they are.
async fn send_raw(
    family: &RuntimeFamily,
    method: Method,
    uri: &str,
    body: impl AsRef<[u8]>,
) -> Result<(StatusCode, String)> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .extension(api_key_admission())
        .header("content-type", "application/json")
        .body(Body::from(body.as_ref().to_vec()))?;
    let response = call(family, request).await;
    let status = response.status();
    let bytes = response.into_body().collect().await?.to_bytes();
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

/// The stored `variables::text` of the non-bundled row `name`, as PostgreSQL prints
/// it, shortened to its length past 4,096 characters to keep a failure readable.
async fn stored_variables(client: &Client, name: &str) -> Result<String> {
    let rows = client
        .query(
            "SELECT variables::text FROM prompts WHERE name = $1 AND scope <> 'bundled'",
            &[&name],
        )
        .await?;
    let texts: Vec<Option<String>> = rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    Ok(match texts.as_slice() {
        [Some(text)] if text.len() > 4096 => format!("{} characters", text.len()),
        [Some(text)] => text.clone(),
        [None] => "NULL".to_owned(),
        other => format!("{} rows", other.len()),
    })
}

/// One answer as `<status> <body>`.
fn answer((status, body): (StatusCode, String)) -> String {
    format!("{} {body}", status.as_u16())
}

/// Python reads a variables column nested far deeper than 256 levels: `json.loads`
/// is bounded only by the C stack, which on Python 3.14 takes `[` nested 10,000 levels
/// inside a jsonb string, and a jsonb container nested 500 levels that the pool loader
/// re-dumps. So the list, a save with explicit variables and a reset answer 200 on
/// such rows. Detail answers 200 where the variables are an object, rendering a default
/// nested 500 levels in full, and 500 where they are an array, which has no `items()`.
/// Python's render converts the body recursively first, so a default nested near a
/// thousand levels fails there; the native render has no such limit.
#[tokio::test]
async fn deeply_nested_variables_rows_read_as_python() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let rows: Vec<(&str, String)> = vec![
            ("area/deep-arrays", json!(nested_arrays(10_000)).to_string()),
            (
                "area/deep-objects",
                json!(nested_objects(10_000)).to_string(),
            ),
            (
                "area/deep-default",
                format!(r#"{{"v": {{"default": {}}}}}"#, nested_arrays(500)),
            ),
        ];
        for (name, text) in &rows {
            seed_variables(&client, name, text).await?;
        }
        let (_cwd, _home, family) = projectless_family(db)?;
        let ok = r#"200 {"ok":true}"#.to_owned();
        let mut answers = Vec::new();

        let (status, listed) = send_text(&family, Method::GET, "/api/config/prompts", None).await?;
        let listed: Value = serde_json::from_str(&listed)?;
        answers.push((
            "list".to_owned(),
            format!("{} {}", status.as_u16(), listed["total"]),
        ));
        for (name, _) in &rows {
            answers.push((
                format!("GET {name}"),
                answer(send_text(&family, Method::GET, &prompt_uri(name), None).await?),
            ));
        }
        let explicit = json!({"content": "New", "variables": {"v": null}});
        for (name, _) in &rows {
            answers.push((
                format!("PUT {name}"),
                answer(send_text(&family, Method::PUT, &prompt_uri(name), Some(&explicit)).await?),
            ));
            answers.push((
                format!("stored {name}"),
                stored_variables(&client, name).await?,
            ));
        }
        client.execute("DELETE FROM prompts", &[]).await?;
        for (name, text) in &rows {
            seed_variables(&client, name, text).await?;
        }
        for (name, _) in &rows {
            answers.push((
                format!("DELETE {name}"),
                answer(send_text(&family, Method::DELETE, &prompt_uri(name), None).await?),
            ));
        }
        let left: i64 = client
            .query_one("SELECT COUNT(*) FROM prompts", &[])
            .await?
            .try_get(0)?;
        answers.push(("left".to_owned(), left.to_string()));

        let rendered =
            |name: &str, variables: &str| format!("200 {}", detail_text(name, variables));
        let expected: Vec<(String, String)> = vec![
            ("list".into(), "200 3".into()),
            (
                "GET area/deep-arrays".into(),
                r#"500 {"detail":"Internal server error"}"#.into(),
            ),
            (
                "GET area/deep-objects".into(),
                rendered(
                    "area/deep-objects",
                    r#"{"a":{"type":"str","required":false,"default":null}}"#,
                ),
            ),
            (
                "GET area/deep-default".into(),
                rendered(
                    "area/deep-default",
                    &format!(
                        r#"{{"v":{{"type":"str","required":false,"default":{}}}}}"#,
                        nested_arrays(500)
                    ),
                ),
            ),
            ("PUT area/deep-arrays".into(), ok.clone()),
            ("stored area/deep-arrays".into(), r#"{"v": null}"#.into()),
            ("PUT area/deep-objects".into(), ok.clone()),
            ("stored area/deep-objects".into(), r#"{"v": null}"#.into()),
            ("PUT area/deep-default".into(), ok.clone()),
            ("stored area/deep-default".into(), r#"{"v": null}"#.into()),
            ("DELETE area/deep-arrays".into(), ok.clone()),
            ("DELETE area/deep-objects".into(), ok.clone()),
            ("DELETE area/deep-default".into(), ok),
            ("left".into(), "0".into()),
        ];
        assert_eq!(answers, expected);
        Ok(())
    })
    .await
}

/// A save whose explicit variables nest 300 levels deep stores them as written and
/// detail renders them, as Python's save of the same variables in frontmatter does
/// (its YAML reader takes them to 490 levels on Python 3.14).
#[tokio::test]
async fn explicit_save_takes_deeply_nested_variables() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let deep = nested_arrays(300);
        let body = format!(r#"{{"content":"Body","variables":{{"v":{{"default":{deep}}}}}}}"#);
        let name = "area/deep-save";

        let answers = vec![
            (
                "PUT".to_owned(),
                answer(send_raw(&family, Method::PUT, &prompt_uri(name), &body).await?),
            ),
            ("stored".to_owned(), stored_variables(&client, name).await?),
            (
                "GET".to_owned(),
                answer(send_text(&family, Method::GET, &prompt_uri(name), None).await?),
            ),
        ];
        let expected = vec![
            ("PUT".to_owned(), r#"200 {"ok":true}"#.to_owned()),
            (
                "stored".to_owned(),
                format!(r#"{{"v": {{"default": {deep}}}}}"#),
            ),
            (
                "GET".to_owned(),
                format!(
                    "200 {}",
                    detail_text(
                        name,
                        &format!(r#"{{"v":{{"type":"str","required":false,"default":{deep}}}}}"#)
                    )
                    .replace(r#""description":"area/deep-save""#, r#""description":"""#)
                ),
            ),
        ];
        assert_eq!(answers, expected);
        Ok(())
    })
    .await
}

/// Python answers 500 one level past its recursion limit: on Python 3.14 its YAML reader
/// refuses a saved default nested 491 levels, and its detail render one nested 965. Both
/// routes answer 200 here, with every level stored and rendered.
#[tokio::test]
async fn variables_nested_past_pythons_recursion_limit_save_and_render() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let variables = |levels| format!(r#"{{"v": {{"default": {}}}}}"#, nested_arrays(levels));
        let saved = "area/past-save";
        let seeded = "area/past-detail";
        seed_variables(&client, seeded, &variables(965)).await?;
        let body = format!(r#"{{"content":"Body","variables":{}}}"#, variables(491));

        let put = answer(send_raw(&family, Method::PUT, &prompt_uri(saved), &body).await?);
        assert_eq!(put, r#"200 {"ok":true}"#);
        assert_eq!(stored_variables(&client, saved).await?, variables(491));
        let detail = answer(send_text(&family, Method::GET, &prompt_uri(seeded), None).await?);
        let rendered = format!(
            r#"{{"v":{{"type":"str","required":false,"default":{}}}}}"#,
            nested_arrays(965)
        );
        assert_eq!(detail, format!("200 {}", detail_text(seeded, &rendered)));
        Ok(())
    })
    .await
}

/// Python keeps an integer of any width: a save with explicit variables stores
/// `json.dumps` of the integer frontmatter read, and a body-only save stores
/// `json.dumps` of what `json.loads` read from the row, both with every digit, and
/// jsonb keeps them. Integers above `u64::MAX` and below `i64::MIN` round-trip exactly
/// through both saves and render in full in detail.
#[tokio::test]
async fn integers_wider_than_64_bits_round_trip_as_python_stores_them() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let big = "123456789012345678901234567890";
        let negative = "-98765432109876543210987654321";
        let column = format!(
            r#"{{"big": {{"default": {big}}}, "neg": {{"default": {negative}}}}}"#
        );
        seed_variables(&client, "area/inherit-container", &column).await?;
        seed_variables(
            &client,
            "area/inherit-held",
            &json!(column.clone()).to_string(),
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let ok = r#"200 {"ok":true}"#.to_owned();
        let mut answers = Vec::new();

        let body_only = json!({"content": "Kept"});
        for name in ["area/inherit-container", "area/inherit-held"] {
            answers.push((
                format!("PUT {name}"),
                answer(send_text(&family, Method::PUT, &prompt_uri(name), Some(&body_only)).await?),
            ));
            answers.push((format!("stored {name}"), stored_variables(&client, name).await?));
        }
        let name = "area/explicit-wide";
        let body = format!(
            r#"{{"content":"Body","variables":{{"big":{{"default":{big}}},"neg":{{"default":{negative}}}}}}}"#
        );
        answers.push((
            format!("PUT {name}"),
            answer(send_raw(&family, Method::PUT, &prompt_uri(name), &body).await?),
        ));
        answers.push((format!("stored {name}"), stored_variables(&client, name).await?));
        answers.push((
            format!("GET {name}"),
            answer(send_text(&family, Method::GET, &prompt_uri(name), None).await?),
        ));

        let rendered = format!(
            r#"{{"big":{{"type":"str","required":false,"default":{big}}},"neg":{{"type":"str","required":false,"default":{negative}}}}}"#
        );
        let expected: Vec<(String, String)> = vec![
            ("PUT area/inherit-container".into(), ok.clone()),
            ("stored area/inherit-container".into(), column.clone()),
            ("PUT area/inherit-held".into(), ok.clone()),
            ("stored area/inherit-held".into(), column.clone()),
            ("PUT area/explicit-wide".into(), ok),
            ("stored area/explicit-wide".into(), column),
            (
                "GET area/explicit-wide".into(),
                format!(
                    "200 {}",
                    detail_text(name, &rendered)
                        .replace(r#""description":"area/explicit-wide""#, r#""description":"""#)
                ),
            ),
        ];
        assert_eq!(answers, expected);
        Ok(())
    })
    .await
}

/// A save reads its body as FastAPI's `json.loads` of the request bytes does on Python
/// 3.14: an integer past 4,300 digits or bytes that do not decode are its 400, a body
/// in UTF-16 reads, and `NaN` in a member the save ignores is no refusal. A refusal of
/// the request model whose input holds `NaN` cannot render its 422, which is the global
/// 500. A lone surrogate in the content is Python's 500 too, since UTF-8 cannot encode it
/// to store it. A body without a JSON content type is not read, a 422. Nothing is stored
/// for any refusal.
#[tokio::test]
async fn save_bodies_answer_as_fastapi_reads_them() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let utf16: Vec<u8> =
            r#"{"content":"Body"}"#.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "area/digits",
                format!(r#"{{"content":"Body","n":1{}}}"#, "0".repeat(4300)).into_bytes(),
            ),
            ("area/invalid", b"{\"content\":\"\xff\"}".to_vec()),
            ("area/utf16", utf16),
            (
                "area/ignored-nan",
                br#"{"content":"Body","x":NaN}"#.to_vec(),
            ),
            ("area/nan-content", br#"{"content":NaN}"#.to_vec()),
            ("area/surrogate", br#"{"content":"Body\ud800"}"#.to_vec()),
        ];
        let mut answers = Vec::new();
        for (name, body) in &cases {
            answers.push((
                (*name).to_owned(),
                answer(send_raw(&family, Method::PUT, &prompt_uri(name), body).await?),
            ));
        }
        // Without a JSON content type FastAPI does not read the body.
        let unread = Request::builder()
            .method(Method::PUT)
            .uri(prompt_uri("area/no-content-type"))
            .extension(api_key_admission())
            .body(Body::from(r#"{"content":"Body"}"#))?;
        let response = call(&family, unread).await;
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        answers.push((
            "area/no-content-type".to_owned(),
            format!("{} {}", status.as_u16(), String::from_utf8(bytes.to_vec())?),
        ));
        let stored = client
            .query("SELECT name, content FROM prompts ORDER BY name", &[])
            .await?;
        let stored: Vec<(String, String)> = stored
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_>>()?;
        answers.push(("stored".to_owned(), format!("{stored:?}")));

        let unreadable = r#"400 {"detail":"There was an error parsing the body"}"#;
        let failed = r#"500 {"detail":"Internal server error"}"#;
        let ok = r#"200 {"ok":true}"#;
        let expected: Vec<(String, String)> = [
            ("area/digits", unreadable),
            ("area/invalid", unreadable),
            ("area/utf16", ok),
            ("area/ignored-nan", ok),
            (
                "area/nan-content",
                r#"500 {"status":"error","message":"Internal server error","error_logged":true}"#,
            ),
            ("area/surrogate", failed),
            (
                "area/no-content-type",
                r#"422 {"detail":"invalid prompt request"}"#,
            ),
            (
                "stored",
                r#"[("area/ignored-nan", "Body"), ("area/utf16", "Body")]"#,
            ),
        ]
        .into_iter()
        .map(|(label, answer)| (label.to_owned(), answer.to_owned()))
        .collect();
        assert_eq!(answers, expected);
        Ok(())
    })
    .await
}

/// Every prompts row as one line, its variables as PostgreSQL prints them and its update
/// time included.
async fn prompt_rows(client: &Client) -> Result<Vec<String>> {
    let rows = client
        .query(
            "SELECT concat_ws(' | ', name, scope, description, content, version, \
             coalesce(variables::text, 'NULL'), updated_at::text) \
             FROM prompts ORDER BY name, scope",
            &[],
        )
        .await?;
    rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
}

/// PostgreSQL stores no non-finite number, lone surrogate or U+0000. A save whose
/// `variables`, `description` or `version` holds one is refused as any other invalid body
/// is, before a row is read or written: the answer is the same without an override, with
/// one, and with one whose variables no route can read. Python's save reads none of these
/// members from the body and answers 200.
#[tokio::test]
async fn saves_refuse_body_members_postgres_cannot_store() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed_variables(&client, "area/kept", r#"{"v": {"default": 1}}"#).await?;
        seed_variables(&client, "area/unreadable", "5").await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let numbers = ["NaN", "Infinity", "-Infinity", "1e999", "-1e999"];
        let strings = [
            r#""\ud800""#,
            r#""a\udc00b""#,
            r#""\u0000""#,
            r#""a\u0000b""#,
        ];
        let mut members = Vec::new();
        for value in numbers.iter().chain(&strings) {
            members.push(format!(r#""variables":{{"v":{value}}}"#));
            members.push(format!(
                r#""variables":{{"v":{{"default":[1,{{"a":{value}}}]}}}}"#
            ));
        }
        for text in strings {
            members.push(format!(r#""variables":{{{text}:1}}"#));
            members.push(format!(r#""variables":{{"v":{{"default":{{{text}:1}}}}}}"#));
            members.push(format!(r#""description":{text}"#));
            members.push(format!(r#""version":{text}"#));
        }

        let before = prompt_rows(&client).await?;
        let mut differences = Vec::new();
        for member in &members {
            let body = format!(r#"{{"content":"Body",{member}}}"#);
            for name in ["area/new", "area/kept", "area/unreadable"] {
                let answer =
                    answer(send_raw(&family, Method::PUT, &prompt_uri(name), &body).await?);
                if answer != r#"422 {"detail":"invalid prompt request"}"# {
                    differences.push(format!("{name} {member}: {answer}"));
                }
            }
        }
        let after = prompt_rows(&client).await?;
        if after != before {
            differences.push(format!("rows changed from {before:?} to {after:?}"));
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
        Ok(())
    })
    .await
}

/// A save whose `content` or name has its own refusal answers that one, whatever else the
/// body holds: Python's save reads no other member. Frontmatter is refused first, then
/// empty content, then text PostgreSQL cannot store. The empty content's 400 and the
/// unstorable text's 500 are Python's; the frontmatter refusal, and the 422 for a bad member
/// beside a name and `content` that can be saved, are only the native contract's. No row is
/// written.
#[tokio::test]
async fn content_and_name_refusals_come_before_other_members() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed_variables(&client, "area/kept", r#"{"v": {"default": 1}}"#).await?;
        let (_cwd, _home, family) = projectless_family(db)?;

        let frontmatter = format!("400 {}", json!({"detail": FRONTMATTER_REFUSAL}));
        let frontmatter = frontmatter.as_str();
        let empty = r#"400 {"detail":"Prompt content must not be empty"}"#;
        let failed = r#"500 {"detail":"Internal server error"}"#;
        let invalid = r#"422 {"detail":"invalid prompt request"}"#;
        // Each name as the request path spells it, its content and its answer.
        let cases = [
            ("area/new", r"---\ndescription: d\n---\nBody", frontmatter),
            ("area/new", r"---\na: 1\n---\nBo\u0000dy\ud800", frontmatter),
            ("area/kept", r"---\ndescription: d\n---\nBody", frontmatter),
            ("area/new", "", empty),
            ("area/new", r" \n", empty),
            ("area/kept", " ", empty),
            ("area/%00", " ", empty),
            ("area/new", r"Body\ud800", failed),
            ("area/new", r"Bo\u0000dy", failed),
            ("area/kept", r"Body\ud800", failed),
            ("area/kept", r"Bo\u0000dy", failed),
            ("area/%00", "Body", failed),
            ("area/new", "Body", invalid),
            ("area/kept", "Body", invalid),
        ];
        let members = [
            r#""variables":{"v":NaN}"#,
            r#""variables":{"v":"\u0000"}"#,
            r#""variables":[]"#,
            r#""description":"\ud800""#,
            r#""description":1"#,
            r#""version":"\u0000""#,
            r#""version":2"#,
        ];

        let before = prompt_rows(&client).await?;
        let mut differences = Vec::new();
        for (name, content, expected) in cases {
            for member in members {
                let body = format!(r#"{{"content":"{content}",{member}}}"#);
                let uri = format!("/api/config/prompts/{name}");
                let answer = answer(send_raw(&family, Method::PUT, &uri, &body).await?);
                if answer != expected {
                    differences.push(format!("{name} {body}: {answer}"));
                }
            }
        }
        let after = prompt_rows(&client).await?;
        if after != before {
            differences.push(format!("rows changed from {before:?} to {after:?}"));
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
        Ok(())
    })
    .await
}

/// The refusal covers only what the save would store from those three members. `content`
/// keeps Python's 500 for a lone surrogate or U+0000, a member the save ignores and a
/// repeated key's earlier value may hold anything, and near misses that PostgreSQL takes
/// are stored as sent.
#[tokio::test]
async fn saves_store_what_postgres_takes_and_ignore_other_members() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let failed = r#"500 {"detail":"Internal server error"}"#;
        let ok = r#"200 {"ok":true}"#;
        let kept = r#"{"v": {"default": 1}}"#;
        let ignored = |member: &str| {
            format!(r#"{{"content":"Body",{member},"variables":{{"v":{{"default":1}}}}}}"#)
        };
        let variables =
            |value: &str| format!(r#"{{"content":"Body","variables":{{"v":{value}}}}}"#);
        let largest = format!(r#"{{"v": 17976931348623157{}}}"#, "0".repeat(292));
        // Each body, its answer, and the variables stored with it.
        let cases: Vec<(String, &str, &str)> = vec![
            (r#"{"content":"Body\ud800"}"#.to_owned(), failed, "0 rows"),
            (r#"{"content":"Bo\u0000dy"}"#.to_owned(), failed, "0 rows"),
            (r#"{"content":"\u0000"}"#.to_owned(), failed, "0 rows"),
            (ignored(r#""x":NaN"#), ok, kept),
            (ignored(r#""x":[Infinity]"#), ok, kept),
            (ignored(r#""x":{"a":-Infinity}"#), ok, kept),
            (ignored(r#""x":1e999"#), ok, kept),
            (ignored(r#""x":"\ud800""#), ok, kept),
            (ignored(r#""\ud800":1"#), ok, kept),
            (ignored(r#""x":"\u0000""#), ok, kept),
            (ignored(r#""\u0000":1"#), ok, kept),
            (ignored(r#""variables":{"v":NaN}"#), ok, kept),
            (
                ignored(r#""description":"\ud800","description":"""#),
                ok,
                kept,
            ),
            (variables(r#"NaN,"v":1"#), ok, r#"{"v": 1}"#),
            (variables(r#""\ud83d\ude00""#), ok, r#"{"v": "😀"}"#),
            (
                variables(r#""\\u0000 \\ud800""#),
                ok,
                r#"{"v": "\\u0000 \\ud800"}"#,
            ),
            (variables(r#""NaN \u0001""#), ok, r#"{"v": "NaN \u0001"}"#),
            (variables("1.7976931348623157e308"), ok, &largest),
            (variables("1e-999"), ok, r#"{"v": 0.0}"#),
        ];
        let mut differences = Vec::new();
        for (index, (body, expected, stored)) in cases.iter().enumerate() {
            let name = format!("area/case-{index}");
            let answered = answer(send_raw(&family, Method::PUT, &prompt_uri(&name), body).await?);
            let found = stored_variables(&client, &name).await?;
            if (answered.as_str(), found.as_str()) != (*expected, *stored) {
                differences.push(format!("{body}: {answered}, stored {found}"));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));

        let body = r#"{"content":"Body","description":"\ud83d\ude00 \\u0000","version":"\u0001"}"#;
        let saved = answer(send_raw(&family, Method::PUT, &prompt_uri("area/text"), body).await?);
        assert_eq!(saved, ok);
        assert_eq!(
            overrides(&client, "area/text").await?,
            [Stored {
                description: "😀 \\u0000".into(),
                content: "Body".into(),
                version: Some("\u{1}".into()),
                variables: None,
                scope: "global".into(),
                project_id: None,
            }]
        );
        Ok(())
    })
    .await
}

/// Variables a save inherits are not in its body: a stored row whose string-held variables
/// decode to something jsonb refuses still fails the save with Python's 500.
#[tokio::test]
async fn inherited_variables_postgres_cannot_store_stay_a_500() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        let rows = [
            ("area/nan", r#"{"v": NaN}"#),
            ("area/overflow", r#"{"v": 1e999}"#),
            ("area/surrogate", r#"{"v": "\ud800"}"#),
            ("area/nul", r#"{"v": "\u0000"}"#),
            ("area/nul-key", r#"{"\u0000": 1}"#),
        ];
        for (name, held) in rows {
            seed_variables(&client, name, &json!(held).to_string()).await?;
        }
        let (_cwd, _home, family) = projectless_family(db)?;
        let before = prompt_rows(&client).await?;
        let body = json!({"content": "New", "description": "New"});
        let mut answers = Vec::new();
        for (name, _) in rows {
            answers.push((
                name,
                answer(send_text(&family, Method::PUT, &prompt_uri(name), Some(&body)).await?),
            ));
        }
        let failed = r#"500 {"detail":"Internal server error"}"#.to_owned();
        assert_eq!(answers, rows.map(|(name, _)| (name, failed.clone())));
        assert_eq!(prompt_rows(&client).await?, before);
        Ok(())
    })
    .await
}

/// The family's check of Python's answer `(status, response)` to an API-key prompt write.
/// A `PUT` carries `body` as JSON; a `DELETE` carries none.
async fn check_write(
    family: &RuntimeFamily,
    method: Method,
    name: &str,
    body: &str,
    status: StatusCode,
    response: &Value,
) -> Result<ProxiedCheck> {
    let mut builder = Request::builder()
        .method(method)
        .uri(prompt_uri(name))
        .extension(api_key_admission());
    if !body.is_empty() {
        builder = builder.header("content-type", "application/json");
    }
    let (parts, ()) = builder.body(())?.into_parts();
    let response = response.to_string();
    Ok(<RuntimeFamily as RouteFamily<()>>::check_proxied(
        family,
        &parts,
        body.as_bytes(),
        status,
        response.as_bytes(),
    )
    .await)
}

/// 5.4.6: a proxied prompt write is checked against the override Python left. A saved
/// field must be stored as sent, with content stripped; a refused save must be refused
/// natively with the same detail; a deletion must leave no override; any other status is
/// not checked.
#[tokio::test]
async fn proxied_prompt_writes_are_checked() -> Result<()> {
    database_case(async |db| {
        let client = hub(db).await?;
        seed(
            &client,
            Row {
                version: "2.0",
                variables: Some(json!({"topic": null})),
                ..Row::new("area/saved", "global", "Mine", "Saved body")
            },
        )
        .await?;
        seed(
            &client,
            Row::new("area/bundled", "bundled", "Bundled", "Bundled body"),
        )
        .await?;
        let (_cwd, _home, family) = projectless_family(db)?;
        let before = prompt_rows(&client).await?;

        let ok = json!({"ok": true});
        let frontmatter = json!({"detail": FRONTMATTER_REFUSAL});
        let empty = json!({"detail": "Prompt content must not be empty"});
        let invalid = json!({"detail": "invalid prompt request"});
        let no_override = json!({"detail": "No override for 'area/saved'"});
        let rows: [(&str, Method, &str, &str, StatusCode, &Value); 20] = [
            (
                "content stripped",
                Method::PUT,
                "area/saved",
                r#"{"content": "  Saved body\n"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "content differs",
                Method::PUT,
                "area/saved",
                r#"{"content": "Other body"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "description kept",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body", "description": "Mine"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "description differs",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body", "description": "Theirs"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "version differs",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body", "version": "3.0"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "variables kept",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body", "variables": {"topic": null}}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "variables cleared",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body", "variables": null}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "no override",
                Method::PUT,
                "area/bundled",
                r#"{"content": "Bundled body"}"#,
                StatusCode::OK,
                &ok,
            ),
            (
                "frontmatter refused",
                Method::PUT,
                "area/saved",
                r#"{"content": "---\nx: y\n---\nBody"}"#,
                StatusCode::BAD_REQUEST,
                &frontmatter,
            ),
            (
                "frontmatter, other detail",
                Method::PUT,
                "area/saved",
                r#"{"content": "---\nx: y\n---\nBody"}"#,
                StatusCode::BAD_REQUEST,
                &empty,
            ),
            (
                "empty refused",
                Method::PUT,
                "area/saved",
                r#"{"content": " \n "}"#,
                StatusCode::BAD_REQUEST,
                &empty,
            ),
            (
                "array refused",
                Method::PUT,
                "area/saved",
                "[]",
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "valid body refused",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body"}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
                &invalid,
            ),
            (
                "saved 500",
                Method::PUT,
                "area/saved",
                r#"{"content": "Saved body"}"#,
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal server error"}),
            ),
            (
                "override deleted",
                Method::DELETE,
                "area/bundled",
                "",
                StatusCode::OK,
                &ok,
            ),
            (
                "override kept",
                Method::DELETE,
                "area/saved",
                "",
                StatusCode::OK,
                &ok,
            ),
            (
                "override missing",
                Method::DELETE,
                "area/bundled",
                "",
                StatusCode::NOT_FOUND,
                &json!({"detail": "No override for 'area/bundled'"}),
            ),
            (
                "override present",
                Method::DELETE,
                "area/saved",
                "",
                StatusCode::NOT_FOUND,
                &no_override,
            ),
            (
                "deleted 409",
                Method::DELETE,
                "area/saved",
                "",
                StatusCode::CONFLICT,
                &no_override,
            ),
            (
                "deleted 500",
                Method::DELETE,
                "area/saved",
                "",
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal server error"}),
            ),
        ];
        let mut actual = Vec::new();
        for (label, method, name, body, status, response) in rows {
            let checked = check_write(&family, method, name, body, status, response).await?;
            actual.push((label, checked));
        }

        let mismatch = |pointer: &str| ProxiedCheck::Mismatch(pointer.into());
        assert_eq!(
            actual,
            vec![
                ("content stripped", ProxiedCheck::Verified),
                ("content differs", mismatch("/content")),
                ("description kept", ProxiedCheck::Verified),
                ("description differs", mismatch("/description")),
                ("version differs", mismatch("/version")),
                ("variables kept", ProxiedCheck::Verified),
                ("variables cleared", mismatch("/variables")),
                ("no override", mismatch("/content")),
                ("frontmatter refused", ProxiedCheck::Verified),
                ("frontmatter, other detail", mismatch("/detail")),
                ("empty refused", ProxiedCheck::Verified),
                ("array refused", ProxiedCheck::Verified),
                ("valid body refused", mismatch("/detail")),
                ("saved 500", ProxiedCheck::Skipped),
                ("override deleted", ProxiedCheck::Verified),
                ("override kept", mismatch("/ok")),
                ("override missing", ProxiedCheck::Verified),
                ("override present", mismatch("/detail")),
                ("deleted 409", ProxiedCheck::Skipped),
                ("deleted 500", ProxiedCheck::Skipped),
            ]
        );
        assert_eq!(prompt_rows(&client).await?, before, "a check wrote state");
        Ok(())
    })
    .await
}
