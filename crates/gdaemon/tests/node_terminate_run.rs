use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::node_commands::CONTRACT_VERSION;
use gobby_daemon::nodes::reported_panes::ReportedPaneStore;
use gobby_daemon::nodes::terminate_run::{TerminateRunServices, serve};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

use super::fixture_database::ready_database;

const HUB: Uuid = uuid!("26550000-0000-4000-8000-000000000001");
const NODE: Uuid = uuid!("26550000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("26550000-0000-4000-8000-000000000003");
const RUN: Uuid = uuid!("26550000-0000-4000-8000-000000000004");

fn request(machine: Option<Uuid>, body: Body) -> Request<Body> {
    let mut request =
        Request::post("/api/nodes/runs/terminate").header("x-gobby-machine-id", NODE.to_string());
    if let Some(machine_id) = machine {
        request = request.extension(Admission::Admitted(Caller::ApiKey {
            machine_id: machine_id.to_string(),
            user_id: OWNER.to_string(),
            key_id: "fixture-key".into(),
        }));
    }
    request.body(body).unwrap()
}

fn terminate_body(run_id: impl ToString) -> Value {
    json!({
        "v": CONTRACT_VERSION,
        "run_id": run_id.to_string(),
        "cause": "doom_loop",
        "detail": "loop prompt dismissed",
        "pane_tail": "last terminal output",
        "checkpoint": null,
    })
}

async fn expect_detail(response: Response, status: StatusCode, detail: &str) -> Result<()> {
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 16 * 1024).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?,
        json!({"detail": detail})
    );
    Ok(())
}

#[tokio::test]
async fn requires_bound_remote_identity_before_decoding() -> Result<()> {
    for (machine, code) in [
        (None, "node_identity_required"),
        (Some(HUB), "machine_is_local"),
    ] {
        let response = serve(request(machine, Body::from("{")), &HUB.to_string(), None).await;
        expect_detail(response, StatusCode::FORBIDDEN, code).await?;
    }
    Ok(())
}

#[tokio::test]
async fn errors_distinguish_closed_body_and_contract_version() -> Result<()> {
    let mut unknown_field = terminate_body(RUN);
    unknown_field["foreign"] = json!(true);
    let mut wrong_version = terminate_body(RUN);
    wrong_version["v"] = json!(CONTRACT_VERSION + 1);
    let mut boolean_version = terminate_body(RUN);
    boolean_version["v"] = json!(true);
    for (body, code) in [
        ("{".to_string(), "invalid_body"),
        (unknown_field.to_string(), "invalid_body"),
        (boolean_version.to_string(), "invalid_body"),
        (wrong_version.to_string(), "unsupported_version"),
    ] {
        let response = serve(
            request(Some(NODE), Body::from(body)),
            &HUB.to_string(),
            None,
        )
        .await;
        expect_detail(response, StatusCode::UNPROCESSABLE_ENTITY, code).await?;
    }
    Ok(())
}

#[tokio::test]
async fn invalid_run_identifier_uses_the_run_not_found_shape() -> Result<()> {
    let body = terminate_body("invalid-run-id");
    let response = serve(
        request(Some(NODE), Body::from(body.to_string())),
        &HUB.to_string(),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = to_bytes(response.into_body(), 16 * 1024).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?,
        json!({"detail": "run_not_found"})
    );
    Ok(())
}

const PROJECT: Uuid = uuid!("26550000-0000-4000-8000-000000000005");
const PARENT: Uuid = uuid!("26550000-0000-4000-8000-000000000006");
const CHILD: Uuid = uuid!("26550000-0000-4000-8000-000000000007");
const TERMINAL: Uuid = uuid!("26550000-0000-4000-8000-000000000008");
const TASK: Uuid = uuid!("26550000-0000-4000-8000-000000000009");
const FOREIGN_RUN: Uuid = uuid!("26550000-0000-4000-8000-00000000000a");
const ENDED_RUN: Uuid = uuid!("26550000-0000-4000-8000-00000000000b");
const HEADLESS_RUN: Uuid = uuid!("26550000-0000-4000-8000-00000000000c");
const HUB_PARENT: Uuid = uuid!("26550000-0000-4000-8000-00000000000d");
const UNKNOWN_RUN: Uuid = uuid!("26550000-0000-4000-8000-00000000000e");
const DEPLOYMENT: &str = "node-terminate-run-fixture";
const EPOCH: &str = "node-terminate-host";
const ORIGINAL_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Stop(TerminalIncarnation),
    Completion(Uuid),
}

