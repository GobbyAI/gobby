use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::completion_delivery::RevokeRun;
use gobby_daemon::node_commands::CONTRACT_VERSION;
use gobby_daemon::nodes::prompt_delivery_failure::{
    PromptFailureLanes, PromptFailureServices, serve,
};
use gobby_daemon::nodes::{HubNodes, channel::ChannelTiming, registry::Registry};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

use super::fixture_database::ready_database;

#[path = "node_prompt_delivery_failure_exact_stop.rs"]
mod exact_stop;
#[path = "node_remote_release.rs"]
mod remote_release;

const HUB: Uuid = uuid!("90660000-0000-4000-8000-000000000001");
const NODE: Uuid = uuid!("90660000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("90660000-0000-4000-8000-000000000003");
const PROJECT: Uuid = uuid!("90660000-0000-4000-8000-000000000004");
const PARENT: Uuid = uuid!("90660000-0000-4000-8000-000000000005");
const CHILD: Uuid = uuid!("90660000-0000-4000-8000-000000000006");
const RUN: Uuid = uuid!("90660000-0000-4000-8000-000000000007");
const TERM: Uuid = uuid!("90660000-0000-4000-8000-000000000008");
const READY_CHILD: Uuid = uuid!("90660000-0000-4000-8000-000000000009");
const READY_RUN: Uuid = uuid!("90660000-0000-4000-8000-00000000000a");
const HEADLESS_RUN: Uuid = uuid!("90660000-0000-4000-8000-00000000000b");
const ENDED_RUN: Uuid = uuid!("90660000-0000-4000-8000-00000000000c");
const FOREIGN_RUN: Uuid = uuid!("90660000-0000-4000-8000-00000000000d");
const UNKNOWN_RUN: Uuid = uuid!("90660000-0000-4000-8000-00000000000e");
const HUB_PARENT: Uuid = uuid!("90660000-0000-4000-8000-00000000000f");
const DEPLOYMENT: &str = "node-prompt-failure-fixture";
const EPOCH: &str = "prompt-failure-host";

fn request(machine: Option<Uuid>, body: Body) -> Request<Body> {
    let mut request = Request::post("/api/nodes/runs/prompt-delivery-failure")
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

fn failure(run: Uuid) -> Value {
    json!({
        "v": CONTRACT_VERSION, "run_id": run,
        "code": "fixture-failure sk-ABCDEFGHIJKLMNOPQRSTUV",
        "detail": "composer unavailable sk-ABCDEFGHIJKLMNOPQRSTUV",
        "pane": "  sk-ABCDEFGHIJKLMNOPQRSTUV  ",
    })
}

async fn submit(body: Value, services: Option<&PromptFailureServices<'_>>) -> Response {
    serve(
        request(Some(NODE), Body::from(body.to_string())),
        &HUB.to_string(),
        services,
    )
    .await
}

async fn expect_response(response: Response, status: StatusCode, expected: Value) -> Result<()> {
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 16 * 1024).await?;
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Completion(Uuid),
    Revoke(Uuid),
}

#[derive(Default)]
struct Effects(Arc<Mutex<Vec<Effect>>>);

impl CompletionDelivery for Effects {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            let run_id = match handoff {
                CompletionHandoff::Existing { run_id, .. }
                | CompletionHandoff::Composed { run_id, .. } => run_id,
            };
            self.0.lock().unwrap().push(Effect::Completion(run_id));
            Ok(())
        })
    }
}

struct Fixture {
    pool: Arc<Pool>,
    lanes: PromptFailureLanes,
    effects: Effects,
    _database: RunDatabase,
}

