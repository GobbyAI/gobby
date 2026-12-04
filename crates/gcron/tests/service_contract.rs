#![allow(dead_code)]

mod support;
use support::{TestDb, fixed_now, seed_job};
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
#[cfg(unix)]
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainErrorClass, cli, mcp as mcp_errors};
use gobby_cron::{mcp, service};
use serde_json::{Value, json};
use uuid::Uuid;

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
    let mut broken = db.connect().await?;
    broken
        .batch_execute("SET search_path TO pg_catalog")
        .await?;
    let error = mcp::call(
        &mut broken,
        db.project,
        &Caller::BreakGlass,
        "get_cron_job",
        &json!({"job_id":id.to_string()}),
    )
    .await
    .expect_err("missing Cron table");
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
            &mut db.connect().await?,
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
async fn mcp_pages_and_raw_bytes_keep_continuation_contract() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("list_fifty_five_jobs_unpaged")?;
    case.seed(&db).await?;
    let mut db_client = db.connect().await?;
    let caller = Caller::BreakGlass;
    let first = mcp::call(
        &mut db_client,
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
        &mut db_client,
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
    let mut writer = db.connect().await?;
    let first = mcp::call(
        &mut writer,
        case.project,
        &Caller::BreakGlass,
        "list_cron_runs",
        &json!({"job_id":job}),
    )
    .await?;
    assert_eq!(first["count"], 50);
    assert_run_ids(&first, &ids[..50])?;
    let cursor = first["next_cursor"]
        .as_str()
        .context("first history page cursor")?;
    let last = mcp::call(
        &mut writer,
        case.project,
        &Caller::BreakGlass,
        "list_cron_runs",
        &json!({"job_id":job,"cursor":cursor}),
    )
    .await?;
    assert_eq!(last["count"], 5);
    assert_run_ids(&last, &ids[50..])?;
    assert_eq!(last["next_cursor"], Value::Null);
    let invalid = mcp::call(
        &mut writer,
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
