#![allow(dead_code)]

#[cfg(unix)]
#[path = "support/dispatch.rs"]
mod dispatch;
mod support;
use support::{TestDb, fixed_now, seed_job};
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
#[cfg(unix)]
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{AgentClaims, Caller, Confinement};
use gobby_core::domain_error::{DomainErrorClass, cli, mcp as mcp_errors};
use gobby_core::grant::{DirectConnections, managed_direct_grant};
use gobby_core::mcp::ToolCaller;
use gobby_cron::protection::ProtectedService;
use gobby_cron::scheduler::{Scheduler, SchedulerConfig};
use gobby_cron::{mcp, service};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use uuid::Uuid;

#[tokio::test]
async fn admitted_cron_history_matches_python_result_and_plain_limit() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::load("catalog_cron_mcp_list_runs".to_owned())?;
    case.seed(&db).await?;
    let family = gobby_cron::family::CronFamily::with_pool(Arc::clone(&db.pool));
    let caller = ToolCaller::ApiKey {
        user_id: Uuid::new_v4().to_string(),
    };
    let arguments = &case.fixture["invocation"]["arguments"];
    let mut result = mcp::call_admitted(
        &db.pool,
        &family,
        None,
        &caller,
        "list_cron_runs",
        arguments,
    )
    .await?;
    assert_eq!(
        result
            .as_object_mut()
            .context("MCP success")?
            .remove("success"),
        Some(Value::Bool(true))
    );
    case.assert_tool_result(&case.fixture["response"]["result"], &result);
    assert!(result.get("next_cursor").is_none());

    let no_runs = mcp::call_admitted(
        &db.pool,
        &family,
        None,
        &caller,
        "list_cron_runs",
        &json!({
            "job_id": arguments["job_id"], "limit": 0
        }),
    )
    .await?;
    assert_eq!(no_runs, json!({"success": true, "runs": [], "count": 0}));
    Ok(())
}

#[tokio::test]
async fn delegated_operations_match_service_vectors() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let id = Uuid::new_v4();
    seed_job(
        &db.client,
        id,
        db.project,
        "service-resolution",
        false,
        fixed_now(),
    )
    .await?;
    for selector in [id.to_string(), "service-resolution".into()] {
        let found = service::resolve_job(&db.client, db.project, &selector).await?;
        assert_eq!(
            found.expect("existing Cron job must resolve").id,
            id.to_string()
        );
        assert!(
            service::resolve_job(&db.client, db.other_project, &selector)
                .await?
                .is_none()
        );
    }
    db.client
        .batch_execute("ALTER TABLE cron_jobs RENAME TO hidden_cron_jobs")
        .await?;
    let error = mcp::call(
        &db.pool,
        db.project,
        &Caller::BreakGlass,
        "get_cron_job",
        &json!({"job_id":id.to_string()}),
    )
    .await
    .expect_err("missing Cron table");
    db.client
        .batch_execute("ALTER TABLE hidden_cron_jobs RENAME TO cron_jobs")
        .await?;
    assert_eq!(error.class(), DomainErrorClass::Internal);
    let rendered = [
        mcp_errors::error_result(&error).to_string(),
        cli::stderr(&error),
    ];
    for message in rendered {
        assert!(!message.contains("cron_jobs"));
        assert!(!message.contains("does not exist"));
        assert!(!message.contains("42P01"));
    }
    for (name, class) in [
        ("get_job_missing", DomainErrorClass::Missing),
        ("create_invalid_cron_expr", DomainErrorClass::Validation),
        ("update_system_row", DomainErrorClass::Forbidden),
        ("delete_job_missing", DomainErrorClass::Missing),
        ("toggle_job_missing", DomainErrorClass::Missing),
        ("update_no_fields", DomainErrorClass::Validation),
        (
            "create_pipeline_task_ref_unknown",
            DomainErrorClass::Missing,
        ),
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = http::Case::load(format!("catalog_cron_mcp_{name}"))?;
        case.seed(&db).await?;
        let invocation = &case.fixture["invocation"];
        let tool = invocation["tool"]
            .as_str()
            .context("recorded MCP operation")?;
        let error = mcp::call(
            &db.pool,
            case.project,
            &Caller::BreakGlass,
            tool,
            &invocation["arguments"],
        )
        .await
        .expect_err("recorded operation rejects");
        assert_eq!(error.class(), class, "{tool}");
    }
    Ok(())
}