impl Fixture {
    async fn new() -> Result<Option<Self>> {
        let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-node-prompt-delivery-failure".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(DEPLOYMENT, 1));
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                VALUES ('{DEPLOYMENT}', 1, 'fixture');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{OWNER}', 'prompt-failure@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{HUB}', 'prompt-failure-hub', '{OWNER}'), ('{NODE}', 'prompt-failure-node', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'prompt-failure-project');
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                ('{PARENT}', 'prompt-parent', '{NODE}', 'codex', '{PROJECT}', 1, 'active'),
                ('{CHILD}', '{CHILD}', '{NODE}', 'codex', '{PROJECT}', 2, 'active'),
                ('{READY_CHILD}', 'bound-provider', '{NODE}', 'codex', '{PROJECT}', 3, 'active'),
                ('{HUB_PARENT}', 'hub-parent', '{HUB}', 'codex', '{PROJECT}', 4, 'active');
             INSERT INTO agent_runs
                (id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES
                ('{RUN}', '{NODE}', '{PARENT}', '{CHILD}', 'codex', 'fixture', 'running'),
                ('{READY_RUN}', '{NODE}', '{PARENT}', '{READY_CHILD}', 'codex', 'fixture', 'running'),
                ('{HEADLESS_RUN}', '{NODE}', '{PARENT}', NULL, 'codex', 'fixture', 'pending'),
                ('{ENDED_RUN}', '{NODE}', '{PARENT}', '{CHILD}', 'codex', 'fixture', 'success'),
                ('{FOREIGN_RUN}', '{HUB}', '{HUB_PARENT}', NULL, 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';
             UPDATE sessions SET agent_run_id = '{READY_RUN}' WHERE id = '{READY_CHILD}';
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch, process)
             VALUES ('{TERM}', 'native', 'gobby', 'live', 'prompt-failure-terminal', '{NODE}',
                 '{PROJECT}', '{CHILD}', '{RUN}', '{{\"host_terminal_id\":\"fixture-slot\"}}'::jsonb,
                 'native:{EPOCH}:fixture-slot', '{EPOCH}',
                 '{{\"host_terminal_id\":\"fixture-slot\",\"pgid\":42,\"start_time\":100}}'::jsonb);
             UPDATE agent_runs SET terminal_id = '{TERM}', pid = 42 WHERE id = '{RUN}';"
        )).await?;
        drop(client);
        Ok(Some(Self {
            pool: Arc::new(pool),
            lanes: PromptFailureLanes::default(),
            effects: Effects::default(),
            _database: database,
        }))
    }

    fn services(&self) -> PromptFailureServices<'_> {
        PromptFailureServices {
            pool: &self.pool,
            lanes: &self.lanes,
            nodes: None,
            revoke: None,
            completion: &self.effects,
            sessions: Arc::new(|_| {}),
            held_terminals: &[],
        }
    }

    fn hub(&self) -> HubNodes {
        HubNodes {
            db: self.pool.clone(),
            registry: Registry::default(),
            timing: ChannelTiming::default(),
        }
    }
}

#[tokio::test]
async fn refuses_non_remote_admission_before_polling() -> Result<()> {
    for (machine, detail) in [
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
        expect_response(reply, StatusCode::FORBIDDEN, json!({ "detail": detail })).await?;
    }
    Ok(())
}

#[tokio::test]
async fn distinguishes_invalid_body_and_unsupported_version() -> Result<()> {
    let mut invalid = failure(RUN);
    invalid["v"] = json!(true);
    let mut unsupported = failure(RUN);
    unsupported["v"] = json!(CONTRACT_VERSION + 1);
    let mut spoofed = failure(RUN);
    spoofed["machine_id"] = json!(HUB);
    for (body, detail) in [
        (invalid, "invalid_body"),
        (unsupported, "unsupported_version"),
        (spoofed, "invalid_body"),
    ] {
        expect_response(
            submit(body, None).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "detail": detail }),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn hides_foreign_runs_and_leaves_ineligible_runs_untouched() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let services = fixture.services();
    for run in [FOREIGN_RUN, UNKNOWN_RUN] {
        expect_response(
            submit(failure(run), Some(&services)).await,
            StatusCode::NOT_FOUND,
            json!({ "detail": "run_not_found" }),
        )
        .await?;
    }
    for (run, status) in [
        (READY_RUN, "running"),
        (HEADLESS_RUN, "pending"),
        (ENDED_RUN, "success"),
    ] {
        expect_response(
            submit(failure(run), Some(&services)).await,
            StatusCode::OK,
            json!({ "failed": false }),
        )
        .await?;
        let client = fixture.pool.get().await?;
        let row = client
            .query_one(
                "SELECT status, error FROM agent_runs WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), status);
        assert_eq!(row.get::<_, Option<String>>(1), None);
    }
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn settles_and_completes_uninitialized_run_once() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let services = fixture.services();
    for failed in [true, false] {
        expect_response(
            submit(failure(RUN), Some(&services)).await,
            StatusCode::OK,
            json!({ "failed": failed }),
        )
        .await?;
    }
    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT ar.status, ar.error, ar.pid IS NULL, ar.completed_at IS NOT NULL, t.state
             FROM agent_runs ar JOIN terminals t ON t.id = ar.terminal_id WHERE ar.id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "error");
    assert_eq!(
        row.get::<_, String>(1),
        "fixture-failure sk-<redacted>: composer unavailable sk-<redacted>\nPane output:\nsk-<redacted>"
    );
    assert!(row.get::<_, bool>(2));
    assert!(row.get::<_, bool>(3));
    assert_eq!(row.get::<_, String>(4), "exited");
    assert_eq!(
        *fixture.effects.0.lock().unwrap(),
        [Effect::Completion(RUN)]
    );
    Ok(())
}

