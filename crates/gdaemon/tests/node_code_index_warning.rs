use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::node_commands::CONTRACT_VERSION;
use gobby_daemon::nodes::code_index_warning::serve;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

use super::fixture_database::ready_database;

const HUB: Uuid = uuid!("80650000-0000-4000-8000-000000000001");
const NODE: Uuid = uuid!("80650000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("80650000-0000-4000-8000-000000000003");
const PROJECT: Uuid = uuid!("80650000-0000-4000-8000-000000000004");
const PARENT: Uuid = uuid!("80650000-0000-4000-8000-000000000005");
const CHILD: Uuid = uuid!("80650000-0000-4000-8000-000000000006");
const FOREIGN_PARENT: Uuid = uuid!("80650000-0000-4000-8000-000000000007");
const RUN: Uuid = uuid!("80650000-0000-4000-8000-000000000008");
const HEADLESS_RUN: Uuid = uuid!("80650000-0000-4000-8000-000000000009");
const FOREIGN_RUN: Uuid = uuid!("80650000-0000-4000-8000-00000000000a");
const UNKNOWN_RUN: Uuid = uuid!("80650000-0000-4000-8000-00000000000b");
const PROMPT: &str = "Keep the user's original instructions.";
const EXPECTED_PROMPT: &str = concat!(
    "Keep the user's original instructions.\n\n---\n\n## Code Index\n",
    "Use standard file search and read tools for code navigation in this isolated workspace. ",
    "Code-index preflight failed: preflight failed: sk-<redacted>",
);

fn warning(run: Uuid) -> Value {
    json!({
        "v": CONTRACT_VERSION, "run_id": run, "prompt": PROMPT,
        "warning": {
            "preflight": "code_index", "cwd": "/work/sk-ABCDEFGHIJKLMNOPQRSTUV",
            "message": "preflight failed: sk-ABCDEFGHIJKLMNOPQRSTUV",
        },
    })
}

fn request(machine: Option<Uuid>, body: Body) -> Request<Body> {
    let mut request = Request::post("/api/nodes/runs/code-index-warning")
        .header("x-gobby-machine-id", NODE.to_string());
    if let Some(machine_id) = machine {
        request = request.extension(Admission::Admitted(Caller::ApiKey {
            machine_id: machine_id.to_string(),
            user_id: OWNER.to_string(),
            key_id: "fixture-key".into(),
        }));
    }
    request.body(body).unwrap()
}

async fn submit(value: Value, pool: Option<&Pool>) -> Response {
    serve(
        request(Some(NODE), Body::from(value.to_string())),
        &HUB.to_string(),
        pool,
    )
    .await
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 16 * 1024).await?,
    )?)
}

async fn refused(response: Response, status: StatusCode, code: &str) -> Result<()> {
    assert_eq!(response.status(), status, "{code}");
    assert_eq!(json_body(response).await?, json!({"detail": code}));
    Ok(())
}

struct Fixture {
    pool: Pool,
    _run: RunDatabase,
}

impl Fixture {
    async fn new() -> Result<Option<Self>> {
        let Some(run) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-node-code-index-warning".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('{OWNER}', 'code-index-warning@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{HUB}', 'warning-fixture-hub', '{OWNER}'),
                ('{NODE}', 'warning-fixture-node', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'warning-fixture-project');
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                ('{PARENT}', 'warning-parent', '{NODE}', 'codex', '{PROJECT}', 1, 'active'),
                ('{CHILD}', 'warning-child', '{NODE}', 'codex', '{PROJECT}', 2, 'active'),
                ('{FOREIGN_PARENT}', 'warning-foreign', '{HUB}', 'codex', '{PROJECT}', 3, 'active');
             INSERT INTO agent_runs
                (id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES
                ('{RUN}', '{NODE}', '{PARENT}', '{CHILD}', 'fixture', 'fixture', 'running'),
                ('{HEADLESS_RUN}', '{NODE}', '{PARENT}', NULL, 'fixture', 'fixture', 'running'),
                ('{FOREIGN_RUN}', '{HUB}', '{FOREIGN_PARENT}', NULL, 'fixture', 'fixture', 'running');"
        )).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[
                    &CHILD,
                    &json!({"unrelated": {"keep": true}, "additional_skills": ["fixture-skill"]}),
                ],
            )
            .await?;
        drop(client);
        Ok(Some(Self { pool, _run: run }))
    }
}

#[tokio::test]
async fn refuses_missing_and_hub_local_admission_before_polling() -> Result<()> {
    for (machine, code) in [
        (None, "node_identity_required"),
        (Some(HUB), "machine_is_local"),
    ] {
        let stream = futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
                panic!("unauthorized request body was polled")
            },
        );
        let reply = serve(
            request(machine, Body::from_stream(stream)),
            &HUB.to_string(),
            None,
        )
        .await;
        refused(reply, StatusCode::FORBIDDEN, code).await?;
    }
    Ok(())
}

#[tokio::test]
async fn distinguishes_malformed_and_unsupported_warning_bodies() -> Result<()> {
    let mut malformed = warning(RUN);
    malformed["v"] = json!(true);
    refused(
        submit(malformed, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_body",
    )
    .await?;
    let mut unsupported = warning(RUN);
    unsupported["v"] = json!(CONTRACT_VERSION + 1);
    refused(
        submit(unsupported, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsupported_version",
    )
    .await?;
    let mut spoofed = warning(RUN);
    spoofed["machine_id"] = json!(HUB);
    refused(
        submit(spoofed, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_body",
    )
    .await
}

#[tokio::test]
async fn hides_other_machine_runs_and_returns_warning_without_child() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    for target in [FOREIGN_RUN, UNKNOWN_RUN] {
        refused(
            submit(warning(target), Some(&fixture.pool)).await,
            StatusCode::NOT_FOUND,
            "run_not_found",
        )
        .await?;
    }
    let response = submit(warning(HEADLESS_RUN), Some(&fixture.pool)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"prompt": EXPECTED_PROMPT})
    );
    let client = fixture.pool.get().await?;
    let rows = client
        .query(
            "SELECT session_id, variables FROM session_variables WHERE session_id IN ($1, $2)",
            &[&CHILD, &PARENT],
        )
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Uuid>(0), CHILD);
    assert_eq!(
        rows[0].get::<_, Value>(1),
        json!({
            "unrelated": {"keep": true}, "additional_skills": ["fixture-skill"]
        })
    );
    Ok(())
}

#[tokio::test]
async fn redacts_and_merges_warning_and_prompt_into_only_the_child() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let response = submit(warning(RUN), Some(&fixture.pool)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"prompt": EXPECTED_PROMPT})
    );
    let client = fixture.pool.get().await?;
    let rows = client
        .query(
            "SELECT session_id, variables FROM session_variables WHERE session_id IN ($1, $2)",
            &[&CHILD, &PARENT],
        )
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Uuid>(0), CHILD);
    assert_eq!(
        rows[0].get::<_, Value>(1),
        json!({
            "unrelated": {"keep": true},
            "additional_skills": ["fixture-skill"],
            "prompt": EXPECTED_PROMPT,
            "code_index_preflight_warning": {
                "preflight": "code_index",
                "cwd": "/work/sk-<redacted>",
                "message": "preflight failed: sk-<redacted>"
            }
        })
    );
    Ok(())
}
