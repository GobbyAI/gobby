//! One native HTTP close per recorded case database, through real admission and closure policy.

use anyhow::{Context, Result, ensure};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::family::{HOOKS_FAMILY, HooksFamily};
use gobby_tasks::family::TasksFamily;
use time::OffsetDateTime;

use super::*;
use crate::http_replay::db_delta::{Row, table_delta};
use crate::http_replay::normalize::{Window, normalize_document};

static HOOKS: HooksFamily<FrontDoorState> = HooksFamily::new(|state| state.context.as_ref());
static CLOSE_TASKS: TasksFamily = TasksFamily::new();
const FENCE: &str = "task-close-corpus-replay";
const COOKIE: &str = "474be58899334eacaab02be35ab9fd6c";
const SESSION: &str = "7f000000-0000-4000-8000-000000000069";
const DEFAULT_FALLBACK: &str = include_str!(
    "../../../gworkflows/tests/fixtures/closure_capture/closure_default_fallback_blocked.json"
);

pub(super) struct Unpublished;

impl ConfigEpochSource for Unpublished {
    fn read(&self) -> BoxFut<'_, Result<ConfigEpoch>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

async fn seed(pool: &Pool, case: &str, record: &Value, project: &str) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&project, &case],
        )
        .await?;
    client.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')", &[&FENCE]).await?;
    client.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1::text::uuid, 'close@example.invalid', 'close fixture', 'unused')", &[&USER]).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&MACHINE, &USER],
        )
        .await?;
    for step in record["seed"].as_array().context("recorded seed")? {
        if let Some(principal) = step.get("principal") {
            ensure!(principal["kind"] == "session", "unexpected close principal");
            let label = principal["label"].as_str().context("principal label")?;
            client.execute(
                "INSERT INTO sessions (id, external_id, project_id, machine_id, source, status, seq_num)
                 VALUES ($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, 'claude', 'active', 1)",
                &[&SESSION, &format!("{case}/{label}"), &project, &MACHINE],
            ).await?;
        } else if let Some(file) = step["sql"].as_str() {
            let sql = std::fs::read_to_string(v3_dir().join("seeds").join(file))?;
            client.batch_execute(&sql).await?;
        } else {
            ensure!(
                step["project"] == json!({}),
                "unexpected close seed step: {step}"
            );
        }
    }
    if record["credential"] == "cookie:holder" {
        client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '5 minutes', false)",
                &[&USER, &api_key_format::hash(COOKIE)],
            )
            .await?;
    }
    if case == "closure_default_fallback_blocked" {
        let vector: Value = serde_json::from_str(DEFAULT_FALLBACK)?;
        let agent = &vector["agent"];
        client
            .execute(
                "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES (gen_random_uuid(), $1, TRUE, $2::text::jsonb, 'installed')",
                &[
                    &agent["name"].as_str().context("installed agent name")?,
                    &agent.to_string(),
                ],
            )
            .await?;
        for rule in vector["rules"].as_array().context("captured rules")? {
            let name = rule["name"].as_str().context("captured rule name")?;
            let priority: i32 = serde_json::from_value(rule["priority"].clone())?;
            client.execute(
                "INSERT INTO rule_definitions (id, name, enabled, priority, definition_json, source)
                 VALUES (gen_random_uuid(), $1, $2, $3, $4::text::jsonb, 'installed')",
                &[&name, &rule["enabled"].as_bool().context("rule enabled")?, &priority, &rule["definition_json"].to_string()],
            ).await?;
        }
    }
    Ok(())
}

async fn snapshot(pool: &Pool, entry: &Value) -> Result<Vec<Row>> {
    ensure!(entry["table"] == "tasks", "unexpected close delta table");
    let columns: Vec<String> = serde_json::from_value(entry["columns"].clone())?;
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT (SELECT jsonb_object_agg(entry.key, entry.value)
                 FROM jsonb_each(to_jsonb(tasks)) AS entry WHERE entry.key = ANY($1::text[]))
         FROM tasks ORDER BY id",
            &[&columns],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let image: Row = serde_json::from_value(row.get(0))?;
            ensure!(
                image.len() == columns.len(),
                "close delta omitted a recorded column"
            );
            Ok(image)
        })
        .collect()
}

