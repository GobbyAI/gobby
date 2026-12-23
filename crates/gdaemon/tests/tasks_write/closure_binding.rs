use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use gobby_daemon::front_door::FrontDoorState;
use gobby_ingress::family::{HOOKS_FAMILY, HooksFamily};

use super::*;

const SESSION: &str = "d4000000-0000-4000-8000-000000000006";
const CHILDREN: &str = include_str!(
    "../../../gworkflows/tests/fixtures/closure_capture/closure_children_closed_blocked.json"
);
const ATTESTATION: &str = include_str!(
    "../../../gworkflows/tests/fixtures/closure_capture/closure_helper_latest_attestation_blocked.json"
);

struct Unpublished;

impl ConfigEpochSource for Unpublished {
    fn read(&self) -> Pin<Box<dyn Future<Output = Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

static HOOKS: HooksFamily<FrontDoorState> = HooksFamily::new(|state| state.context.as_ref());

async fn seed(pool: &Pool, agent: &Value, vector: Option<&Value>, open_child: bool) -> Result<()> {
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'closure-binding');
             WITH owner AS (
                 INSERT INTO users (id, email, name, password_hash)
                 VALUES (gen_random_uuid(), 'closure-binding@example.invalid', 'fixture', 'unused')
                 RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{CLAIM_MACHINE}', id FROM owner;
             INSERT INTO sessions (id, external_id, project_id, machine_id, source, seq_num)
             VALUES ('{SESSION}', 'closure-test', '{PROJECT}', '{CLAIM_MACHINE}', 'claude', 1);
             INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
             VALUES ('{BLOCKER}', '{PROJECT}', 'close target', 1, '1');
             INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{FENCE}', 1, 'fixture');"
        ))
        .await?;
    let agent_name = agent["name"].as_str().context("captured agent name")?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES (gen_random_uuid(), $1, TRUE, $2::text::jsonb, 'installed')",
            &[&agent_name, &agent.to_string()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)",
            &[&SESSION, &json!({"_agent_type": agent_name}).to_string()],
        )
        .await?;
    if let Some(vector) = vector {
        let labels = vector["snapshot"]["task"]["labels"].to_string();
        client
            .execute(
                "UPDATE tasks SET labels = $2::text::jsonb WHERE id = $1::text::uuid",
                &[&BLOCKER, &labels],
            )
            .await?;
        let blockers = vector["expected"]["blockers"]
            .as_array()
            .context("captured blockers")?;
        for rule in vector["rules"].as_array().context("captured rules")? {
            let effects = rule["definition_json"]["effects"].as_array();
            if !effects.is_some_and(|effects| {
                effects
                    .iter()
                    .any(|effect| blockers.contains(&effect["reason"]))
            }) {
                continue;
            }
            let name = rule["name"].as_str().context("captured rule name")?;
            let priority = serde_json::from_value::<i32>(rule["priority"].clone())?;
            client
                .execute(
                    "INSERT INTO rule_definitions (id, name, enabled, priority, definition_json, source)
                     VALUES (gen_random_uuid(), $1, TRUE, $2, $3::text::jsonb, 'installed')",
                    &[&name, &priority, &rule["definition_json"].to_string()],
                )
                .await?;
        }
        for record in vector["snapshot"]["attestations"]
            .as_array()
            .context("captured attestations")?
        {
            let mut record = record.clone();
            record["task_id"] = json!(BLOCKER);
            record["session_id"] = json!(SESSION);
            let id = record["id"].as_str().context("captured attestation id")?;
            client
                .execute(
                    "INSERT INTO task_comments (id, task_id, author, author_type, body)
                     VALUES ($1::text::uuid, $2::text::uuid, $3, 'task_attestation', $4)",
                    &[&id, &BLOCKER, &SESSION, &record.to_string()],
                )
                .await?;
        }
    }
    if open_child {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, parent_task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'open child', 2, '1.2', $2::text::uuid)",
                &[&PROJECT, &BLOCKER],
            )
            .await?;
    }
    Ok(())
}