struct Fixture {
    pool: Pool,
    panes: ReportedPaneStore,
    effects: Mutex<Vec<Effect>>,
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
                application_name: "gobby-gdaemon-node-terminate-run".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(DEPLOYMENT, 1));
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                VALUES ('{DEPLOYMENT}', 1, 'fixture');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{OWNER}', 'node-terminate@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{HUB}', 'terminate-hub', '{OWNER}'), ('{NODE}', 'terminate-node', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'terminate-project');
             INSERT INTO tasks (id, project_id, title, seq_num) VALUES
                ('{TASK}', '{PROJECT}', 'Fixture task', 1);
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                ('{PARENT}', 'terminate-parent', '{NODE}', 'codex', '{PROJECT}', 1, 'active'),
                ('{CHILD}', '{CHILD}', '{NODE}', 'codex', '{PROJECT}', 2, 'active'),
                ('{HUB_PARENT}', 'terminate-hub-parent', '{HUB}', 'codex', '{PROJECT}', 3, 'active');
             INSERT INTO agent_runs
                (id, machine_id, parent_session_id, child_session_id, task_id, provider, prompt, status) VALUES
                ('{RUN}', '{NODE}', '{PARENT}', '{CHILD}', '{TASK}', 'codex', 'fixture', 'running'),
                ('{HEADLESS_RUN}', '{NODE}', '{PARENT}', NULL, NULL, 'codex', 'fixture', 'pending'),
                ('{ENDED_RUN}', '{NODE}', '{PARENT}', NULL, NULL, 'codex', 'fixture', 'success'),
                ('{FOREIGN_RUN}', '{HUB}', '{HUB_PARENT}', NULL, NULL, 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch, process)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'terminate-terminal', '{NODE}',
                 '{PROJECT}', '{CHILD}', '{RUN}', '{{\"host_terminal_id\":\"fixture-slot\"}}'::jsonb,
                 'native:{EPOCH}:fixture-slot', '{EPOCH}',
                 '{{\"host_terminal_id\":\"fixture-slot\",\"pgid\":42,\"start_time\":100}}'::jsonb);
             UPDATE agent_runs SET terminal_id = '{TERMINAL}', pid = 42 WHERE id = '{RUN}';"
        )).await?;
        drop(client);
        Ok(Some(Self {
            pool,
            panes: ReportedPaneStore::default(),
            effects: Mutex::default(),
            _database: database,
        }))
    }

    async fn submit(&self, body: Value) -> Response {
        let services = TerminateRunServices {
            pool: &self.pool,
            terminal: Some(self),
            completion: Some(self),
            sessions: Arc::new(|_| {}),
            panes: &self.panes,
            held_terminals: &[],
            init_timeout_seconds: 30,
        };
        serve(
            request(Some(NODE), Body::from(body.to_string())),
            &HUB.to_string(),
            Some(&services),
        )
        .await
    }

    fn pane_tail(&self) -> String {
        self.panes
            .get(&TERMINAL.to_string(), &NODE.to_string())
            .and_then(|reported| reported.pane)
            .expect("the original terminal's redacted pane was recorded")
            .tail
    }

    async fn checkpoint_commits(&self) -> Result<Vec<String>> {
        let client = self.pool.get().await?;
        Ok(client
            .query(
                "SELECT commit_sha FROM checkpoints WHERE run_id = $1",
                &[&RUN],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }
}

impl RunTerminal for Fixture {
    fn present<'a>(
        &'a self,
        _bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(true)) })
    }

    fn capture<'a>(
        &'a self,
        _bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move {
            Ok(Held::Attempt(Some(CapturedOutput {
                text: self.pane_tail(),
                truncated: false,
                dropped_bytes: None,
                total_bytes: None,
            })))
        })
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        _deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            assert_eq!(self.checkpoint_commits().await.unwrap(), [ORIGINAL_COMMIT]);
            assert_eq!(self.pane_tail(), "original sk-<redacted>");
            let mut effects = self.effects.lock().unwrap();
            let first = effects.is_empty();
            effects.push(Effect::Stop(
                bound.expect("stop must bind a terminal attempt").clone(),
            ));
            Ok(Held::Attempt(if first {
                StopOutcome::Cancelled
            } else {
                StopOutcome::Confirmed
            }))
        })
    }
}

