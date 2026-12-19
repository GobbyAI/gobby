//! Native list, stats and create without a project id stay global, as Python's routes do.
//! The family takes no default project, so a project's rows never stand in for the globals.

use std::sync::Arc;

use anyhow::Result;
use axum::http::{Method, StatusCode};
use gobby_skills::family::SkillsFamily;
use gobby_skills::scanner::Scanner;
use serde_json::{Value, json};
use uuid::Uuid;

use super::restore_defaults::{isolated, operator, registry, send};

const PROJECT: &str = "7ae5f185-09c6-53a6-9db6-cb06ff5bb2b7";

/// The name and project of every listed skill, in reply order.
fn listed(body: &Value) -> Vec<(String, Value)> {
    body["skills"]
        .as_array()
        .map(|skills| {
            skills
                .iter()
                .map(|skill| {
                    (
                        skill["name"].as_str().unwrap_or_default().to_owned(),
                        skill["project_id"].clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn skills_http_without_project_id_stays_global_with_a_bound_default_project() -> Result<()> {
    let Some((run, mut db)) = isolated()? else {
        return Ok(());
    };
    let project = Uuid::parse_str(PROJECT)?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-scope-project')",
        &[&project],
    )?;
    db.execute(
        "INSERT INTO skills (id, name, description, content, enabled, source_type, project_id)
         VALUES ('b4440000-0000-4000-8000-0000000000a1', 'synthetic-shared', 'Global copy',
                 'Global body.', true, 'local', NULL),
                ('b4440000-0000-4000-8000-0000000000a2', 'synthetic-shared', 'Project copy',
                 'Project body.', true, 'local', $1),
                ('b4440000-0000-4000-8000-0000000000a3', 'synthetic-project-only',
                 'Project only', 'Project body.', false, 'local', $1)",
        &[&project],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (registry, _events) = runtime.block_on(async { registry(run.url()) })?;
    let family =
        SkillsFamily::with_http_services(Arc::clone(&registry), Arc::new(Scanner::embedded()));
    let call = |method: Method, uri: &str, payload: Option<Value>| {
        runtime.block_on(send(&family, method, uri, operator(), payload))
    };

    // An explicit project still sees its own rows, each shadowing a global of that name.
    let (status, body) = call(
        Method::GET,
        &format!("/api/skills?project_id={PROJECT}"),
        None,
    )?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed(&body),
        [
            ("synthetic-project-only".to_owned(), json!(PROJECT)),
            ("synthetic-shared".to_owned(), json!(PROJECT)),
        ]
    );

    let (status, body) = call(Method::GET, "/api/skills", None)?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed(&body),
        [("synthetic-shared".to_owned(), Value::Null)]
    );

    let (status, body) = call(Method::GET, "/api/skills/stats", None)?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&body["total"], &body["enabled"], &body["disabled"]),
        (&json!(1), &json!(1), &json!(0))
    );

    let created = json!({
        "name": "synthetic-created",
        "description": "Created without a project.",
        "content": "Created body.",
    });
    let (status, body) = call(Method::POST, "/api/skills", Some(created))?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["project_id"], Value::Null);
    let stored: Option<Uuid> = db
        .query_one(
            "SELECT project_id FROM skills WHERE name = 'synthetic-created'",
            &[],
        )?
        .get(0);
    assert_eq!(stored, None);
    Ok(())
}
