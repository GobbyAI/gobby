use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Request};
use chrono::{TimeZone, Utc};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::feedback_tools::FeedbackTools;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry, Upstream};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_obs::feedback::{FeedbackConfig, FeedbackReviewService};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_postgres::Client;
use uuid::{Uuid, uuid};

use crate::cron_browser::http::{Case, MACHINE};
use crate::cron_fixture::TestDb;
use crate::obs_feedback_routes::{open_db, seed_operator};
use crate::obs_periodic::lease_writer;

const SERVER: &str = "gobby-feedback";
const SUBMIT: &str = "submit_review";
const OBSERVATIONS: &str = "get_review_observations";
const RESULTS: &str = "get_review_results";
const OPERATOR: Uuid = uuid!("21000000-0000-4000-8000-000000000001");
const CALLER_SESSION: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d01");
pub(super) const REVIEWER_RUN: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d31");
const OTHER_SESSION: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d02");
const OTHER_REVIEWER: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d32");
const PROJECT: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d00");
const RUN: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000d41");
const FIRST: &str = "0b5f0000-0000-4000-8000-000000000d11";
const SECOND: &str = "0b5f0000-0000-4000-8000-000000000d12";
const PRIVATE_MARKER: &str = "private-feedback-fixture-marker";
pub(super) const ACCEPTED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/feedback_inprocess/feedback_submit_review_accepted.json"
));

struct AllowFeedback;

impl PreDispatch for AllowFeedback {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

struct AdmittedSessions(Arc<Pool>);

impl CallerSessions for AdmittedSessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let authority = EffectAuthority::from_verified(inbound, &self.0)
                .await
                .ok()?;
            let (session, project) = match inbound.extensions.get::<Admission>()? {
                Admission::Admitted(Caller::Browser { .. }) => (String::new(), None),
                Admission::Admitted(Caller::Agent(claims)) => {
                    (claims.session_id.clone(), Some(claims.project_id.clone()))
                }
                _ => return None,
            };
            Some(CallContext::new(session, project).with_authority(authority))
        })
    }
}

struct NoProxy;

impl Upstream for NoProxy {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async { panic!("explicitly selected feedback tool reached the proxy") })
    }
}

#[derive(Clone, Default)]
struct TraceOutput(Arc<Mutex<Vec<u8>>>);

impl Write for TraceOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("test trace buffer").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn operator() -> Parts {
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Browser {
            user_id: OPERATOR.to_string(),
        }));
    inbound
        .extensions
        .insert(VerifiedCredential::BrowserCookie("fixture".into()));
    inbound
}

fn reviewer(session: Uuid, project: Uuid, agent_run: Uuid) -> Parts {
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Agent(AgentClaims {
            kind: "agent_run".into(),
            session_id: session.to_string(),
            project_id: project.to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some(agent_run.to_string()),
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        })));
    inbound.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer feedback-test-admission"),
        bound: HeaderMap::new(),
    });
    inbound
}

pub(super) fn service(pool: Arc<Pool>, root: &TempDir) -> FeedbackReviewService {
    FeedbackReviewService::new(
        pool,
        FeedbackConfig {
            project_root: root.path().into(),
            prompt_name: "fixture-review-prompt".into(),
            max_rows_per_run: 10,
            max_tasks_per_run: 10,
            reviewer_timeout: Duration::from_secs(5),
        },
    )
}

fn gateway(pool: Arc<Pool>, service: FeedbackReviewService) -> Result<CallEntry> {
    let registry = ToolRegistry::new(vec![Box::new(FeedbackTools::new(service))])?;
    let table = BackendTable::new(
        [SUBMIT, OBSERVATIONS, RESULTS].map(|tool| (ToolKey::new(SERVER, tool), Backend::Native)),
        Some(Arc::new(AllowFeedback)),
    )?;
    let tools = NativeTools::new(registry, table, Arc::new(AdmittedSessions(pool)));
    Ok(CallEntry::new(
        Arc::new(tools),
        Arc::new(Registry::new()),
        Arc::new(NoProxy),
    ))
}

async fn call(entry: &CallEntry, inbound: &Parts, tool: &str, arguments: Value) -> Result<Value> {
    let arguments = arguments
        .as_object()
        .context("tool argument object")?
        .clone();
    entry
        .call(EntryCall {
            inbound,
            scope: None,
            call_id: None,
            session_ref: "",
            project: None,
            call: CanonicalCall {
                server: SERVER.into(),
                tool: tool.into(),
                arguments,
            },
        })
        .await
        .context("feedback gateway did not dispatch the selected tool")
}