#[tokio::test]
async fn recorded_mcp_successes_and_agent_refusals() -> Result<()> {
    for (name, agent, allowed) in [
        ("get_job", false, true),
        ("list_jobs", false, true),
        ("list_runs", false, true),
        ("create_shell", false, true),
        ("update_name", false, true),
        ("toggle_job", false, true),
        ("delete_job", false, true),
        ("run_job", false, true),
        ("create_agent_spawn_token_caller", true, true),
        ("update_non_shell_token_caller", true, true),
        ("create_shell_token_caller", true, false),
        ("update_shell_job_token_caller", true, false),
        ("update_convert_to_shell_token_caller", true, false),
        ("delete_token_caller", true, false),
        ("toggle_token_caller", true, false),
        ("run_job_token_caller", true, false),
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = http::Case::load(format!("catalog_cron_mcp_{name}"))?;
        case.seed(&db).await?;
        let caller = if agent {
            Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: Uuid::new_v4().to_string(),
                project_id: case.project.to_string(),
                machine_id: http::MACHINE.to_string(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            })
        } else {
            Caller::BreakGlass
        };
        let snapshot =
            "SELECT COALESCE(jsonb_agg(to_jsonb(j) ORDER BY j.id), '[]') FROM cron_jobs j";
        let before: Value = db.client.query_one(snapshot, &[]).await?.try_get(0)?;
        let tool = case.fixture["invocation"]["tool"]
            .as_str()
            .context("recorded tool")?;
        let arguments = &case.fixture["invocation"]["arguments"];
        let manual: Option<Arc<gobby_cron::family::ManualRunner>> = if name == "run_job" {
            let writer = db.pool.clone();
            let mut scheduler = Scheduler::new(http::MACHINE, Uuid::new_v4());
            scheduler.reconcile(&writer, fixed_now()).await?;
            let state = Arc::new(Mutex::new((scheduler, writer)));
            Some(Arc::new(move |project, job| {
                let state = Arc::clone(&state);
                Box::pin(async move {
                    let (scheduler, writer) = &mut *state.lock().await;
                    scheduler
                        .manual(
                            writer,
                            project,
                            job,
                            &SchedulerConfig::default(),
                            fixed_now(),
                        )
                        .await
                })
            }))
        } else {
            None
        };
        let result = mcp::call_with_runtime(
            &db.pool,
            case.project,
            &caller,
            tool,
            arguments,
            mcp::Runtime {
                manual: manual.as_deref(),
                files: None,
            },
        )
        .await;
        if allowed {
            let mut result = result?;
            assert_eq!(
                result
                    .as_object_mut()
                    .context("MCP success")?
                    .remove("success"),
                Some(Value::Bool(true))
            );
            let mut expected = case.fixture["response"]["result"].clone();
            if matches!(tool, "list_cron_runs" | "list_cron_jobs") {
                expected["next_cursor"] = Value::Null;
            }
            case.assert_tool_result(&expected, &result);
        } else {
            let error = result.expect_err("Agent mutation must be refused");
            assert_eq!(error.class(), DomainErrorClass::Forbidden, "{name}");
            assert_eq!(
                json!(error.message()),
                case.fixture["response"]["error"],
                "{name}"
            );
            let after: Value = db.client.query_one(snapshot, &[]).await?.try_get(0)?;
            assert_eq!(
                after, before,
                "{name}: refused mutation must leave rows unchanged"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn manual_mcp_refusals_keep_their_cron_codes() -> Result<()> {
    use gobby_cron::admission::ManualAdmission;
    use gobby_cron::family::ManualRunner;

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    type Refusal = Option<fn() -> ManualAdmission>;
    let cases: [(Refusal, &str); 5] = [
        (None, "cron_scheduler_unavailable"),
        (Some(|| ManualAdmission::Missing), "cron_job_not_found"),
        (Some(|| ManualAdmission::Active), "cron_job_already_running"),
        (
            Some(|| ManualAdmission::AtCapacity {
                running: 3,
                maximum: 3,
            }),
            "cron_max_concurrent_jobs",
        ),
        (
            Some(|| ManualAdmission::Retired {
                name: "retired-fixture".into(),
            }),
            "cron_job_retired",
        ),
    ];
    let arguments = json!({"job_id": Uuid::new_v4()});
    let mut outcomes = Vec::new();
    for (refusal, expected) in cases {
        let manual = refusal.map(|outcome| {
            let runner: Arc<ManualRunner> =
                Arc::new(move |_, _| Box::pin(async move { Ok(outcome()) }));
            runner
        });
        let error = mcp::call_with_runtime(
            &db.pool,
            db.project,
            &Caller::BreakGlass,
            "run_cron_job",
            &arguments,
            mcp::Runtime {
                manual: manual.as_deref(),
                files: None,
            },
        )
        .await
        .expect_err("manual admission was refused");
        let code = error.detail().and_then(|detail| detail["code"].as_str());
        outcomes.push((expected, code.map(str::to_owned)));
    }
    assert!(
        outcomes
            .iter()
            .all(|(expected, actual)| actual.as_deref() == Some(*expected)),
        "manual refusal codes (expected, actual): {outcomes:?}"
    );
    db.close().await
}

#[tokio::test]
async fn confined_browser_cannot_use_cron_mcp() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let caller = Caller::BrowserConfined(Confinement {
        user_id: Uuid::new_v4().to_string(),
        project_id: db.project.to_string(),
        session_id: Some(Uuid::new_v4().to_string()),
        run_id: None,
        expires_at: i64::MAX,
    });
    let error = mcp::call(&db.pool, db.project, &caller, "list_cron_jobs", &json!({}))
        .await
        .expect_err("confined browser must be refused even for reads");
    assert_eq!(error.class(), DomainErrorClass::Forbidden);
    Ok(())
}

fn restricted_callers(project: Uuid) -> [(Caller, &'static str); 2] {
    let renewal = Caller::AgentRenewal(AgentClaims {
        kind: "session".into(),
        session_id: Uuid::new_v4().to_string(),
        project_id: project.to_string(),
        machine_id: http::MACHINE.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 1,
    });
    let grant = managed_direct_grant(
        &project.to_string(),
        &http::MACHINE.to_string(),
        &DirectConnections::postgres("postgresql://fixture@127.0.0.1:1/fixture"),
    );
    let runtime = Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer: GrantBearer::BreakGlass,
    }));
    [
        (renewal, "capability_expired"),
        (runtime, "route_not_permitted"),
    ]
}

