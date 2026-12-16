//! The dormant `gobby-tasks-ops` `reindex_tasks` (`mcp_proxy/tools/tasks/_search.py:183-205`,
//! `search/keyword.py` `BM25SearchBackend.get_stats`).
//!
//! Python rebuilds nothing: it resolves the project filter, where an unknown project is the
//! answer, then reports the row count of the whole `tasks` table under a fixed message. The
//! message always says 0 because Python reads an `item_count` key its stats never carry.
//!
//! Oracles: the descriptor, brief and listing place come from the recorded
//! `tasks_mcp_schema_reindex_tasks` and `tasks_mcp_list_tools_gobby_tasks_ops` cases; the
//! answers from the recorded REST cases (all projects, the caller's project, an unknown
//! project). The rest pins Python's resolution beyond the recordings: the count ignores the
//! filter, no caller is refused, and a failing count answers 0 (`search/keyword.py:190-205`).
mod support;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_tasks::mcp::{compose, read_fragments, reindex_candidate_fragments, write_fragments};
use serde_json::{Value, json};
use tokio_postgres::Client;

use support::{FOREIGN_PROJECT, PROJECT, with_database_url};

const OPS: &str = "gobby-tasks-ops";
const TOOL: &str = "reindex_tasks";
const MACHINE: &str = "7d000000-0000-4000-8000-000000000001";
const APPLICATION: &str = "gobby-gdaemon-reindex-tool-test";
/// The ops reads already native, which the tool must list around.
const READS: [&str; 3] = ["get_affected_files", "find_file_overlaps", "get_artifacts"];
/// The caller's project in the recorded unknown-project case, which records no project id.
const UNKNOWN_CASE_PROJECT: &str = "7d000000-0000-4000-8000-000000000010";
const MESSAGE: &str = "Search index rebuilt with 0 tasks";

macro_rules! contract {
    ($name:literal) => {
        include_str!(concat!("../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! seed {
    ($name:literal) => {
        Some(include_str!(concat!(
            "../../../tests/contracts/v3/seeds/",
            $name,
            ".sql"
        )))
    };
}

struct Case {
    name: &'static str,
    /// The caller's project, then any other project the seed names.
    projects: &'static [&'static str],
    json: &'static str,
    sql: Option<&'static str>,
}

fn parsed(json: &str) -> Value {
    serde_json::from_str(json).expect("recorded case")
}

fn structured(json: &str) -> Value {
    parsed(json)["response"]["result"]["structuredContent"].clone()
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "tasks_ops_reindex_tasks_all_projects",
            projects: &[
                "00f4de97-d3d8-533d-9414-aac8ce07ae04",
                "05849832-cc1e-599f-a738-960b4d06d102",
            ],
            json: contract!("tasks_ops_reindex_tasks_all_projects"),
            sql: seed!("tasks_ops_reindex_tasks_all_projects"),
        },
        Case {
            name: "tasks_ops_reindex_tasks_project",
            projects: &["116223f2-cf21-55d1-9499-3d0a69f115d3"],
            json: contract!("tasks_ops_reindex_tasks_project"),
            sql: seed!("tasks_ops_reindex_tasks_project"),
        },
        Case {
            name: "tasks_ops_reindex_tasks_unknown_project",
            projects: &[UNKNOWN_CASE_PROJECT],
            json: contract!("tasks_ops_reindex_tasks_unknown_project"),
            sql: None,
        },
    ]
}

/// The answer of Python's REST tool route to a tool's bare `result`
/// (`servers/routes/mcp/endpoints/execution.py:79-92`, `:141-193`).
fn rest_payload(result: Value) -> Value {
    let failed = classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed;
    match result {
        Value::Object(mut map) if failed => {
            map.insert("success".to_owned(), Value::Bool(false));
            Value::Object(map)
        }
        result if failed => panic!("a failed result that is no mapping: {result}"),
        result if result.get("success") == Some(&Value::Bool(true)) => result,
        result => json!({"success": true, "result": result}),
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: APPLICATION.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn candidate(pool: &Arc<Pool>) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(compose(reindex_candidate_fragments(
        Arc::clone(pool),
    )))?)
}

fn session_context(session: &str, project: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            project_id: project.to_owned(),
            user_id: None,
        }),
        ..Default::default()
    }
}

/// A caller in the support seed's primary project, with no session.
fn project_context() -> ToolContext {
    ToolContext {
        project_id: Some(PROJECT.to_owned()),
        ..Default::default()
    }
}

/// The current machine, which the replayed sessions run on.
async fn seed_machine(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'reindex-tool@example.invalid', 'reindex tool',
                        'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT '{MACHINE}'::uuid, 'current', owner.id FROM owner;"
        ))
        .await?;
    Ok(())
}

/// Empty the `tasks` table, as the recorder runs each case on its own daemon, then seed the
/// case's projects, its credential's session (the caller) and its seed SQL.
async fn replay(client: &Client, case: &Case) -> Result<ToolContext> {
    let recorded = parsed(case.json);
    let label = recorded["credential"]
        .as_str()
        .and_then(|credential| credential.strip_prefix("session:"))
        .context("session credential")?;
    client.batch_execute("TRUNCATE tasks CASCADE").await?;
    for (index, project) in case.projects.iter().enumerate() {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[project, &format!("{}-{index}", case.name)],
            )
            .await?;
    }
    let home = case.projects[0];
    let session: String = client
        .query_one(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'claude', $3::text::uuid, 'active', 1)
             RETURNING id::text",
            &[&format!("{}/{label}", case.name), &MACHINE, &home],
        )
        .await?
        .get(0);
    if let Some(sql) = case.sql {
        client.batch_execute(sql).await?;
    }
    Ok(session_context(&session, home))
}