async fn replay_tool(name: &str) -> Result<()> {
    let case = Case::load(name.into())?;
    let db = open_db().await?;
    seed_operator(&db).await?;
    if case.fixture["seed"].is_array() {
        case.seed_rows(&db).await?;
    }
    let root = tempfile::tempdir()?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let gateway = gateway(Arc::clone(&pool), service(pool, &root))?;
    let inbound = match case.fixture["credential"].as_str() {
        Some("operator") => operator(),
        Some("session:caller") => {
            db.client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'feedback-replay-project')",
                    &[&case.project],
                )
                .await?;
            db.client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1, 'feedback-replay-session', $2, 'claude', $3, 'active', 1)",
                    &[&CALLER_SESSION, &MACHINE, &case.project],
                )
                .await?;
            db.client
                .execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, prompt, agent_name)
                     VALUES ($1, $2, $3, $3, 'claude', 'Synthetic', 'fixture')",
                    &[&REVIEWER_RUN, &MACHINE, &CALLER_SESSION],
                )
                .await?;
            reviewer(CALLER_SESSION, case.project, REVIEWER_RUN)
        }
        other => anyhow::bail!("unexpected feedback MCP credential {other:?}"),
    };
    let invocation = &case.fixture["invocation"];
    let tool = invocation["tool"].as_str().context("feedback tool name")?;
    let result = call(&gateway, &inbound, tool, invocation["arguments"].clone()).await?;
    let expected = &case.fixture["response"];
    if expected["success"] == true {
        case.assert_tool_result(&expected["result"], &result);
    } else {
        assert_eq!(result, *expected, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn feedback_tool_gateway_matches_recorded_reads() -> Result<()> {
    for name in [
        "obs_mcp_feedback_tool_observations_seeded",
        "obs_mcp_feedback_tool_observations_unknown_run",
        "obs_mcp_feedback_tool_results_completed",
        "obs_mcp_feedback_tool_results_partial",
    ] {
        replay_tool(name).await?;
    }
    Ok(())
}

#[tokio::test]
async fn feedback_tool_gateway_matches_recorded_sessionless_submit() -> Result<()> {
    replay_tool("obs_mcp_feedback_tool_submit_no_session").await?;
    Ok(())
}

#[tokio::test]
async fn feedback_tool_gateway_matches_recorded_unknown_run_submit() -> Result<()> {
    replay_tool("obs_mcp_feedback_tool_submit_unknown_run").await?;
    Ok(())
}

#[tokio::test]
async fn feedback_mcp_has_three_proxy_default_tools() -> Result<()> {
    let db = open_db().await?;
    let root = tempfile::tempdir()?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let registry = ToolRegistry::new(vec![Box::new(FeedbackTools::new(service(pool, &root)))])?;
    let mut names: Vec<_> = registry.tools(SERVER).map(|tool| tool.name()).collect();
    names.sort_unstable();
    assert_eq!(names, [OBSERVATIONS, RESULTS, SUBMIT]);
    let defaults = BackendTable::compiled_default(&registry);
    for tool in names {
        assert_eq!(defaults.backend(SERVER, tool), Backend::Proxy);
    }
    Ok(())
}

pub(super) async fn seed_submission(db: &TestDb) -> Result<()> {
    seed_operator(db).await?;
    db.client
        .batch_execute(
            "INSERT INTO projects (id, name) VALUES
                 ('0b5f0000-0000-4000-8000-000000000d00', 'gobby');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ('0b5f0000-0000-4000-8000-000000000d01', 'fixture-reviewer',
                     '21000000-0000-4000-8000-000000000002', 'claude',
                     '0b5f0000-0000-4000-8000-000000000d00', 'active', 7),
                    ('0b5f0000-0000-4000-8000-000000000d02', 'fixture-other-reviewer',
                     '21000000-0000-4000-8000-000000000002', 'claude',
                     '0b5f0000-0000-4000-8000-000000000d00', 'active', 8);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, agent_name)
             VALUES ('0b5f0000-0000-4000-8000-000000000d31',
                     '21000000-0000-4000-8000-000000000002',
                     '0b5f0000-0000-4000-8000-000000000d01',
                     '0b5f0000-0000-4000-8000-000000000d01', 'claude', 'Synthetic', 'fixture'),
                    ('0b5f0000-0000-4000-8000-000000000d32',
                     '21000000-0000-4000-8000-000000000002',
                     '0b5f0000-0000-4000-8000-000000000d01',
                     '0b5f0000-0000-4000-8000-000000000d02', 'claude', 'Synthetic', 'fixture');
             INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact,
                                           frequency, created_at)
             VALUES ('0b5f0000-0000-4000-8000-000000000d11',
                     '0b5f0000-0000-4000-8000-000000000d01', 'survey', 'friction',
                     'synthetic evidence 1', 'synthetic impact', 'repeated', '2026-08-01T12:00:00Z'),
                    ('0b5f0000-0000-4000-8000-000000000d12',
                     '0b5f0000-0000-4000-8000-000000000d01', 'survey', 'friction',
                     'synthetic evidence 2', 'synthetic impact', 'repeated', '2026-08-01T12:01:00Z');",
        )
        .await?;
    Ok(())
}