#[tokio::test]
async fn renewal_and_runtime_grant_cannot_use_cron_http() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let client = db.connect().await?;
    seed_job(
        &client,
        Uuid::new_v4(),
        db.project,
        "refusal",
        false,
        fixed_now(),
    )
    .await?;
    let queried = Arc::new(AtomicBool::new(false));
    let protected = {
        let queried = Arc::clone(&queried);
        ProtectedService(Arc::new(move || {
            queried.store(true, Ordering::Relaxed);
            Box::pin(async { Ok(vec![]) })
        }))
    };
    let family = http::family(&db)?.with_protected(protected);
    let mut mismatches = Vec::new();
    for (caller, expected) in restricted_callers(db.project) {
        for (method, path) in [
            (Method::GET, "/api/cron/jobs"),
            (Method::POST, "/api/cron/jobs"),
            (Method::GET, "/api/admin/cron/protected-runs"),
        ] {
            let request = http::request(method.clone(), path, &json!({}), Some(caller.clone()))?;
            let reply = http::send(&family, request).await?;
            let body = reply.json()?;
            let code = body["code"].as_str();
            if reply.status != StatusCode::UNAUTHORIZED || code != Some(expected) {
                mismatches.push(format!(
                    "{expected}: {method} {path} returned {} {code:?}",
                    reply.status
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(!queried.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn renewal_and_runtime_grant_cannot_use_cron_mcp() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let client = db.connect().await?;
    seed_job(
        &client,
        Uuid::new_v4(),
        db.project,
        "refusal",
        false,
        fixed_now(),
    )
    .await?;
    let mut mismatches = Vec::new();
    for (caller, expected) in restricted_callers(db.project) {
        for tool in ["list_cron_jobs", "create_cron_job"] {
            let result = mcp::call(&db.pool, db.project, &caller, tool, &json!({})).await;
            let refusal = result.as_ref().err().map(|error| {
                let code = error.detail().and_then(|detail| detail["code"].as_str());
                (error.class(), code)
            });
            if refusal != Some((DomainErrorClass::Forbidden, Some(expected))) {
                mismatches.push(format!("{expected}: {tool} returned {refusal:?}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

#[tokio::test]
async fn mcp_pages_and_raw_bytes_keep_continuation_contract() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("list_fifty_five_jobs_unpaged")?;
    case.seed(&db).await?;
    let caller = Caller::BreakGlass;
    let first = mcp::call(
        &db.pool,
        case.project,
        &caller,
        "list_cron_jobs",
        &json!({"project_id":case.project.to_string()}),
    )
    .await
    .expect("MCP must return the first admitted job page");
    assert_eq!(first["count"], 50);
    assert_eq!(first["jobs"].as_array().context("MCP job page")?.len(), 50);
    let cursor = first["next_cursor"]
        .as_str()
        .context("MCP page continuation")?;
    let last = mcp::call(
        &db.pool,
        case.project,
        &caller,
        "list_cron_jobs",
        &json!({"project_id":case.project.to_string(),"cursor":cursor}),
    )
    .await?;
    assert_eq!(last["count"], 5);
    assert_eq!(last["next_cursor"], Value::Null);
    let mut seen = std::collections::HashSet::new();
    for job in first["jobs"]
        .as_array()
        .context("first job page")?
        .iter()
        .chain(last["jobs"].as_array().context("last job page")?)
    {
        assert!(
            seen.insert(job["id"].as_str().context("MCP job ID")?),
            "D3 page repeated a job"
        );
    }
    assert_eq!(seen.len(), 55);
    check_mcp_run_pages().await?;
    #[cfg(unix)]
    check_mcp_output().await?;
    Ok(())
}

async fn check_mcp_run_pages() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::load("catalog_cron_mcp_list_runs_empty".into())?;
    case.seed(&db).await?;
    let job = case.fixture["invocation"]["arguments"]["job_id"]
        .as_str()
        .context("recorded job ID")?;
    let job_id: Uuid = job.parse()?;
    let mut ids: Vec<_> = (0..55).map(|_| Uuid::new_v4()).collect();
    db.client.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, completed_at, status, created_at)
         SELECT id, $1, $2, $3, $3, 'completed', $3 FROM unnest($4::uuid[]) AS ids(id)",
        &[&job_id, &http::MACHINE, &fixed_now(), &ids],
    ).await?;
    ids.sort_unstable_by(|left, right| right.cmp(left));
    let ids: Vec<_> = ids.iter().map(Uuid::to_string).collect();
    let first = mcp::call(
        &db.pool,
        case.project,
        &Caller::BreakGlass,
        "list_cron_runs",
        &json!({"job_id":job,"limit":50}),
    )
    .await?;
    assert_eq!(first["count"], 50);
    assert_run_ids(&first, &ids[..50])?;
    let cursor = first["next_cursor"]
        .as_str()
        .context("first history page cursor")?;
    let last = mcp::call(
        &db.pool,
        case.project,
        &Caller::BreakGlass,
        "list_cron_runs",
        &json!({"job_id":job,"limit":50,"cursor":cursor}),
    )
    .await?;
    assert_eq!(last["count"], 5);
    assert_run_ids(&last, &ids[50..])?;
    assert_eq!(last["next_cursor"], Value::Null);
    let invalid = mcp::call(
        &db.pool,
        case.project,
        &Caller::BreakGlass,
        "list_cron_runs",
        &json!({"job_id":job,"limit":201}),
    )
    .await
    .expect_err("history page maximum");
    assert_eq!(invalid.class(), DomainErrorClass::Validation);
    Ok(())
}

fn assert_run_ids(reply: &Value, expected: &[String]) -> Result<()> {
    let ids: Vec<_> = reply["runs"]
        .as_array()
        .context("MCP run history")?
        .iter()
        .map(|run| run["id"].as_str().context("MCP run ID"))
        .collect::<Result<_>>()?;
    assert_eq!(ids, expected);
    Ok(())
}

#[cfg(unix)]
async fn check_mcp_output() -> Result<()> {
    use gobby_cron::{http_output::CaptureState, output_files::OutputFiles};

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_get_existing")?;
    case.seed(&db).await?;
    let run: Uuid = case.fixture["response"]["body"]["run"]["id"]
        .as_str()
        .context("recorded run ID")?
        .parse()?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    const DEFAULT_BYTES: usize = 65_536;
    const MAX_BYTES: usize = 1_048_576;
    let source = [0, 0xff, b'\n', 0xfe].repeat(MAX_BYTES / 4 + 1);
    let captured = files.capture(run, source.as_slice())?;
    for (requested_offset, requested_length, offset, end) in [
        (None, None, 0, DEFAULT_BYTES),
        (None, Some(MAX_BYTES as u64), 0, MAX_BYTES),
        (Some(MAX_BYTES as u64), Some(2), MAX_BYTES, MAX_BYTES + 2),
        (
            Some(MAX_BYTES as u64 + 2),
            Some(2),
            MAX_BYTES + 2,
            MAX_BYTES + 4,
        ),
    ] {
        let reply = mcp::read_output(
            &db.client,
            case.project,
            run,
            requested_offset,
            requested_length,
            &files,
            || CaptureState::Ready(&captured.facts),
        )
        .await?;
        assert_eq!(
            reply,
            json!({
                "run_id":run.to_string(),
                "offset":offset,
                "data_base64": STANDARD.encode(&source[offset..end]),
                "bytes_returned":end - offset,
                "total_bytes":source.len(),
                "next_offset":(end < source.len()).then_some(end),
            })
        );
    }
    let oversized = mcp::read_output(
        &db.client,
        case.project,
        run,
        None,
        Some(MAX_BYTES as u64 + 1),
        &files,
        || CaptureState::Ready(&captured.facts),
    )
    .await
    .expect_err("raw byte maximum");
    assert_eq!(oversized.class(), DomainErrorClass::Validation);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn shell_completion_persists_capture_on_catalog() -> Result<()> {
    use gobby_cron::executor::{ActionResult, ShellResult};
    use gobby_cron::model::RunStatus;
    use gobby_cron::output_files::OutputFiles;
    use gobby_cron::scheduler::RunOutcome;

    let mut fixture = dispatch::DispatchFixture::open("shell")
        .await?
        .context("shell completion requires an isolated test hub")?;
    let run = fixture.admit().await?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    let capture = files.capture(run, &b"shell output"[..])?;
    let reference = capture.facts.reference.clone();
    let outcome = RunOutcome::Shell(ShellResult {
        action: ActionResult {
            status: RunStatus::Completed,
            output: Some(capture.output),
            error: None,
        },
        capture: capture.facts,
    });
    let completion = fixture
        .scheduler
        .finish(&fixture.db.pool, run, outcome, fixed_now())
        .await;
    if let Err(error) = &completion {
        let row = fixture
            .db
            .client
            .query_one("SELECT status FROM cron_runs WHERE id = $1", &[&run])
            .await?;
        let status: String = row.get(0);
        let columns = fixture
            .db
            .client
            .prepare("SELECT output_bytes_seen, output_truncated, output_raw_ref FROM cron_runs")
            .await;
        anyhow::bail!(
            "shell completion failed ({error}), run status {status}, catalog: {columns:?}"
        );
    }
    assert!(completion?, "shell completion must update the admitted run");
    let row = fixture
        .db
        .client
        .query_one(
            "SELECT status, output_bytes_seen, output_truncated, output_raw_ref
             FROM cron_runs WHERE id = $1",
            &[&run],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "completed");
    assert_eq!(row.get::<_, i64>(1), 12);
    assert!(!row.get::<_, bool>(2));
    assert_eq!(row.get::<_, String>(3), reference);

    let legacy = fixture.admit().await?;
    assert_eq!(fixture.run(legacy).await?.id, legacy.to_string());
    let row = fixture
        .db
        .client
        .query_one(
            "SELECT output_bytes_seen, output_truncated, output_raw_ref
             FROM cron_runs WHERE id = $1",
            &[&legacy],
        )
        .await?;
    assert_eq!(row.get::<_, Option<i64>>(0), None);
    assert_eq!(row.get::<_, Option<bool>>(1), None);
    assert_eq!(row.get::<_, Option<String>>(2), None);

    let dsn = fixture.db.url().to_owned();
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new("uv")
            .args(["run", "--no-sync", "python", "-c", CHECK_PYTHON_RUNS])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .env("GOBBY_TEST_PROTECT", "1")
            .env("DATABASE_URL", dsn)
            .args([run.to_string(), legacy.to_string()])
            .output()
    })
    .await??;
    assert!(status.status.success(), "Python must read both cron runs");
    Ok(())
}

#[cfg(unix)]
const CHECK_PYTHON_RUNS: &str = r#"
import os
import sys

from gobby.storage.cron import CronJobStorage
from gobby.storage.hub.postgres import PostgresHubDatabase

database = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    store = CronJobStorage(database)
    captured = store.get_run(sys.argv[1])
    assert captured is not None and captured.status == "completed"
    assert captured.output == "shell output"
    legacy = store.get_run(sys.argv[2])
    assert legacy is not None and legacy.status == "pending"
    assert legacy.output is None
finally:
    database.close()
"#;

#[cfg(unix)]
#[tokio::test]
async fn mcp_tool_reads_committed_output_with_project_scope() -> Result<()> {
    use axum::body::to_bytes;
    use axum::http::Request;
    use gobby_cron::http_output::serve_stored_output;
    use gobby_cron::output_files::OutputFiles;

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_get_existing")?;
    case.seed(&db).await?;
    let run: Uuid = case.fixture["response"]["body"]["run"]["id"]
        .as_str()
        .context("recorded run ID")?
        .parse()?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    const DEFAULT_BYTES: usize = 65_536;
    const MAX_BYTES: usize = 1_048_576;
    let source = [0, 0xff, b'\n', 0xfe].repeat(MAX_BYTES / 4 + 1);
    let capture = files.capture(run, source.as_slice())?;

    let bytes_seen = i64::try_from(capture.facts.bytes_seen)?;
    assert_eq!(
        db.client
            .execute(
                "UPDATE cron_runs SET output_bytes_seen = $2, output_truncated = $3,
                    output_raw_ref = $4 WHERE id = $1",
                &[
                    &run,
                    &bytes_seen,
                    &capture.facts.truncated,
                    &capture.facts.reference
                ],
            )
            .await?,
        1
    );

    let runtime = || mcp::Runtime {
        files: Some(&files),
        ..mcp::Runtime::default()
    };
    for (arguments, start, end) in [
        (json!({"run_id": run}), 0, DEFAULT_BYTES),
        (json!({"run_id": run, "length": MAX_BYTES}), 0, MAX_BYTES),
        (
            json!({"run_id": run, "offset": MAX_BYTES, "length": 8}),
            MAX_BYTES,
            source.len(),
        ),
    ] {
        let reply = mcp::call_with_runtime(
            &db.pool,
            case.project,
            &Caller::BreakGlass,
            "get_cron_run_output",
            &arguments,
            runtime(),
        )
        .await
        .context("native tool reads committed capture")?;
        assert_eq!(
            reply,
            json!({
                "run_id": run,
                "offset": start,
                "data_base64": STANDARD.encode(&source[start..end]),
                "bytes_returned": end - start,
                "total_bytes": source.len(),
                "next_offset": (end < source.len()).then_some(end),
            })
        );
    }

    for (project, arguments, expected) in [
        (
            case.project,
            json!({"run_id": run, "length": MAX_BYTES + 1}),
            DomainErrorClass::Validation,
        ),
        (
            db.other_project,
            json!({"run_id": run}),
            DomainErrorClass::Missing,
        ),
    ] {
        let error = mcp::call_with_runtime(
            &db.pool,
            project,
            &Caller::BreakGlass,
            "get_cron_run_output",
            &arguments,
            runtime(),
        )
        .await
        .expect_err("invalid range or foreign project must refuse");
        assert_eq!(error.class(), expected);
    }

    let (request, ()) = Request::get(format!("/api/cron/runs/{run}/output"))
        .header("range", "bytes=1-3")
        .body(())?
        .into_parts();
    let response = serve_stored_output(&db.client, case.project, run, &request, Some(&files)).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        to_bytes(response.into_body(), 3).await?.as_ref(),
        &source[1..4]
    );

    let unavailable = serve_stored_output(&db.client, case.project, run, &request, None).await;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    let unavailable = mcp::call_with_runtime(
        &db.pool,
        case.project,
        &Caller::BreakGlass,
        "get_cron_run_output",
        &json!({"run_id": run}),
        mcp::Runtime::default(),
    )
    .await
    .expect_err("stored output requires an available output store");
    assert_eq!(unavailable.class(), DomainErrorClass::Unavailable);
    Ok(())
}