fn exercise(
    family: &'static TasksFamily,
    hooks: RouteBackend,
    captured: Option<&str>,
    open_child: bool,
    expected: StatusCode,
) -> Result<()> {
    let database = crate::fixture_database::ready_database()
        .context("closure binding requires an isolated test hub")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let pool = Pool::build(database.url(), PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-closure-binding-test".into(),
            acquire_timeout: Duration::from_secs(2),
        })?;
        let agent: Value = serde_json::from_str::<Value>(CHILDREN)?["agent"].clone();
        let vector: Option<Value> = captured.map(serde_json::from_str).transpose()?;
        seed(&pool, &agent, vector.as_ref(), open_child).await?;
        let pool = Arc::new(pool.with_fence(WriteFence::new(FENCE, 1)));
        let home = tempfile::tempdir()?;
        let started = prepare(PrepareInputs {
            serve_pool: Some(Arc::clone(&pool)),
            home: home.path().to_path_buf(),
            routes: BTreeMap::from([
                (HOOKS_FAMILY.to_owned(), hooks),
                (RouteFamily::<()>::name(family).to_owned(), RouteBackend::Native),
            ]),
            publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
            backend: None,
            lease: None,
            epoch_source: Arc::new(Unpublished),
            cpu_count: 4,
            families: vec![&HOOKS, family],
            extensions: Extensions::new(),
            startup: None,
        }).await.map_err(|error| anyhow::anyhow!("starting task-close test families: {error:?}"))?;
        ensure!(started.config_read, "fixture must publish its first configuration epoch");
        let mut router = RouteFamily::<()>::router(family);
        let (status, body) = http(
            &mut router,
            Method::POST,
            &format!("/api/tasks/{BLOCKER}/close"),
            Some(json!({"reason": "done", "session_id": SESSION})),
        ).await?;
        let closed: bool = pool.get().await?.query_one(
            "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1::text::uuid",
            &[&BLOCKER],
        ).await?.get(0);
        let bound = family.closure_evaluator().is_some();
        ensure!(
            status == expected,
            "expected {expected}, got {status}: {body}; evaluator bound={bound}; task closed={closed}"
        );
        ensure!(closed == (expected == StatusCode::OK), "unexpected durable task state: closed={closed}");
        if let Some(vector) = vector {
            let blockers: Vec<String> = serde_json::from_value(vector["expected"]["blockers"].clone())?;
            let detail = format!("Task closure blocked: {}", blockers.join("; "));
            ensure!(body["detail"] == detail, "ordered Python blockers differ: {body}");
        }
        if expected == StatusCode::SERVICE_UNAVAILABLE {
            ensure!(body["message"] == "Hub temporarily unavailable", "unexpected unavailable response: {body}");
        }
        Ok(())
    });
    database.teardown()?;
    result
}

#[test]
fn native_task_close_binding_closes_an_allowed_task() -> Result<()> {
    static TASKS: TasksFamily = TasksFamily::new();
    exercise(&TASKS, RouteBackend::Native, None, false, StatusCode::OK)
}

#[test]
fn native_task_close_binding_refuses_open_children_like_python() -> Result<()> {
    static TASKS: TasksFamily = TasksFamily::new();
    exercise(
        &TASKS,
        RouteBackend::Native,
        Some(CHILDREN),
        true,
        StatusCode::BAD_REQUEST,
    )
}

#[test]
fn native_task_close_binding_refuses_rejected_attestation_like_python() -> Result<()> {
    static TASKS: TasksFamily = TasksFamily::new();
    exercise(
        &TASKS,
        RouteBackend::Native,
        Some(ATTESTATION),
        false,
        StatusCode::BAD_REQUEST,
    )
}

#[test]
fn native_task_close_binding_without_worker_stays_unavailable() -> Result<()> {
    static TASKS: TasksFamily = TasksFamily::new();
    exercise(
        &TASKS,
        RouteBackend::Proxy,
        None,
        false,
        StatusCode::SERVICE_UNAVAILABLE,
    )
}