impl CompletionDelivery for Fixture {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            let run_id = match handoff {
                CompletionHandoff::Existing { run_id, .. }
                | CompletionHandoff::Composed { run_id, .. } => run_id,
            };
            self.effects
                .lock()
                .unwrap()
                .push(Effect::Completion(run_id));
            Ok(())
        })
    }
}

async fn expect_outcome(response: Response, terminated: bool, retry: bool) -> Result<()> {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 16 * 1024).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?,
        json!({"terminated": terminated, "retry": retry})
    );
    Ok(())
}

#[tokio::test]
async fn hides_foreign_runs_and_preserves_no_op_and_retry_results() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    for run in [FOREIGN_RUN, UNKNOWN_RUN] {
        expect_detail(
            fixture.submit(terminate_body(run)).await,
            StatusCode::NOT_FOUND,
            "run_not_found",
        )
        .await?;
    }
    expect_outcome(
        fixture.submit(terminate_body(ENDED_RUN)).await,
        false,
        false,
    )
    .await?;
    expect_outcome(
        fixture.submit(terminate_body(HEADLESS_RUN)).await,
        false,
        true,
    )
    .await?;
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET pending_terminal_action = 'fail', pending_terminal_reason = NULL,
                     termination_requested_at = statement_timestamp() WHERE id = $1",
            &[&RUN],
        )
        .await?;
    let mut incomplete_intent = terminate_body(RUN);
    incomplete_intent["cause"] = json!("timeout");
    expect_outcome(fixture.submit(incomplete_intent).await, false, true).await?;
    client
        .execute(
            "UPDATE agent_runs SET resume_metadata_json = jsonb_build_object('reconciliation_pending', true) WHERE id = $1",
            &[&RUN],
        )
        .await?;
    expect_outcome(fixture.submit(terminate_body(RUN)).await, false, true).await?;
    assert!(fixture.effects.lock().unwrap().is_empty());
    Ok(())
}

fn checkpoint(commit: &str) -> Value {
    json!({"ref_name": "refs/heads/fixture", "commit_sha": commit, "parent_sha": "", "files_changed": 2, "message": "fixture"})
}

#[tokio::test]
async fn fresh_effects_precede_stop_and_retry_reuses_the_original_intent() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let mut fresh = terminate_body(RUN);
    fresh["cause"] = json!("provider_stall");
    fresh["detail"] = json!("waiting sk-ABCDEFGHIJKLMNOPQRSTUV");
    fresh["pane_tail"] = json!("original sk-ABCDEFGHIJKLMNOPQRSTUV");
    fresh["checkpoint"] = checkpoint(ORIGINAL_COMMIT);
    expect_outcome(fixture.submit(fresh).await, false, true).await?;

    let mut replay = terminate_body(RUN);
    replay["pane_tail"] = json!("replay must not overwrite the fresh pane");
    replay["checkpoint"] = checkpoint(OTHER_COMMIT);
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE terminals SET attempt_generation = 2 WHERE id = $1",
            &[&TERMINAL],
        )
        .await?;
    expect_outcome(fixture.submit(replay.clone()).await, false, true).await?;
    assert_eq!(fixture.effects.lock().unwrap().len(), 1);
    client
        .execute(
            "UPDATE terminals SET attempt_generation = 1 WHERE id = $1",
            &[&TERMINAL],
        )
        .await?;
    drop(client);
    expect_outcome(fixture.submit(replay).await, true, false).await?;
    assert_eq!(fixture.checkpoint_commits().await?, [ORIGINAL_COMMIT]);
    assert_eq!(fixture.pane_tail(), "original sk-<redacted>");

    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, error FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "error");
    let error: String = row.get(1);
    assert!(error.starts_with(
        "Provider stall: waiting sk-<redacted> (provider=codex)\n\noriginal sk-<redacted>"
    ));
    let original = TerminalIncarnation {
        terminal_id: TERMINAL,
        attempt_generation: 1,
        host_epoch: Some(EPOCH.into()),
    };
    assert_eq!(
        *fixture.effects.lock().unwrap(),
        [
            Effect::Stop(original.clone()),
            Effect::Stop(original),
            Effect::Completion(RUN)
        ]
    );
    Ok(())
}