#[tokio::test]
async fn unproven_prompt_failure_stop_retains_the_exact_workspace_hold() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET resume_metadata_json = '{\"fixture\":true}'::jsonb WHERE id = $1",
            &[&RUN],
        )
        .await?;
    drop(client);
    let services = fixture.services();
    for failed in [true, false] {
        expect_response(
            submit(failure(RUN), Some(&services)).await,
            StatusCode::OK,
            json!({ "failed": failed }),
        )
        .await?;
    }

    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, resume_metadata_json::text FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "error");
    let metadata: Value = serde_json::from_str(&row.get::<_, String>(1))?;
    assert_eq!(metadata["fixture"], true);
    let marker = &metadata["remote_stop"];
    assert_eq!(marker["run_id"], RUN.to_string());
    assert_eq!(marker["terminal_id"], TERM.to_string());
    assert_eq!(marker["machine_id"], NODE.to_string());
    assert_eq!(marker["attempt_generation"], 1);
    assert_eq!(marker["expected_host_epoch"], EPOCH);
    assert_eq!(marker["workspace_held"], true);
    assert_eq!(marker["terminal_stop_pending"], true);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Completion(RUN)],
    );
    Ok(())
}

async fn invalid_prompt_metadata_leaves_workspace_held(
    fixture: &Fixture,
    metadata: Value,
    with_terminal: bool,
) -> Result<bool> {
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
            &[&RUN, &metadata],
        )
        .await?;
    if !with_terminal {
        client
            .execute(
                "UPDATE agent_runs SET terminal_id = NULL, pid = NULL WHERE id = $1",
                &[&RUN],
            )
            .await?;
        client
            .execute("DELETE FROM terminals WHERE id = $1", &[&TERM])
            .await?;
    }
    drop(client);

    let effects = fixture.effects.0.clone();
    let revoke: RevokeRun = Arc::new(move |run_id| {
        let effects = effects.clone();
        Box::pin(async move {
            effects.lock().unwrap().push(Effect::Revoke(run_id));
            Ok(())
        })
    });
    let services = PromptFailureServices {
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let response = submit(failure(RUN), Some(&services)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, resume_metadata_json, completed_at IS NULL
             FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "running");
    assert_eq!(row.get::<_, Value>(1), metadata);
    assert!(row.get::<_, bool>(2));
    if with_terminal {
        let terminal = client
            .query_one("SELECT state FROM terminals WHERE id = $1", &[&TERM])
            .await?;
        assert_eq!(terminal.get::<_, String>(0), "live");
    }
    drop(client);

    let held = fixture
        .pool
        .fenced_transaction(None, async |tx| {
            gobby_agents::remote_stop::run_workspace_held_in(tx, RUN).await
        })
        .await?;
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(held)
}

#[tokio::test]
async fn prompt_failure_preserves_unreadable_metadata_hold_with_terminal() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    assert!(invalid_prompt_metadata_leaves_workspace_held(&fixture, json!("{"), true).await?);
    Ok(())
}

#[tokio::test]
async fn prompt_failure_preserves_unreadable_metadata_hold_without_terminal() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    assert!(invalid_prompt_metadata_leaves_workspace_held(&fixture, json!("{"), false).await?);
    Ok(())
}

#[tokio::test]
async fn prompt_failure_preserves_non_object_metadata_hold_with_terminal() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    assert!(
        invalid_prompt_metadata_leaves_workspace_held(&fixture, json!(["unknown"]), true).await?
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_preserves_non_object_metadata_hold_without_terminal() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    assert!(
        invalid_prompt_metadata_leaves_workspace_held(&fixture, json!(["unknown"]), false).await?
    );
    Ok(())
}