pub(super) fn arguments(recorded: &Value) -> Result<Value> {
    let raw = serde_json::to_string(&recorded["request"]["arguments"])?;
    Ok(serde_json::from_str(
        &raw.replace("@run_id@", &RUN.to_string())
            .replace("@feedback:1@", FIRST)
            .replace("@feedback:2@", SECOND),
    )?)
}

async fn assigned_gateway(db: &TestDb, root: &TempDir) -> Result<(CallEntry, Arc<Pool>)> {
    seed_submission(db).await?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let service = service(Arc::clone(&pool), root);
    let now = Utc
        .with_ymd_and_hms(2026, 8, 1, 13, 0, 0)
        .single()
        .context("fixture timestamp")?;
    service.freeze_batch(RUN, false, now).await?;
    service.assign_reviewer(RUN, REVIEWER_RUN).await?;
    Ok((gateway(Arc::clone(&pool), service)?, pool))
}

async fn effects(client: &Client) -> Result<Value> {
    let row = client
        .query_one(
            "SELECT jsonb_build_object(
                 'run', (SELECT to_jsonb(r) FROM feedback_review_runs r WHERE id = $1),
                 'feedback', (SELECT jsonb_agg(to_jsonb(f) ORDER BY id) FROM session_feedback f),
                 'tasks', (SELECT count(*) FROM tasks))",
            &[&RUN],
        )
        .await?;
    Ok(row.get(0))
}

#[tokio::test]
async fn feedback_tools_authorize_only_the_live_assigned_reviewer() -> Result<()> {
    let db = open_db().await?;
    let root = tempfile::tempdir()?;
    let (entry, pool) = assigned_gateway(&db, &root).await?;
    let recorded = serde_json::from_str(ACCEPTED)?;
    let args = arguments(&recorded)?;
    let assigned = reviewer(CALLER_SESSION, PROJECT, REVIEWER_RUN);
    let query = json!({"run_id": RUN, "limit": 1});
    let page = call(&entry, &assigned, OBSERVATIONS, query.clone()).await?;
    assert_eq!(page["run_id"], RUN.to_string());
    assert_eq!(page["observations"][0]["id"], FIRST);
    let other = reviewer(OTHER_SESSION, PROJECT, OTHER_REVIEWER);
    let mut spoofed = args.clone();
    spoofed["session_id"] = json!(CALLER_SESSION);
    spoofed["project_id"] = json!(PROJECT);
    spoofed["agent_run_id"] = json!(REVIEWER_RUN);
    let before = effects(&db.client).await?;
    let mut wrong_run = args.clone();
    wrong_run["run_id"] = json!("0b5f0000-0000-4000-8000-000000000fff");
    let denied = call(&entry, &assigned, SUBMIT, wrong_run).await?;
    assert_eq!(denied["success"], false);
    for tool in [OBSERVATIONS, RESULTS] {
        let denied = call(&entry, &other, tool, query.clone()).await?;
        assert_eq!(denied["success"], false, "{tool}");
    }
    let denied = call(&entry, &other, SUBMIT, spoofed).await?;
    assert_eq!(denied["success"], false);
    assert_eq!(effects(&db.client).await?, before);

    db.client.batch_execute("BEGIN").await?;
    db.client
        .execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = $1",
            &[&REVIEWER_RUN],
        )
        .await?;
    let retiring = tokio::time::timeout(
        Duration::from_secs(4),
        call(&entry, &assigned, SUBMIT, args.clone()),
    )
    .await;
    db.client.batch_execute("COMMIT").await?;
    let denied = retiring.context("submission waited for a retiring reviewer")??;
    assert_eq!(denied["success"], false);
    assert_eq!(denied["error"], "Feedback review submission was refused");
    assert_eq!(effects(&db.client).await?, before);
    assert!(!root.path().join(".gobby/reports/feedback").exists());
    let denied = call(&entry, &assigned, SUBMIT, args.clone()).await?;
    assert_eq!(denied["success"], false);
    let denied = call(&entry, &assigned, OBSERVATIONS, query.clone()).await?;
    assert_eq!(denied["success"], false);
    assert_eq!(effects(&db.client).await?, before);
    db.client
        .execute(
            "UPDATE agent_runs SET status = 'pending' WHERE id = $1",
            &[&REVIEWER_RUN],
        )
        .await?;
    db.client
        .execute(
            "UPDATE feedback_review_runs
             SET actions = jsonb_set(actions, '{reviewer_agent_run_id}', to_jsonb($2::text))
             WHERE id = $1",
            &[&RUN, &OTHER_REVIEWER.to_string()],
        )
        .await?;
    let replaced = effects(&db.client).await?;
    let denied = call(&entry, &assigned, SUBMIT, args.clone()).await?;
    assert_eq!(denied["success"], false);
    let denied = call(&entry, &assigned, RESULTS, query).await?;
    assert_eq!(denied["success"], false);
    assert_eq!(effects(&db.client).await?, replaced);
    pool.revoke_fence();
    let mut args = args;
    args["summary_md"] = json!(PRIVATE_MARKER);
    let output = TraceOutput::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let refused = {
        let _capture = tracing::subscriber::set_default(subscriber);
        call(&entry, &other, SUBMIT, args).await?
    };
    assert_eq!(refused["success"], false);
    assert!(!refused.to_string().contains(PRIVATE_MARKER));
    assert!(
        !String::from_utf8_lossy(&output.0.lock().expect("test trace buffer"))
            .contains(PRIVATE_MARKER)
    );
    assert_eq!(effects(&db.client).await?, replaced);
    assert_eq!(replaced["run"]["findings"], Value::Null);
    assert!(!root.path().join(".gobby/reports/feedback").exists());
    Ok(())
}