async fn observe(url: &str, case: &str, record: &Value) -> Result<()> {
    let start = OffsetDateTime::now_utc();
    let invocation = &record["request"];
    let project = invocation["headers"]["X-Gobby-Project-Id"]
        .as_str()
        .context("recorded project")?;
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-task-close-corpus-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    seed(&pool, case, record, project).await?;
    let pool = Arc::new(pool.with_fence(WriteFence::new(FENCE, 1)));
    let home = tempfile::tempdir()?;
    let families: Vec<&dyn RouteFamily<FrontDoorState>> = vec![&HOOKS, &CLOSE_TASKS];
    let routes = BTreeMap::from([
        (HOOKS_FAMILY.to_owned(), RouteBackend::Native),
        (TASKS.to_owned(), RouteBackend::Native),
    ]);
    let prepared = prepare(PrepareInputs {
        serve_pool: Some(Arc::clone(&pool)),
        home: home.path().to_path_buf(),
        routes: routes.clone(),
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        epoch_source: Arc::new(Unpublished),
        cpu_count: 4,
        families: families.clone(),
        extensions: ContextExtensions::new(),
        startup: None,
    })
    .await
    .map_err(|error| anyhow::anyhow!("starting close replay families: {error:?}"))?;
    ensure!(
        prepared.config_read && CLOSE_TASKS.closure_evaluator().is_some(),
        "closure policy was not bound"
    );
    let auth = AuthState::new(
        "task-close-corpus-replay".to_owned(),
        Some(Arc::new(OperatorKeys {
            hash: api_key_format::hash(&operator_key()),
        })),
        PathBuf::new(),
    )
    .map_err(|error| anyhow::anyhow!("close replay auth: {error:?}"))?;
    let registry = Arc::new(BrowserTestingRegistry::default());
    let hub = Arc::new(Hub);
    let mut state = FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
        .with_agent_authority(hub.clone())
        .with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&registry), hub);
    state.context = Arc::new(prepared.ctx);
    let table = RouteTable::new(&families, &routes, &state);
    let door = FrontDoor::new(state, table);

    let mut request = Request::builder()
        .method(Method::POST)
        .uri(invocation["path"].as_str().context("recorded close path")?)
        .header("host", HOST);
    ensure!(
        invocation["method"] == "POST",
        "recorded close is not a POST"
    );
    for (name, value) in pairs(&invocation["headers"]) {
        request = request.header(name, value);
    }
    request = match record["credential"]
        .as_str()
        .context("recorded credential")?
    {
        "operator" => request.header("authorization", format!("Bearer {}", operator_key())),
        "cookie:holder" | "cookie_revoked:holder" => {
            request.header("cookie", format!("gobby_session={COOKIE}"))
        }
        "invalid:bearer_garbage" => request.header("authorization", "Bearer invalid-test-token"),
        "none" => request,
        "browser:caller" => {
            let now = now_seconds();
            let claims = AgentClaims {
                kind: SESSION_TOKEN_KIND.to_owned(),
                session_id: SESSION.to_owned(),
                project_id: project.to_owned(),
                machine_id: MACHINE.to_owned(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: now,
                exp: now + TOKEN_TTL,
            };
            request.header(
                "cookie",
                format!("gobby_session={}", registry.mint(USER, &claims)),
            )
        }
        other => anyhow::bail!("unexpected close credential {other}"),
    };
    let body = if invocation["body"].is_null() {
        Body::empty()
    } else {
        request = request.header("content-type", "application/json");
        Body::from(invocation["body"].to_string())
    };
    let [entry] = record["db_delta"]
        .as_array()
        .context("recorded close delta")?
        .as_slice()
    else {
        anyhow::bail!("expected one close delta table");
    };
    let before = snapshot(&pool, entry).await?;
    let answer = door.handle(request.body(body)?, PEER.parse()?, false).await;
    let after = snapshot(&pool, entry).await?;
    let window = Window {
        start,
        end: OffsetDateTime::now_utc(),
    };
    let status = answer.status().as_u16();
    let content_type = answer
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body: Value = serde_json::from_slice(&answer.into_body().collect().await?.to_bytes())?;
    let (collections, fields) =
        document_rules(record["normalizers"].as_object().into_iter().flatten())?;
    let mut response = json!({"response": {"body": body}});
    sort_collections(&mut response, &collections)?;
    let actual = normalize_document(&response, &record["mask"], &fields, &window)?;
    let delta = table_delta(&before, &after, entry, &window)
        .map_err(|error| anyhow::anyhow!("reading recorded close delta: {error:?}"))?;
    ensure!(
        json!(status) == record["response"]["status"]
            && json!(content_type) == record["response"]["headers"]["content-type"]
            && actual["response"]["body"] == record["response"]["body"]
            && delta == entry["recorded"],
        "close response or delta differs\nactual {status} {actual} delta {delta}\nrecorded {} delta {}",
        record["response"],
        entry["recorded"]
    );
    Ok(())
}

#[test]
fn close_replays_recorded_admission_and_default_policy() -> Result<()> {
    let mut failures = Vec::new();
    for case in [
        "closure_default_fallback_blocked",
        "closure_nodefault_sessionless_close",
        "tasks_http_authority_http_operator_close",
        "tasks_http_close_browser",
        "tasks_http_close_cookie",
        "tasks_http_close_cookie_foreign_origin",
        "tasks_http_close_cookie_revoked",
        "tasks_http_close_invalid_bearer_garbage",
        "tasks_http_close_none",
    ] {
        let run = run_database();
        let result = runtime().block_on(observe(run.url(), case, &recording(case)));
        run.teardown()?;
        if let Err(error) = result {
            failures.push(format!("{case}: {error:#}"));
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