async fn call(registry: &ToolRegistry, context: ToolContext, args: Value) -> Result<Value> {
    registry
        .call(OPS, TOOL, context, args)
        .await
        .map_err(|error| anyhow::anyhow!("{TOOL}: {error}"))
}

async fn task_count(client: &Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM tasks", &[])
        .await?
        .get(0))
}

fn answer(count: i64) -> Value {
    json!({
        "message": MESSAGE,
        "stats": {
            "backend_type": "pg_search_bm25",
            "table": "tasks",
            "document_count": count,
            "fitted": true,
        },
    })
}

#[test]
fn reindex_descriptor_matches_python_listing_and_stays_dormant() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    assert!(production.tool(OPS, TOOL).is_none(), "{TOOL} is dormant");
    // Contributed after the reads: the order comes from the slot, never the contribution order.
    let mut fragments = read_fragments(Arc::clone(&pool));
    fragments.extend(reindex_candidate_fragments(pool));
    let registry = ToolRegistry::new(compose(fragments))?;
    let listing = structured(contract!("tasks_mcp_list_tools_gobby_tasks_ops"))["tools"]
        .as_array()
        .context("recorded tools")?
        .clone();
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| *name == TOOL || READS.contains(name))
        .collect();
    let actual: Vec<&str> = registry.tools(OPS).map(|tool| tool.name()).collect();
    assert_eq!(actual, expected);
    let registered = registry.tool(OPS, TOOL).context("reindex tool")?;
    let schema = structured(contract!("tasks_mcp_schema_reindex_tasks"))["tool"].clone();
    let listed = listing
        .iter()
        .find(|entry| entry["name"] == TOOL)
        .context("reindex tool in recording")?;
    assert_eq!(schema["name"], TOOL);
    assert_eq!(registered.description(), schema["description"]);
    assert_eq!(registered.input_schema(), &schema["inputSchema"]);
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    // The tool changes nothing: it only counts rows.
    assert!(registered.read_only());
    Ok(())
}

#[test]
fn reindex_replays_python_cases() -> Result<()> {
    with_database_url(async |client, url| {
        seed_machine(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        for case in cases() {
            let recorded = parsed(case.json);
            let context = replay(&client, &case).await?;
            let arguments = recorded["invocation"]["arguments"].clone();
            let answer = rest_payload(call(&registry, context, arguments).await?);
            assert_eq!(answer, recorded["response"], "{}", case.name);
            assert_eq!(
                answer.to_string(),
                recorded["response"].to_string(),
                "{}",
                case.name
            );
        }
        Ok(())
    })
}

/// Python counts the whole table whatever project the call names: the filter only refuses an
/// unknown project.
#[test]
fn reindex_counts_every_task_whatever_the_filter() -> Result<()> {
    with_database_url(async |client, url| {
        let registry = candidate(&pool(&url)?)?;
        let total = task_count(&client).await?;
        let in_primary: i64 = client
            .query_one(
                "SELECT count(*) FROM tasks WHERE project_id = $1::text::uuid",
                &[&PROJECT],
            )
            .await?
            .get(0);
        assert!(
            total > in_primary,
            "the support seed holds tasks in two projects"
        );
        for args in [
            json!({}),
            json!({"all_projects": true}),
            json!({"project": "seed-other"}),
            json!({"project": FOREIGN_PROJECT}),
            json!({"project": "seed-primary", "all_projects": true}),
        ] {
            assert_eq!(
                call(&registry, project_context(), args.clone()).await?,
                answer(total),
                "{args}"
            );
        }
        Ok(())
    })
}

/// Python checks no caller: a call with no caller, session or project still answers.
#[test]
fn reindex_answers_without_a_caller() -> Result<()> {
    with_database_url(async |client, url| {
        let registry = candidate(&pool(&url)?)?;
        let total = task_count(&client).await?;
        assert_eq!(
            call(&registry, ToolContext::default(), json!({})).await?,
            answer(total)
        );
        Ok(())
    })
}

/// A named project resolves among active projects before `all_projects` is read, so a deleted
/// or unknown one refuses even beside `all_projects`.
#[test]
fn reindex_refuses_a_deleted_or_unknown_project() -> Result<()> {
    with_database_url(async |client, url| {
        let registry = candidate(&pool(&url)?)?;
        client
            .execute(
                "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&FOREIGN_PROJECT],
            )
            .await?;
        for reference in ["seed-other", FOREIGN_PROJECT, "synthetic-missing-project"] {
            for args in [
                json!({"project": reference}),
                json!({"project": reference, "all_projects": true}),
            ] {
                assert_eq!(
                    call(&registry, project_context(), args.clone()).await?,
                    json!({"error": format!("Project not found: {reference}")}),
                    "{args}"
                );
            }
        }
        Ok(())
    })
}

/// Python's `get_stats` answers 0 for a count that fails, the unreachable database included,
/// while a named project, which Python resolves in the database first, raises.
#[test]
fn reindex_answers_zero_when_the_count_fails() -> Result<()> {
    let registry = candidate(&pool("postgresql://test@127.0.0.1:1/test")?)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for args in [json!({}), json!({"all_projects": true})] {
        assert_eq!(
            runtime.block_on(call(&registry, project_context(), args.clone()))?,
            answer(0),
            "{args}"
        );
    }
    let named = runtime.block_on(call(
        &registry,
        project_context(),
        json!({"project": "seed-primary"}),
    ));
    assert!(named.is_err(), "a named project raises: {named:?}");
    Ok(())
}