async fn wait_for_submitters(client: &Client) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            client
                .query_one("SELECT pg_stat_clear_snapshot()", &[])
                .await?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event_type = 'Lock'
                       AND application_name = 'gobby-gdaemon-obs-test'
                       AND query ILIKE '%feedback_review_runs%'",
                    &[],
                )
                .await?;
            if row.get::<_, i64>(0) == 2 {
                return Ok::<_, tokio_postgres::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("both feedback submissions must reach the database contention boundary")??;
    Ok(())
}

#[tokio::test]
async fn feedback_concurrent_gateway_submits_return_one_durable_result() -> Result<()> {
    let db = open_db().await?;
    let root = tempfile::tempdir()?;
    let (entry, pool) = assigned_gateway(&db, &root).await?;
    let entry = Arc::new(entry);
    let recorded = serde_json::from_str(ACCEPTED)?;
    let args = arguments(&recorded)?;
    let before = effects(&db.client).await?;
    db.client
        .batch_execute(
            "CREATE TABLE fixture_submissions (run_id uuid);
             CREATE FUNCTION fixture_record_submission() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO fixture_submissions VALUES (NEW.id);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER fixture_count_submission
             AFTER UPDATE OF findings ON feedback_review_runs
             FOR EACH ROW EXECUTE FUNCTION fixture_record_submission();",
        )
        .await?;
    db.client.batch_execute("BEGIN").await?;
    db.client
        .query_one(
            "SELECT id FROM feedback_review_runs WHERE id = $1 FOR UPDATE",
            &[&RUN],
        )
        .await?;
    let submit = || {
        let entry = Arc::clone(&entry);
        let args = args.clone();
        tokio::spawn(async move {
            let inbound = reviewer(CALLER_SESSION, PROJECT, REVIEWER_RUN);
            call(&entry, &inbound, SUBMIT, args).await
        })
    };
    let first = submit();
    let second = submit();
    let reached = wait_for_submitters(&db.client).await;
    db.client.batch_execute("COMMIT").await?;
    reached?;
    let first = first.await??;
    let second = second.await??;
    assert_eq!(second, first);
    let report = Path::new(
        first["report_path"]
            .as_str()
            .context("accepted report path")?,
    );
    #[cfg(unix)]
    let metadata = fs::metadata(report)?;
    assert_eq!(first["run_id"], RUN.to_string());
    assert_eq!(
        fs::read_to_string(report)?,
        recorded["side_effects"]["report"]
    );
    let after = effects(&db.client).await?;
    assert_eq!(after["run"]["findings"], args["findings"]);
    assert_eq!(after["feedback"], before["feedback"]);
    assert_eq!(after["tasks"], before["tasks"]);

    let restarted = gateway(Arc::clone(&pool), service(pool, &root))?;
    let inbound = reviewer(CALLER_SESSION, PROJECT, REVIEWER_RUN);
    let retry = call(&restarted, &inbound, SUBMIT, args).await?;
    assert_eq!(retry, first);
    assert_eq!(effects(&db.client).await?, after);
    #[cfg(unix)]
    assert_eq!(fs::metadata(report)?.ino(), metadata.ino());
    let writes = db
        .client
        .query_one("SELECT count(*) FROM fixture_submissions", &[])
        .await?;
    assert_eq!(writes.get::<_, i64>(0), 1);
    Ok(())
}
