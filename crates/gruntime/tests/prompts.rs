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
use gobby_runtime::RuntimeFamily;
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
