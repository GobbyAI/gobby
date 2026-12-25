//! Parity tests for the Tasks family's MCP read surface: the 15 read descriptors and their
//! handlers' results against recorded Python cases, the ordered composition of
//! fragments into the three public servers, and the 14000-byte compact page.
//!
//! Oracles: descriptors, briefs and listing order come from the recorded
//! `tasks_mcp_schema_<tool>` and `tasks_mcp_list_tools_<server>` discovery cases; handler
//! output from the recorded REST cases. A handler returns the tool's bare result, which Python's
//! `/mcp` answers as it is, so the test wraps it as the REST route does ([`rest_payload`]) and
//! compares the whole recorded response; the compact page from
//! `fixtures/compact_vectors.json`, which Python's own `compact_tasks` printed
//! (`B0-READ/evidence/compact_oracle.py`). Server descriptions have no recorded oracle and
//! cite their Python declarations.

#[path = "mcp/claim.rs"]
mod claim;
#[path = "mcp/claim_answers.rs"]
mod claim_answers;
#[path = "mcp/closure.rs"]
mod closure;
#[path = "mcp/commit_links.rs"]
mod commit_links;
#[path = "mcp/create.rs"]
mod create;
#[path = "mcp/delegate.rs"]
mod delegate;
#[path = "mcp/delete_claims.rs"]
mod delete_claims;
#[path = "mcp/foreign_lineage.rs"]
mod foreign_lineage;
#[path = "mcp/foreign_uuids.rs"]
mod foreign_uuids;
#[path = "mcp/labels.rs"]
mod labels;
#[path = "mcp/link_locks.rs"]
mod link_locks;
#[path = "mcp/named_session.rs"]
mod named_session;
#[path = "support/recorded_delta.rs"]
mod recorded_delta;
#[path = "mcp/recorded_writes.rs"]
mod recorded_writes;
#[path = "mcp/update.rs"]
mod update;
#[path = "mcp/update_targets.rs"]
mod update_targets;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_core::mcp::{
    RegistryError, ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::{
    CompactRow, Fragment, Slot, attestation_fragment, backup_candidate_fragment, compact_page,
    compose, delete_candidate_fragment, read_fragments, write_fragments,
};
use gobby_tasks::write::claim_transfer::{CheckoutProbe, CheckoutState, HolderEvidence};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

const MACHINE: &str = "30000000-0000-0000-0000-000000000001";
/// The hub case's peer project, `uuid5(<recorder namespace>, "<case>/peer")`.
const HUB_PEER: &str = "4f5968af-5650-5aa3-a186-82556bab850b";

/// Run `test` against an empty migrated run database on the isolated test hub, with its URL
/// for the pool. Hub reads span every project, so no shared rows are seeded.
fn with_database_url(test: impl AsyncFnOnce(String, Client) -> Result<()>) -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            let result = test(database.url().to_owned(), client).await;
            connection.await??;
            result
        });
    database.teardown()?;
    result
}

const TASKS: &str = "gobby-tasks";
const OPS: &str = "gobby-tasks-ops";
const HUB: &str = "gobby-hub";

/// The owned read tools per server.
const OWNED: [(&str, &[&str]); 3] = [
    (
        TASKS,
        &[
            "get_task",
            "list_tasks",
            "get_session_tasks",
            "get_task_sessions",
            "search_tasks",
            "get_dependency_tree",
            "check_dependency_cycles",
            "list_ready_tasks",
            "list_blocked_tasks",
            "suggest_next_task",
            "get_task_diff",
        ],
    ),
    (HUB, &["list_cross_project_tasks"]),
    (
        OPS,
        &["get_affected_files", "find_file_overlaps", "get_artifacts"],
    ),
];

macro_rules! contract {
    ($name:literal) => {
        include_str!(concat!("../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! seeded {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: contract!($name),
            sql: include_str!(concat!("../../../tests/contracts/v3/seeds/", $name, ".sql")),
        }
    };
}

/// Not-found and refusal cases record no seed: only the case project exists.
macro_rules! unseeded {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: contract!($name),
            sql: "",
        }
    };
}

/// A recorded REST call case. `project` is the recorder's case project,
/// `uuid5(5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80, name)` (`tests/contracts/recorder_v3`).
struct Case {
    name: &'static str,
    project: &'static str,
    json: &'static str,
    sql: &'static str,
}

fn parsed(json: &str) -> Value {
    serde_json::from_str(json).expect("recorded case")
}

fn structured(json: &str) -> Value {
    parsed(json)["response"]["result"]["structuredContent"].clone()
}

/// The recorded descriptor of one tool: name, description and inputSchema.
fn recorded_schema(tool: &str) -> Value {
    let json = match tool {
        "create_task" => contract!("tasks_mcp_schema_create_task"),
        "delete_task" => contract!("tasks_mcp_schema_delete_task"),
        "add_dependency" => contract!("tasks_mcp_schema_add_dependency"),
        "remove_dependency" => contract!("tasks_mcp_schema_remove_dependency"),
        "get_task" => contract!("tasks_mcp_schema_get_task"),
        "list_tasks" => contract!("tasks_mcp_schema_list_tasks"),
        "get_session_tasks" => contract!("tasks_mcp_schema_get_session_tasks"),
        "get_task_sessions" => contract!("tasks_mcp_schema_get_task_sessions"),
        "search_tasks" => contract!("tasks_mcp_schema_search_tasks"),
        "get_dependency_tree" => contract!("tasks_mcp_schema_get_dependency_tree"),
        "check_dependency_cycles" => contract!("tasks_mcp_schema_check_dependency_cycles"),
        "list_ready_tasks" => contract!("tasks_mcp_schema_list_ready_tasks"),
        "list_blocked_tasks" => contract!("tasks_mcp_schema_list_blocked_tasks"),
        "suggest_next_task" => contract!("tasks_mcp_schema_suggest_next_task"),
        "get_task_diff" => contract!("tasks_mcp_schema_get_task_diff"),
        "backup_tasks" => contract!("tasks_mcp_schema_backup_tasks"),
        "list_cross_project_tasks" => contract!("tasks_mcp_schema_list_cross_project_tasks"),
        "get_affected_files" => contract!("tasks_mcp_schema_get_affected_files"),
        "find_file_overlaps" => contract!("tasks_mcp_schema_find_file_overlaps"),
        "get_artifacts" => contract!("tasks_mcp_schema_get_artifacts"),
        "list_attestations" => contract!("tasks_mcp_schema_list_attestations"),
        "reopen_task" => contract!("tasks_mcp_schema_reopen_task"),
        "escalate_task" => contract!("tasks_mcp_schema_escalate_task"),
        "de_escalate_task" => contract!("tasks_mcp_schema_de_escalate_task"),
        "release_task_claim" => contract!("tasks_mcp_schema_release_task_claim"),
        "hand_off_task_claim" => contract!("tasks_mcp_schema_hand_off_task_claim"),
        other => panic!("no recorded schema for {other}"),
    };
    structured(json)["tool"].clone()
}

/// The recorded `list_tools` entries of one server.
fn recorded_listing(server: &str) -> Vec<Value> {
    let json = match server {
        TASKS => contract!("tasks_mcp_list_tools_gobby_tasks"),
        OPS => contract!("tasks_mcp_list_tools_gobby_tasks_ops"),
        HUB => contract!("tasks_mcp_list_tools_gobby_hub"),
        other => panic!("no recorded listing for {other}"),
    };
    structured(json)["tools"]
        .as_array()
        .expect("recorded tools")
        .clone()
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-gtasks-mcp-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn registry(fragments: Vec<Fragment>) -> std::result::Result<ToolRegistry, RegistryError> {
    ToolRegistry::new(compose(fragments))
}

fn names<'a>(registry: &'a ToolRegistry, server: &str) -> Vec<&'a str> {
    registry.tools(server).map(|tool| tool.name()).collect()
}

/// Seed the machine the recorded `reader` sessions run on.
async fn seed_machine(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'gtasks-mcp@example.invalid', 'gtasks mcp', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT '{MACHINE}'::uuid, 'current', owner.id FROM owner;"
        ))
        .await?;
    Ok(())
}

/// Seed the case project, replay its recorded seed SQL, and build the caller context of the
/// recorded call: the case project and the current machine. The recorder creates the
/// credential's session itself, outside the seed, and no read case's answer names it.
async fn replay(client: &Client, case: &Case) -> Result<ToolContext> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&case.project, &case.name],
        )
        .await?;
    let name = case.name;
    let reader = format!("(SELECT machine_id FROM sessions WHERE external_id = '{name}/reader')");
    client
        .batch_execute(&case.sql.replace(&reader, &format!("'{MACHINE}'")))
        .await?;
    Ok(ToolContext {
        project_id: Some(case.project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        ..ToolContext::default()
    })
}

/// The recorded REST call cases for the 15 read tools, with the endpoint-specific
/// not-found and refusal payloads.
fn call_cases() -> Vec<Case> {
    vec![
        seeded!(
            "tasks_mcp_get_task_ok",
            "33cc44b3-da14-5cc0-ba5e-658f8fdf132d"
        ),
        unseeded!(
            "tasks_mcp_get_task_not_found",
            "84585b42-a3c8-55b1-817d-3afd42ae38fa"
        ),
        seeded!(
            "tasks_mcp_list_tasks_ok",
            "b29d0556-695b-5d07-9e33-1f4c9a30a270"
        ),
        unseeded!(
            "tasks_mcp_list_tasks_bad_filter",
            "c43ba4e0-43fb-544d-a2a4-7450d9269b13"
        ),
        seeded!(
            "tasks_mcp_get_session_tasks_ok",
            "fe6174d8-2c4a-57f6-a867-6d14f5bbefed"
        ),
        unseeded!(
            "tasks_mcp_get_session_tasks_unknown_session_ref",
            "57f2ea52-4915-5733-b419-db96fec1fcae"
        ),
        seeded!(
            "tasks_mcp_get_task_sessions_ok",
            "5a56f158-f4a5-59da-97f4-4f7e5811570a"
        ),
        unseeded!(
            "tasks_mcp_get_task_sessions_not_found",
            "27537f31-b31d-5519-a080-b90b2bff034f"
        ),
        seeded!(
            "tasks_mcp_search_tasks_ok",
            "de09ef85-2e27-55ea-bfd1-a54d996df175"
        ),
        unseeded!(
            "tasks_mcp_search_tasks_bad_query",
            "85134d4f-2286-5b2a-ae0c-8ca08649e91c"
        ),
        seeded!(
            "tasks_mcp_get_dependency_tree_ok",
            "54f10220-091d-52c3-ab69-ca8af9499ba8"
        ),
        unseeded!(
            "tasks_mcp_get_dependency_tree_not_found",
            "758ebda3-d91e-5dd5-8f43-526db6114c32"
        ),
        seeded!(
            "tasks_mcp_check_dependency_cycles_ok",
            "829a2518-0cc6-5a08-a7ae-e676923fc6cb"
        ),
        seeded!(
            "tasks_mcp_list_ready_tasks_ok",
            "ca242fb9-35af-5865-9b4c-dfbd032edbfa"
        ),
        unseeded!(
            "tasks_mcp_list_ready_tasks_bad_filter",
            "9fe86564-a886-5aa1-ad4e-fff967291587"
        ),
        seeded!(
            "tasks_mcp_list_blocked_tasks_ok",
            "1a268f00-98a9-5c48-9d98-7fb676282748"
        ),
        unseeded!(
            "tasks_mcp_list_blocked_tasks_bad_filter",
            "84ad9bd8-000f-5260-bb8d-a3869b50c5a2"
        ),
        seeded!(
            "tasks_mcp_suggest_next_task_ok",
            "da5768aa-fdab-52ab-83a0-a11818c9e9d9"
        ),
        unseeded!(
            "tasks_mcp_suggest_next_task_bad_filter",
            "89577218-3ff5-575e-ac3d-b2409ed3a022"
        ),
        // The diff of a linked commit needs a Git checkout; `detail.rs` pins that body.
        unseeded!(
            "tasks_mcp_get_task_diff_not_found",
            "e0318540-d7f0-504f-8543-11b591ce6e97"
        ),
        unseeded!(
            "tasks_mcp_list_cross_project_tasks_refused",
            "1b85ca6f-ec36-5d38-969c-971f82c86a20"
        ),
        seeded!(
            "tasks_ops_get_affected_files_ok",
            "fb45fe63-df56-53c7-9ef5-11066231c3f0"
        ),
        seeded!(
            "tasks_ops_find_file_overlaps_ok",
            "85086757-20f0-5af7-aee5-6f888a95d90c"
        ),
        seeded!(
            "tasks_ops_get_artifacts_ok",
            "7b387ac7-8bf4-5b01-aaa5-6d85e282382e"
        ),
    ]
}

/// The answer of Python's REST tool route to a tool's bare `result`: a failed mapping is
/// flattened with `success: false`, and a success is wrapped unless it already reports
/// `success: true` (`servers/routes/mcp/endpoints/execution.py:79-92`, `:141-193`).
fn rest_payload(result: Value) -> Value {
    let failed = classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed;
    match result {
        Value::Object(mut map) if failed => {
            map.insert("success".to_owned(), Value::Bool(false));
            Value::Object(map)
        }
        result if failed => panic!("a failed result that is no mapping: {result}"),
        result if result.get("success") == Some(&Value::Bool(true)) => result,
        result => serde_json::json!({"success": true, "result": result}),
    }
}

/// Call the case's tool as recorded and compare the whole recorded response, then its text: an
/// agent reads the answer as JSON text, so the key order is part of it.
async fn call(registry: &ToolRegistry, case: &Case, context: ToolContext) -> Result<()> {
    let recorded = parsed(case.json);
    let invocation = &recorded["invocation"];
    let server = invocation["server"].as_str().expect("server");
    let tool = invocation["tool"].as_str().expect("tool");
    let output = registry
        .call(server, tool, context, invocation["arguments"].clone())
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", case.name))?;
    let answer = rest_payload(output);
    assert_eq!(answer, recorded["response"], "{}", case.name);
    assert_eq!(
        answer.to_string(),
        recorded["response"].to_string(),
        "{}",
        case.name
    );
    Ok(())
}

/// Replay one recorded call case alone and compare its answer and the answer's text.
fn assert_recorded_text(name: &str) -> Result<()> {
    with_database_url(async |url, client| {
        seed_machine(&client).await?;
        let case = call_cases()
            .into_iter()
            .find(|case| case.name == name)
            .expect("a recorded call case");
        let context = replay(&client, &case).await?;
        call(&registry(read_fragments(pool(&url)?))?, &case, context).await
    })
}

#[test]
fn the_task_card_keeps_pythons_key_order() -> Result<()> {
    assert_recorded_text("tasks_mcp_get_task_ok")?;
    Ok(())
}

#[test]
fn the_ready_list_keeps_pythons_key_order() -> Result<()> {
    assert_recorded_text("tasks_mcp_list_ready_tasks_ok")?;
    Ok(())
}

#[test]
fn the_search_page_keeps_pythons_key_order() -> Result<()> {
    assert_recorded_text("tasks_mcp_search_tasks_ok")?;
    Ok(())
}

#[test]
fn file_overlaps_keep_pythons_key_order() -> Result<()> {
    let recorded = parsed(contract!("tasks_ops_find_file_overlaps_ok"));
    let overlaps = &recorded["response"]["result"]["overlaps"];
    assert!(
        overlaps.as_array().is_some_and(|pairs| !pairs.is_empty()),
        "{overlaps}"
    );
    assert_recorded_text("tasks_ops_find_file_overlaps_ok")
}

/// Python's syntax refusal (`mcp_proxy/tools/tasks/_search.py:94-101`, message from
/// `search/keyword.py:24-29`). No sanitized query is known to reach pg_search's parse error,
/// so the run database puts a view in place of `tasks` whose rows raise pg_search's message
/// while the search runs.
#[test]
fn a_search_syntax_error_keeps_pythons_key_order() -> Result<()> {
    with_database_url(async |url, client| {
        seed_machine(&client).await?;
        let case = seeded!(
            "tasks_mcp_search_tasks_ok",
            "de09ef85-2e27-55ea-bfd1-a54d996df175"
        );
        let context = replay(&client, &case).await?;
        client
            .batch_execute(
                "ALTER TABLE tasks RENAME TO parsed_tasks;
                 CREATE FUNCTION unparsable_tasks() RETURNS SETOF parsed_tasks
                    LANGUAGE plpgsql AS $$
                    BEGIN RAISE EXCEPTION 'could not parse query string: alpha'; END $$;
                 CREATE VIEW tasks AS SELECT * FROM unparsable_tasks();",
            )
            .await?;
        let answer = registry(read_fragments(pool(&url)?))?
            .call(TASKS, "search_tasks", context, json!({"query": "alpha"}))
            .await
            .map_err(|error| anyhow::anyhow!("search_tasks: {error}"))?;
        let expected = json!({
            "error": "Search query could not be parsed: 'alpha'. \
                      Simplify the query to plain words and retry.",
            "error_code": "SEARCH_QUERY_SYNTAX_ERROR",
            "tasks": [],
            "count": 0,
            "query": "alpha",
        });
        assert_eq!(answer, expected);
        assert_eq!(answer.to_string(), expected.to_string());
        Ok(())
    })
}

#[test]
fn tasks_mcp_read_descriptors_and_projection_match() -> Result<()> {
    with_database_url(async |url, client| {
        seed_machine(&client).await?;
        let mut cases = Vec::new();
        for case in call_cases() {
            let context = replay(&client, &case).await?;
            cases.push((case, context));
        }
        // Every session opened from here on refuses a write, so a read that wrote would fail.
        client
            .batch_execute(
                "DO $$ BEGIN EXECUTE format(
                    'ALTER DATABASE %I SET default_transaction_read_only = on',
                    current_database()); END $$",
            )
            .await?;
        let pool = pool(&url)?;
        let read_only: String = pool
            .get()
            .await?
            .query_one("SHOW transaction_read_only", &[])
            .await?
            .get(0);
        assert_eq!(read_only, "on");
        let registry = registry(read_fragments(pool))?;

        // Server descriptions (`tasks/_factory.py:63-66`, `tasks/_ops_factory.py:69-72`,
        // `hub.py:43-46`), in the registry's public-name order.
        assert_eq!(
            registry.servers().collect::<Vec<_>>(),
            [
                (
                    HUB,
                    "Hub (cross-project) queries and system info - get_machine_id, \
                     list_all_projects (for cross-project task creation), \
                     list_cross_project_tasks, list_cross_project_sessions, hub_stats",
                ),
                (TASKS, "Task management - CRUD, dependencies and backup"),
                (OPS, "Task operations - expansion, affected files, reindex"),
            ],
        );

        for (server, owned) in OWNED {
            // Listing order is the recorded listing filtered to the owned rows.
            let listing = recorded_listing(server);
            let expected: Vec<&str> = listing
                .iter()
                .filter_map(|entry| entry["name"].as_str())
                .filter(|name| owned.contains(name))
                .collect();
            assert_eq!(names(&registry, server), expected, "{server}");
            for tool in owned {
                let registered = registry
                    .tool(server, tool)
                    .unwrap_or_else(|| panic!("{server}/{tool} is not registered"));
                let schema = recorded_schema(tool);
                assert_eq!(registered.description(), schema["description"], "{tool}");
                assert_eq!(registered.input_schema(), &schema["inputSchema"], "{tool}");
                let brief = listing
                    .iter()
                    .find(|entry| entry["name"] == *tool)
                    .map(|entry| entry["brief"].clone());
                assert_eq!(registered.brief().map(Value::from), brief, "{tool}");
                assert!(registered.read_only(), "{tool}");
            }
        }

        for (case, context) in cases {
            call(&registry, &case, context).await?;
        }
        Ok(())
    })?;

    // Hub reads span every project, so the hub case runs alone in its own database, with
    // the peer project the recorder aliased.
    with_database_url(async |url, client| {
        let hub = seeded!(
            "tasks_mcp_list_cross_project_tasks_ok",
            "f20958f8-d2cf-5f2f-817c-70220fe19c6f"
        );
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&HUB_PEER, &format!("{}/peer", hub.name)],
            )
            .await?;
        let context = replay(&client, &hub).await?;
        call(&registry(read_fragments(pool(&url)?))?, &hub, context).await
    })
}

#[test]
fn list_attestations_fragment_is_dormant() -> Result<()> {
    with_database_url(async |url, _client| {
        let pool = pool(&url)?;
        let mut fragments = read_fragments(Arc::clone(&pool));
        fragments.extend(write_fragments(pool));
        let registry = registry(fragments)?;
        assert!(registry.tool(TASKS, "list_attestations").is_none());
        Ok(())
    })
}

#[test]
fn list_attestations_descriptor_matches_recording() -> Result<()> {
    with_database_url(async |url, _client| {
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        let tool = registry
            .tool(TASKS, "list_attestations")
            .expect("dormant fragment supplies list_attestations");
        let schema = recorded_schema("list_attestations");
        assert_eq!(tool.description(), schema["description"]);
        assert_eq!(tool.input_schema(), &schema["inputSchema"]);
        let brief = recorded_listing(TASKS)
            .into_iter()
            .find(|entry| entry["name"] == "list_attestations")
            .expect("recorded listing includes task evidence");
        assert_eq!(tool.brief().map(Value::from), Some(brief["brief"].clone()));
        assert!(tool.read_only());
        assert_eq!(names(&registry, TASKS), ["list_attestations"]);
        Ok(())
    })
}

/// Replay `case` with its seeded reader session as the caller.
async fn reader_context(client: &Client, case: &Case) -> Result<ToolContext> {
    const READER: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e01";
    seed_machine(client).await?;
    let mut context = replay(client, case).await?;
    let external_id = format!("{}/reader", case.name);
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num) \
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid, 'active', 1)",
            &[&READER, &external_id, &MACHINE, &case.project],
        )
        .await?;
    context.session_id = Some(READER.to_owned());
    context.caller = Some(ToolCaller::Session {
        session_id: READER.to_owned(),
        project_id: case.project.to_owned(),
        user_id: None,
    });
    Ok(context)
}

fn replay_list_attestations(case: Case) -> Result<()> {
    with_database_url(async |url, client| {
        let context = reader_context(&client, &case).await?;
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        call(&registry, &case, context).await
    })
}

#[test]
fn list_attestations_matches_recorded_history() -> Result<()> {
    replay_list_attestations(seeded!(
        "tasks_mcp_list_attestations_ok",
        "c5ea7dd0-e6c4-5a8a-b779-cd2924f6f2f1"
    ))?;
    Ok(())
}

#[test]
fn list_attestations_matches_recorded_not_found() -> Result<()> {
    replay_list_attestations(unseeded!(
        "tasks_mcp_list_attestations_not_found",
        "6875b1d1-b09d-5223-a6ab-a6bec7ea7bcd"
    ))?;
    Ok(())
}

/// The shared attestation reader renders a stored `created_at` as Python's `TaskAttestation`
/// model dump does (`tasks/attestations.py:81,183-191`): six-digit microseconds when nonzero,
/// `Z` for a zero offset, a nonzero offset kept. Expected values are pydantic 2.12's output for
/// each stored string. The recorded history's own `+00:00` record leads; a canonical `Z`
/// record is unchanged.
#[test]
fn list_attestations_renders_stored_timestamps_as_python() -> Result<()> {
    with_database_url(async |url, client| {
        let case = seeded!(
            "tasks_mcp_list_attestations_ok",
            "c5ea7dd0-e6c4-5a8a-b779-cd2924f6f2f1"
        );
        let context = reader_context(&client, &case).await?;
        let task = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c02";
        let author = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e06";
        let stored = [
            (
                "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e12",
                2,
                "2026-01-01T00:00:00.5+00:00",
            ),
            (
                "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e13",
                3,
                "2026-01-01T05:00:00.25+05:00",
            ),
            (
                "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e14",
                4,
                "2026-01-01T00:00:01Z",
            ),
        ];
        for (id, sequence, created_at) in stored {
            let body = json!({
                "id": id,
                "task_id": task,
                "sequence": sequence,
                "session_id": author,
                "agent_definition": "synthetic-plain",
                "agent_definition_hash": "5e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e11",
                "agent_capabilities": [],
                "kind": "synthetic-implementation",
                "result": "approved",
                "summary": "Synthetic implementation recorded.",
                "evidence": {},
                "reference": null,
                "supersedes_id": null,
                "idempotency_key": null,
                "created_at": created_at,
            });
            client
                .execute(
                    "INSERT INTO task_comments (id, task_id, author, author_type, body)
                     VALUES ($1::text::uuid, $2::text::uuid, $3, 'task_attestation', $4)",
                    &[&id, &task, &author, &body.to_string()],
                )
                .await?;
        }
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        let output = registry
            .call(
                TASKS,
                "list_attestations",
                context,
                json!({"task_id": "#1"}),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let rendered: Vec<&str> = output["attestations"]
            .as_array()
            .expect("attestations")
            .iter()
            .map(|record| record["created_at"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            rendered,
            [
                "2026-01-01T00:00:00Z",
                "2026-01-01T00:00:00.500000Z",
                "2026-01-01T05:00:00.250000+05:00",
                "2026-01-01T00:00:01Z",
            ]
        );
        Ok(())
    })
}

#[test]
fn tasks_mcp_write_descriptors_match_python_listing() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let mut fragments = write_fragments(Arc::clone(&pool));
    fragments.push(backup_candidate_fragment(Arc::clone(&pool)));
    fragments.extend(read_fragments(pool));
    let registry = registry(fragments)?;
    let writes = [
        "create_task",
        "delete_task",
        "add_dependency",
        "remove_dependency",
        "backup_tasks",
    ];
    let listing = recorded_listing(TASKS);
    let reads = OWNED
        .iter()
        .find_map(|(server, names)| (*server == TASKS).then_some(*names))
        .expect("task read tools");
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| writes.contains(name) || reads.contains(name))
        .collect();
    assert_eq!(names(&registry, TASKS), expected);
    for name in writes {
        let registered = registry.tool(TASKS, name).expect("write tool in listing");
        let schema = recorded_schema(name);
        let listed = listing
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("write tool in recording");
        assert_eq!(registered.description(), schema["description"], "{name}");
        assert_eq!(registered.input_schema(), &schema["inputSchema"], "{name}");
        assert_eq!(
            registered.brief().map(Value::from),
            Some(listed["brief"].clone()),
            "{name}"
        );
        assert!(!registered.read_only(), "{name}");
    }
    Ok(())
}

#[test]
fn tasks_mcp_dependency_writes_preserve_refusals_and_repeat_remove() -> Result<()> {
    with_database_url(async |url, client| {
        let project = "d3000000-0000-4000-8000-000000000001";
        let task = "d3000000-0000-4000-8000-000000000002";
        let blocker = "d3000000-0000-4000-8000-000000000003";
        let missing = "d3000000-0000-4000-8000-000000000004";
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'edge-write')",
                &[&project],
            )
            .await?;
        for (id, seq) in [(task, 1), (blocker, 2)] {
            client
                .execute(
                    "INSERT INTO tasks (id, project_id, title, seq_num) VALUES
                     ($1::text::uuid, $2::text::uuid, 'task fixture', $3)",
                    &[&id, &project, &seq],
                )
                .await?;
        }
        let registry = registry(write_fragments(pool(&url)?))?;
        let call = |tool: &'static str, task, blocker| {
            registry.call(
                TASKS,
                tool,
                ToolContext::default(),
                json!({"task_id": task, "depends_on": blocker}),
            )
        };
        for (left, right, message) in [
            (
                missing,
                blocker,
                format!("Invalid task_id: Task {missing} not found"),
            ),
            (
                task,
                missing,
                format!("Invalid depends_on: Task {missing} not found"),
            ),
            (task, task, "Task cannot depend on itself".into()),
        ] {
            assert_eq!(
                call("add_dependency", left, right).await?,
                json!({"error": message})
            );
        }
        assert_eq!(
            call("add_dependency", task, blocker).await?,
            json!({"added": true, "task_id": task, "depends_on": blocker, "dep_type": "blocks"})
        );
        let error = call("add_dependency", blocker, task)
            .await
            .expect_err("opposite edge must raise");
        let message = format!("Adding dependency {blocker} blocks {task} would create a cycle");
        assert!(error.to_string().contains(&message), "{error}");
        let count = async || -> Result<i64> {
            Ok(client
                .query_one("SELECT count(*) FROM task_dependencies", &[])
                .await?
                .get(0))
        };
        assert_eq!(count().await?, 1);
        for _ in 0..2 {
            assert_eq!(
                call("remove_dependency", task, blocker).await?,
                json!({"removed": true, "task_id": task, "depends_on": blocker})
            );
            assert_eq!(count().await?, 0);
        }
        Ok(())
    })
}

/// The gateway relays a suggestion that arrives with a `session_id`, but a policy rewrite can
/// add one after that check. The handler refuses it before it reads anything: this pool
/// reaches no server.
#[test]
fn a_session_suggestion_is_refused_before_any_read() -> Result<()> {
    let registry = registry(read_fragments(pool("postgresql://test@127.0.0.1:1/test")?))?;
    let arguments = serde_json::json!({"session_id": "#7"});
    let refused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(registry.call(
            TASKS,
            "suggest_next_task",
            ToolContext::default(),
            arguments,
        ));
    let error = refused.expect_err("a session suggestion").to_string();
    assert!(error.contains("is not served natively"), "{error}");
    Ok(())
}

/// A synthetic contribution at one slot.
struct Synthetic {
    server: &'static str,
    description: &'static str,
    tools: &'static [&'static str],
}

impl ToolFamily for Synthetic {
    fn server(&self) -> ToolServer {
        let tools = self
            .tools
            .iter()
            .map(|name| {
                ToolDefinition::new::<Value, _, _>(name, "synthetic", |_, _| async {
                    Ok(Value::Null)
                })
            })
            .collect();
        ToolServer::new(self.server, self.description, tools)
    }
}

fn synthetic(slot: Slot, server: &'static str, tools: &'static [&'static str]) -> Fragment {
    let description = match server {
        TASKS => "Task management - CRUD, dependencies and backup",
        OPS => "Task operations - expansion, affected files, reindex",
        _ => {
            "Hub (cross-project) queries and system info - get_machine_id, list_all_projects \
             (for cross-project task creation), list_cross_project_tasks, \
             list_cross_project_sessions, hub_stats"
        }
    };
    Fragment {
        slot,
        family: Box::new(Synthetic {
            server,
            description,
            tools,
        }),
    }
}

#[test]
fn tasks_descriptor_fragments_keep_python_order_and_conflict_errors() -> Result<()> {
    with_database_url(async |url, _client| {
        let pool = pool(&url)?;
        // Siblings at intervening slots, contributed in reverse slot order after the read
        // fragments: listing order follows the slot (`tasks/_factory.py:68-117`,
        // `tasks/_ops_factory.py:74-89`, `hub.py` declaration order), and a second
        // contribution to a slot follows the first.
        let mut fragments = read_fragments(pool.clone());
        fragments.extend([
            synthetic(Slot::HubStats, HUB, &["synthetic_stats"]),
            synthetic(Slot::HubIdentity, HUB, &["synthetic_identity"]),
            synthetic(Slot::OpsReindex, OPS, &["synthetic_reindex"]),
            synthetic(Slot::OpsExpansion, OPS, &["synthetic_expansion"]),
            synthetic(Slot::TasksSession, TASKS, &["synthetic_session"]),
            synthetic(Slot::TasksLifecycle, TASKS, &["synthetic_lifecycle"]),
        ]);
        let composed = registry(fragments)?;
        assert_eq!(
            names(&composed, TASKS),
            [
                "get_task",
                "list_tasks",
                "synthetic_lifecycle",
                "get_session_tasks",
                "get_task_sessions",
                "synthetic_session",
                "search_tasks",
                "get_dependency_tree",
                "check_dependency_cycles",
                "list_ready_tasks",
                "list_blocked_tasks",
                "suggest_next_task",
                "get_task_diff",
            ],
        );
        assert_eq!(
            names(&composed, OPS),
            [
                "synthetic_expansion",
                "get_affected_files",
                "find_file_overlaps",
                "get_artifacts",
                "synthetic_reindex",
            ],
        );
        assert_eq!(
            names(&composed, HUB),
            [
                "synthetic_identity",
                "list_cross_project_tasks",
                "synthetic_stats"
            ],
        );

        let mut duplicate = read_fragments(pool.clone());
        duplicate.push(synthetic(Slot::TasksSearch, TASKS, &["search_tasks"]));
        assert_eq!(
            registry(duplicate).err(),
            Some(RegistryError::DuplicateTool {
                server: TASKS.into(),
                tool: "search_tasks".into(),
            }),
        );

        let mut conflicting = read_fragments(pool);
        conflicting.push(Fragment {
            slot: Slot::HubStats,
            family: Box::new(Synthetic {
                server: HUB,
                description: "Hub statistics",
                tools: &["synthetic_stats"],
            }),
        });
        assert_eq!(
            registry(conflicting).err(),
            Some(RegistryError::ConflictingServerDescription { server: HUB.into() }),
        );
        Ok(())
    })
}

/// A string the oracle squeezed, `<c*n>`, back to `n` copies of `c`.
fn expand(value: &Value) -> Value {
    match value {
        Value::String(text) => text
            .strip_prefix('<')
            .and_then(|rest| rest.strip_suffix('>'))
            .and_then(|inner| {
                let mut chars = inner.chars();
                let unit = chars.next()?;
                let count = chars.as_str().strip_prefix('*')?.parse::<usize>().ok()?;
                Some(Value::String(unit.to_string().repeat(count)))
            })
            .unwrap_or_else(|| value.clone()),
        Value::Array(items) => Value::Array(items.iter().map(expand).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), expand(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The oracle's squeeze: a string of 64 or more copies of one character prints `<c*n>`.
fn squeeze(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let mut chars = text.chars();
            match chars.next() {
                Some(unit) if chars.all(|c| c == unit) && text.chars().count() >= 64 => {
                    Value::String(format!("<{unit}*{}>", text.chars().count()))
                }
                _ => value.clone(),
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(squeeze).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), squeeze(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[test]
fn tasks_compact_14000_byte_boundary() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/compact_vectors.json")).expect("vectors");
    assert_eq!(vectors.len(), 15);
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let rows = vector["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| CompactRow {
                task_id: row["task_id"].as_str().expect("task_id").to_owned(),
                row: expand(&row["row"]).as_array().expect("row").clone(),
            })
            .collect();
        let offset = vector["offset"].as_u64().expect("offset") as usize;
        let ref_errors = vector["ref_errors"]
            .as_array()
            .map(|errors| errors.iter().map(expand).collect());
        let total = vector["total"].as_i64();
        let page = compact_page(rows, offset, ref_errors, total);
        assert_eq!(squeeze(&page), vector["page"], "{name}");
    }
}

#[test]
fn discovered_task_links_require_task_bound_delegation_for_other_sessions() -> Result<()> {
    use gobby_tasks::mcp::claim_candidate_fragments;

    with_database_url(async |url, client| {
        let project = "d4000000-0000-4000-8000-000000000001";
        let parent = "d4000000-0000-4000-8000-000000000002";
        let child = "d4000000-0000-4000-8000-000000000003";
        let unrelated = "d4000000-0000-4000-8000-000000000004";
        let task = "d4000000-0000-4000-8000-000000000005";
        let other_task = "d4000000-0000-4000-8000-000000000006";
        seed_machine(&client).await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'link-fixture')",
                &[&project],
            )
            .await?;
        for (id, seq) in [(parent, 1), (child, 2), (unrelated, 3)] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                    &[&id, &MACHINE, &project, &seq],
                )
                .await?;
        }
        for (id, seq) in [(task, 1), (other_task, 2)] {
            client
                .execute(
                    "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                     VALUES ($1::text::uuid, $2::text::uuid, 'link fixture', $3, $4::text::uuid)",
                    &[&id, &project, &seq, &unrelated],
                )
                .await?;
        }
        let run: String = client
            .query_one(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                         'codex', 'running', 'fixture', $4::text::uuid) RETURNING id::text",
                &[&MACHINE, &parent, &child, &task],
            )
            .await?
            .get(0);
        let registry = registry(claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let call = |caller: &str, target: Option<&str>, task_ref: &str| {
            let context = ToolContext {
                session_id: Some(caller.to_owned()),
                project_id: Some(project.to_owned()),
                caller: Some(ToolCaller::Session {
                    session_id: caller.to_owned(),
                    project_id: project.to_owned(),
                    user_id: None,
                }),
                ..Default::default()
            };
            let mut args = json!({"task_id": task_ref, "action": "discovered"});
            if let Some(target) = target {
                args["session_id"] = json!(target);
            }
            registry.call(TASKS, "link_task_to_session", context, args)
        };
        assert_eq!(call(parent, None, "#1").await?, json!({}));
        assert_eq!(call(parent, Some("#2"), "#1").await?, json!({}));
        assert_eq!(call(child, Some(parent), "#1").await?, json!({}));
        for (target, task_ref) in [(unrelated, "#1"), (child, "#2")] {
            let refused = call(parent, Some(target), task_ref).await?;
            assert_eq!(refused["error_code"], "TASK_CLAIM_CONFLICT", "{refused}");
            assert_eq!(refused["target_session"], target);
        }
        client
            .execute(
                "UPDATE agent_runs SET status = 'failed' WHERE id::text = $1",
                &[&run],
            )
            .await?;
        let inactive = call(parent, Some(child), "#1").await?;
        assert_eq!(inactive["error_code"], "TASK_CLAIM_CONFLICT", "{inactive}");
        assert_eq!(inactive["target_session"], child);

        let links: Vec<(String, String)> = client
            .query(
                "SELECT task_id::text, session_id::text FROM session_tasks
                 WHERE action = 'discovered' ORDER BY task_id, session_id",
                &[],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(
            links,
            [
                (task.to_owned(), parent.to_owned()),
                (task.to_owned(), child.to_owned()),
            ]
        );
        let owner: String = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&task],
            )
            .await?
            .get(0);
        assert_eq!(owner, unrelated);
        Ok(())
    })
}

const LINK_PROJECT: &str = "d5000000-0000-4000-8000-000000000001";
const LINK_OWNER: &str = "d5000000-0000-4000-8000-000000000002";
const LINK_CALLER: &str = "d5000000-0000-4000-8000-000000000003";
const LINK_TASK: &str = "d5000000-0000-4000-8000-000000000004";
const LINK_OTHER_TASK: &str = "d5000000-0000-4000-8000-000000000005";

async fn seed_guarded_links(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'guarded-links')",
            &[&LINK_PROJECT],
        )
        .await?;
    for (id, seq) in [(LINK_OWNER, 1), (LINK_CALLER, 2)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                &[&id, &MACHINE, &LINK_PROJECT, &seq],
            )
            .await?;
    }
    for (id, seq) in [(LINK_TASK, 1), (LINK_OTHER_TASK, 2)] {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                 VALUES ($1::text::uuid, $2::text::uuid, 'guarded link', $3, $4::text::uuid)",
                &[&id, &LINK_PROJECT, &seq, &LINK_OWNER],
            )
            .await?;
    }
    Ok(())
}

async fn call_guarded_link(registry: &ToolRegistry, caller: &str, args: Value) -> Result<Value> {
    let context = ToolContext {
        session_id: Some(caller.to_owned()),
        project_id: Some(LINK_PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: caller.to_owned(),
            project_id: LINK_PROJECT.to_owned(),
            user_id: None,
        }),
        ..Default::default()
    };
    Ok(registry
        .call(TASKS, "link_task_to_session", context, args)
        .await?)
}

#[test]
fn guarded_task_links_default_to_worked_on_and_admit_pending_delegation() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        assert_eq!(
            call_guarded_link(&registry, LINK_OWNER, json!({"task_id": "#1"})).await?,
            json!({})
        );
        let refused = call_guarded_link(
            &registry,
            LINK_CALLER,
            json!({"task_id": "#1", "action": "claimed"}),
        )
        .await?;
        assert_eq!(refused["error_code"], "TASK_CLAIM_CONFLICT", "{refused}");
        assert_eq!(refused["claimed_by"], LINK_OWNER);
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                         'codex', 'pending', 'fixture', $4::text::uuid)",
                &[&MACHINE, &LINK_OWNER, &LINK_CALLER, &LINK_TASK],
            )
            .await?;
        for target in [LINK_CALLER, LINK_CALLER, LINK_OWNER] {
            assert_eq!(
                call_guarded_link(
                    &registry,
                    LINK_CALLER,
                    json!({"task_id": "#1", "action": "claimed", "session_id": target}),
                )
                .await?,
                json!({})
            );
        }
        let wrong_task = call_guarded_link(
            &registry,
            LINK_CALLER,
            json!({"task_id": "#2", "action": "claimed"}),
        )
        .await?;
        assert_eq!(wrong_task["error_code"], "TASK_CLAIM_CONFLICT");
        let owner: String = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?
            .get(0);
        assert_eq!(owner, LINK_OWNER);
        let links: Vec<(String, String, String)> = client
            .query(
                "SELECT task_id::text, session_id::text, action FROM session_tasks
                 ORDER BY task_id, session_id, action",
                &[],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        assert_eq!(
            links,
            [
                (
                    LINK_TASK.to_owned(),
                    LINK_OWNER.to_owned(),
                    "claimed".to_owned()
                ),
                (
                    LINK_TASK.to_owned(),
                    LINK_OWNER.to_owned(),
                    "worked_on".to_owned()
                ),
                (
                    LINK_TASK.to_owned(),
                    LINK_CALLER.to_owned(),
                    "claimed".to_owned()
                ),
            ]
        );
        Ok(())
    })
}

#[test]
fn reviewing_task_links_replace_only_the_target_sessions_current_review() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let reviewing = |task| json!({"task_id": task, "action": "reviewing"});
        for (caller, task) in [(LINK_OWNER, "#1"), (LINK_CALLER, "#1"), (LINK_CALLER, "#2")] {
            assert_eq!(
                call_guarded_link(&registry, caller, reviewing(task)).await?,
                json!({})
            );
        }
        let refused = call_guarded_link(
            &registry,
            LINK_CALLER,
            json!({"task_id": "#2", "action": "reviewing", "session_id": LINK_OWNER}),
        )
        .await?;
        assert_eq!(refused["error_code"], "TASK_CLAIM_CONFLICT", "{refused}");
        assert_eq!(refused["target_session"], LINK_OWNER);
        let reviews: Vec<(String, String)> = client
            .query(
                "SELECT session_id::text, task_id::text FROM session_tasks
                 WHERE action = 'reviewing' ORDER BY session_id",
                &[],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(
            reviews,
            [
                (LINK_OWNER.to_owned(), LINK_TASK.to_owned()),
                (LINK_CALLER.to_owned(), LINK_OTHER_TASK.to_owned()),
            ]
        );
        let (first, second) = tokio::join!(
            call_guarded_link(&registry, LINK_CALLER, reviewing("#1")),
            call_guarded_link(&registry, LINK_CALLER, reviewing("#2")),
        );
        assert_eq!(first?, json!({}));
        assert_eq!(second?, json!({}));
        let review_count: i64 = client
            .query_one(
                "SELECT count(*) FROM session_tasks WHERE action = 'reviewing' AND session_id = $1::text::uuid",
                &[&LINK_CALLER],
            )
            .await?
            .get(0);
        assert_eq!(review_count, 1);
        Ok(())
    })
}

async fn seed_link_claim_grant(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, '{\"_agent_type\":\"claim-link-fixture\"}')",
            &[&LINK_CALLER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), $1::text::uuid, 'claim-link-fixture',
                     '{\"name\":\"claim-link-fixture\",\"capabilities\":[\"manage_task_claims\"],
                       \"prompts\":{\"agent\":\"claim link fixture\"},
                       \"workflows\":{\"rule_selectors\":{}}}', true)",
            &[&LINK_PROJECT],
        )
        .await?;
    Ok(())
}

#[test]
fn guarded_task_links_require_an_enabled_local_root_grant_for_claim_override() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let link = |task| json!({"task_id": task, "action": "mentioned"});
        assert_eq!(
            call_guarded_link(&registry, LINK_CALLER, link("#1")).await?,
            json!({})
        );
        let cross_target = call_guarded_link(
            &registry,
            LINK_CALLER,
            json!({"task_id": "#2", "action": "mentioned", "session_id": LINK_OWNER}),
        )
        .await?;
        assert_eq!(cross_target["error_code"], "TASK_CLAIM_CONFLICT");
        assert_eq!(cross_target["target_session"], LINK_OWNER);
        client
            .execute(
                "UPDATE sessions SET agent_depth = 1 WHERE id = $1::text::uuid",
                &[&LINK_CALLER],
            )
            .await?;
        let spawned = call_guarded_link(&registry, LINK_CALLER, link("#2")).await?;
        assert_eq!(spawned["claimed_by"], LINK_OWNER, "{spawned}");
        let remote_machine = "d5000000-0000-4000-8000-000000000006";
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, 'remote', owner_user_id FROM machines WHERE id = $2::text::uuid",
                &[&remote_machine, &MACHINE],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_depth = 0, machine_id = $2::text::uuid
                 WHERE id = $1::text::uuid",
                &[&LINK_CALLER, &remote_machine],
            )
            .await?;
        let remote = call_guarded_link(&registry, LINK_CALLER, link("#2")).await?;
        assert_eq!(remote["claimed_by"], LINK_OWNER, "{remote}");
        client
            .execute(
                "UPDATE sessions SET machine_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&LINK_CALLER, &MACHINE],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_definitions SET enabled = false WHERE name = 'claim-link-fixture'",
                &[],
            )
            .await?;
        let disabled = call_guarded_link(&registry, LINK_CALLER, link("#2")).await?;
        assert_eq!(disabled["claimed_by"], LINK_OWNER, "{disabled}");
        client
            .execute(
                "UPDATE agent_definitions SET enabled = true,
                    definition_json = '{\"capabilities\":[\"manage_task_claims\"],\"description\":{}}'
                 WHERE name = 'claim-link-fixture'",
                &[],
            )
            .await?;
        let invalid = call_guarded_link(&registry, LINK_CALLER, link("#2")).await?;
        assert_eq!(invalid["claimed_by"], LINK_OWNER, "{invalid}");
        let other_links: i64 = client
            .query_one(
                "SELECT count(*) FROM session_tasks WHERE task_id = $1::text::uuid",
                &[&LINK_OTHER_TASK],
            )
            .await?
            .get(0);
        assert_eq!(other_links, 0);
        Ok(())
    })
}

#[test]
fn guarded_task_links_refuse_claim_conflict_before_invalid_target() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let args = json!({"task_id": "#1", "session_id": "#99"});
        let denied = call_guarded_link(&registry, LINK_CALLER, args.clone()).await?;
        assert_eq!(denied["error_code"], "TASK_CLAIM_CONFLICT", "{denied}");
        assert_eq!(denied["claimed_by"], LINK_OWNER);
        let invalid = call_guarded_link(&registry, LINK_OWNER, args).await?;
        assert!(
            invalid["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Invalid session_id '#99':")),
            "{invalid}"
        );
        Ok(())
    })
}

#[test]
fn guarded_task_links_refuse_during_installed_grant_revocation() -> Result<()> {
    with_database_url(async |url, mut client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        // The installed grant authorizes before the revocation, so a refusal below is the
        // revocation's and not an inert fixture's.
        let granted = call_guarded_link(
            &registry,
            LINK_CALLER,
            json!({"task_id": "#2", "action": "mentioned"}),
        )
        .await?;
        assert_eq!(granted, json!({}), "{granted}");
        let revoked = client.transaction().await?;
        revoked
            .execute(
                "UPDATE agent_definitions SET enabled = false WHERE name = 'claim-link-fixture'",
                &[],
            )
            .await?;
        let args = json!({"task_id": "#1", "action": "mentioned"});
        let during_revocation = tokio::time::timeout(
            Duration::from_secs(5),
            call_guarded_link(&registry, LINK_CALLER, args.clone()),
        )
        .await;
        revoked.commit().await?;

        let denied = during_revocation??;
        assert_eq!(denied["error_code"], "TASK_CLAIM_CONFLICT", "{denied}");
        assert_eq!(denied["claimed_by"], LINK_OWNER);
        let after_revocation = call_guarded_link(&registry, LINK_CALLER, args).await?;
        assert_eq!(after_revocation["error_code"], "TASK_CLAIM_CONFLICT");
        let links: i64 = client
            .query_one(
                "SELECT count(*) FROM session_tasks WHERE task_id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?
            .get(0);
        assert_eq!(links, 0);
        Ok(())
    })
}

/// A claim override the installed grant admits is refused while `change` to the caller's role
/// selection is uncommitted in another transaction, and admitted again once it rolls back.
/// With `inherited` the caller has no stored row and takes its role from the project defaults.
async fn assert_role_selection_held(
    url: &str,
    mut client: Client,
    inherited: bool,
    change: &str,
) -> Result<()> {
    seed_guarded_links(&client).await?;
    seed_link_claim_grant(&client).await?;
    if inherited {
        client
            .batch_execute(&format!(
                "DELETE FROM session_variables WHERE session_id = '{LINK_CALLER}';
                 INSERT INTO session_variable_defaults (id, project_id, name, default_value)
                 VALUES (gen_random_uuid(), '{LINK_PROJECT}', '_agent_type',
                         '\"claim-link-fixture\"')"
            ))
            .await?;
    }
    let registry = &registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?;
    let args = json!({"task_id": "#1", "action": "mentioned"});
    let granted = call_guarded_link(registry, LINK_CALLER, args.clone()).await?;
    assert_eq!(granted, json!({}), "before {change}: {granted}");
    let pending = client.transaction().await?;
    pending.batch_execute(change).await?;
    let during_change = tokio::time::timeout(
        Duration::from_secs(5),
        call_guarded_link(registry, LINK_CALLER, args.clone()),
    )
    .await;
    pending.rollback().await?;
    let denied = during_change??;
    assert_eq!(
        denied["error_code"], "TASK_CLAIM_CONFLICT",
        "during {change}: {denied}"
    );
    assert_eq!(
        denied["claimed_by"], LINK_OWNER,
        "during {change}: {denied}"
    );
    let restored = call_guarded_link(registry, LINK_CALLER, args).await?;
    assert_eq!(restored, json!({}), "after {change}: {restored}");
    Ok(())
}

#[test]
fn guarded_task_links_hold_a_stored_role_through_the_link() -> Result<()> {
    with_database_url(async |url, client| {
        let change = format!(
            "UPDATE session_variables SET variables = '{{\"_agent_type\":\"claim-link-other\"}}'
             WHERE session_id = '{LINK_CALLER}'"
        );
        assert_role_selection_held(&url, client, false, &change).await?;
        Ok(())
    })
}

#[test]
fn guarded_task_links_hold_an_inherited_role_through_the_link() -> Result<()> {
    with_database_url(async |url, client| {
        let change = "UPDATE session_variable_defaults SET default_value = '\"claim-link-other\"'
                      WHERE name = '_agent_type'";
        assert_role_selection_held(&url, client, true, change).await?;
        Ok(())
    })
}

#[test]
fn guarded_task_links_hold_an_absent_stored_role_through_the_link() -> Result<()> {
    with_database_url(async |url, client| {
        let change = format!(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ('{LINK_CALLER}', '{{\"_agent_type\":\"claim-link-other\"}}')"
        );
        assert_role_selection_held(&url, client, true, &change).await?;
        Ok(())
    })
}

/// The recorder's writer session, the verified caller of the replayed reopen cases.
const REOPEN_WRITER: &str = "d6000000-0000-4000-8000-000000000001";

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

/// Every session-task link as (task, session, action), in that order.
async fn session_task_links(client: &Client) -> Result<Vec<(String, String, String)>> {
    Ok(client
        .query(
            "SELECT task_id::text, session_id::text, action FROM session_tasks ORDER BY 1, 2, 3",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

async fn task_owner(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

#[test]
fn reopen_task_descriptor_matches_python_listing() -> Result<()> {
    let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool("postgresql://test@127.0.0.1:1/test")?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?;
    let registered = registry.tool(TASKS, "reopen_task").expect("reopen_task");
    let schema = recorded_schema("reopen_task");
    let listed = recorded_listing(TASKS)
        .into_iter()
        .find(|entry| entry["name"] == "reopen_task")
        .expect("reopen_task in recording");
    assert_eq!(registered.description(), schema["description"]);
    assert_eq!(registered.input_schema(), &schema["inputSchema"]);
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    assert!(!registered.read_only());
    Ok(())
}

#[test]
fn reopen_task_replays_pythons_recorded_cases() -> Result<()> {
    let cases = [
        seeded!(
            "tasks_mcp_reopen_task_ok",
            "ca1aa75d-574b-5a36-b032-22f65dde6101"
        ),
        seeded!(
            "tasks_mcp_reopen_task_already_open",
            "08b3bfed-fd0f-5d2c-8f3a-3d30d4c2a58b"
        ),
    ];
    for case in cases {
        with_database_url(async |url, client| {
            seed_machine(&client).await?;
            replay(&client, &case).await?;
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 1)",
                    &[&REOPEN_WRITER, &MACHINE, &case.project],
                )
                .await?;
            let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
                pool(&url)?,
                MACHINE.parse()?,
                None,
                None,
                None,
            ))?;
            call(
                &registry,
                &case,
                session_context(REOPEN_WRITER, case.project),
            )
            .await?;
            let row = client
                .query_one(
                    "SELECT id::text, closed_reason, description, closed_at IS NULL FROM tasks
                     WHERE project_id = $1::text::uuid AND seq_num = 1",
                    &[&case.project],
                )
                .await?;
            let task: String = row.get(0);
            let state: (Option<String>, Option<String>, bool) =
                (row.get(1), row.get(2), row.get(3));
            if case.name == "tasks_mcp_reopen_task_ok" {
                assert_eq!(
                    state,
                    (
                        None,
                        Some("\n\n[Reopened: Synthetic follow-up found]".to_owned()),
                        true
                    )
                );
                assert_eq!(
                    session_task_links(&client).await?,
                    [(task, REOPEN_WRITER.to_owned(), "reopened".to_owned())]
                );
            } else {
                assert_eq!(state, (None, None, true));
                assert_eq!(session_task_links(&client).await?, []);
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn reopen_task_overrides_another_sessions_claim_only_with_delegation_or_grant() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[
                    &LINK_OWNER,
                    &json!({
                        "claimed_tasks": {(LINK_TASK): "#1", (LINK_OTHER_TASK): "#2"},
                        "task_claimed": true,
                        "active_task_id": LINK_TASK,
                    }),
                ],
            )
            .await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let reopen = |task: &'static str| {
            registry.call(
                TASKS,
                "reopen_task",
                session_context(LINK_CALLER, LINK_PROJECT),
                json!({"task_id": task}),
            )
        };

        let refused = reopen("#1").await?;
        assert_eq!(
            refused,
            json!({
                "success": false,
                "status": "error",
                "error": format!("Cannot reopen_task: task #1 is claimed by session '{LINK_OWNER}'."),
                "error_code": "TASK_CLAIM_CONFLICT",
                "claimed_by": LINK_OWNER,
                "message": "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.",
            })
        );
        assert_eq!(
            task_owner(&client, LINK_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );
        assert_eq!(session_task_links(&client).await?, []);

        // The owner delegated the second task to the caller through a pending run. The
        // delegation passes the claim check, and the reopen itself then refuses the live run.
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                         'codex', 'pending', 'fixture', $4::text::uuid)",
                &[&MACHINE, &LINK_OWNER, &LINK_CALLER, &LINK_OTHER_TASK],
            )
            .await?;
        assert_eq!(
            reopen("#2").await?,
            json!({
                "error": "Task #2 has an active agent run or dispatch lease; stop it before reopening it."
            })
        );
        assert_eq!(
            task_owner(&client, LINK_OTHER_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );
        assert_eq!(session_task_links(&client).await?, []);

        // An installed manage_task_claims grant admits the caller over the first task.
        seed_link_claim_grant(&client).await?;
        assert_eq!(reopen("#1").await?, json!({}));
        assert_eq!(task_owner(&client, LINK_TASK).await?, None);

        // Once the run has finished, the grant admits the caller over the second task too.
        client
            .execute(
                "UPDATE agent_runs SET status = 'completed' WHERE task_id = $1::text::uuid",
                &[&LINK_OTHER_TASK],
            )
            .await?;
        assert_eq!(reopen("#2").await?, json!({}));
        assert_eq!(task_owner(&client, LINK_OTHER_TASK).await?, None);

        let owner_variables: Value = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&LINK_OWNER],
            )
            .await?
            .get(0);
        assert_eq!(owner_variables["claimed_tasks"], json!({}));
        assert_eq!(owner_variables["task_claimed"], json!(false));
        assert_eq!(owner_variables["active_task_id"], Value::Null);
        assert_eq!(owner_variables["task_has_commits"], json!(false));
        let reopened = |task: &str, session: &str| {
            (task.to_owned(), session.to_owned(), "reopened".to_owned())
        };
        assert_eq!(
            session_task_links(&client).await?,
            [
                reopened(LINK_TASK, LINK_OWNER),
                reopened(LINK_TASK, LINK_CALLER),
                reopened(LINK_OTHER_TASK, LINK_OWNER),
                reopened(LINK_OTHER_TASK, LINK_CALLER),
            ]
        );
        Ok(())
    })
}

#[test]
fn reopen_task_without_a_session_answers_session_required() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let context = ToolContext {
            project_id: Some(LINK_PROJECT.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..Default::default()
        };
        let answer = registry
            .call(TASKS, "reopen_task", context, json!({"task_id": "#1"}))
            .await?;
        assert_eq!(
            answer,
            json!({
                "success": false,
                "status": "error",
                "error": "No session context available. Ensure session_id is set.",
                "error_code": "SESSION_REQUIRED",
            })
        );
        assert_eq!(
            task_owner(&client, LINK_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );
        assert_eq!(session_task_links(&client).await?, []);
        Ok(())
    })
}

const REOPEN_SECOND_OWNER: &str = "d6000000-0000-4000-8000-000000000002";
const REOPEN_SECOND_CALLER: &str = "d6000000-0000-4000-8000-000000000003";
const REOPEN_PARENT: &str = "d6000000-0000-4000-8000-000000000004";
const REOPEN_OTHER_PARENT: &str = "d6000000-0000-4000-8000-000000000005";

/// Two granted reopens by callers with no variables row, of tasks two owners claim, released
/// together once both wait on a lock. Each grant read holds the variables table SHARE until
/// commit and each release writes that table, so the reopens must not hold it at once.
#[test]
fn concurrent_granted_reopens_by_callers_without_variables_both_succeed() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- bounded poll for both reopens to wait on a PostgreSQL row lock
    with_database_url(async |url, mut client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        client
            .batch_execute(&format!(
                "DELETE FROM session_variables WHERE session_id = '{LINK_CALLER}';
                 INSERT INTO session_variable_defaults (id, project_id, name, default_value)
                 VALUES (gen_random_uuid(), '{LINK_PROJECT}', '_agent_type',
                         '\"claim-link-fixture\"')"
            ))
            .await?;
        for (id, seq) in [(REOPEN_SECOND_OWNER, 3), (REOPEN_SECOND_CALLER, 4)] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                    &[&id, &MACHINE, &LINK_PROJECT, &seq],
                )
                .await?;
        }
        for (parent, seq, task, reference, owner) in [
            (REOPEN_PARENT, 3, LINK_TASK, "#1", LINK_OWNER),
            (
                REOPEN_OTHER_PARENT,
                4,
                LINK_OTHER_TASK,
                "#2",
                REOPEN_SECOND_OWNER,
            ),
        ] {
            client
                .execute(
                    "INSERT INTO tasks (id, project_id, title, seq_num, closed_at, closed_reason)
                     VALUES ($1::text::uuid, $2::text::uuid, 'closed parent', $3, now(), 'done')",
                    &[&parent, &LINK_PROJECT, &seq],
                )
                .await?;
            client
                .execute(
                    "UPDATE tasks SET parent_task_id = $2::text::uuid,
                                      claimed_by_session_id = $3::text::uuid
                     WHERE id = $1::text::uuid",
                    &[&task, &parent, &owner],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                    &[
                        &owner,
                        &json!({
                            "claimed_tasks": {(task): reference},
                            "task_claimed": true,
                            "active_task_id": task,
                        }),
                    ],
                )
                .await?;
        }
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let reopen = |caller: &'static str, task: &'static str| {
            registry.call(
                TASKS,
                "reopen_task",
                session_context(caller, LINK_PROJECT),
                json!({"task_id": task}),
            )
        };

        // The gate holds both closed parents until both reopens wait on a lock, then lets
        // them run on together.
        let gate = client.transaction().await?;
        gate.execute(
            "SELECT 1 FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid) FOR UPDATE",
            &[&REOPEN_PARENT, &REOPEN_OTHER_PARENT],
        )
        .await?;
        let release = async move {
            let mut waiting: i64 = 0;
            for _ in 0..100 {
                gate.batch_execute("SELECT pg_stat_clear_snapshot()")
                    .await?;
                waiting = gate
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND application_name = 'gobby-gdaemon-gtasks-mcp-test'
                           AND wait_event_type = 'Lock'",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            gate.commit().await?;
            anyhow::Ok(waiting)
        };
        let (waiting, first, second) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                release,
                reopen(LINK_CALLER, "#1"),
                reopen(REOPEN_SECOND_CALLER, "#2"),
            )
        })
        .await?;
        assert_eq!(waiting?, 2);
        assert_eq!(first?, json!({}));
        assert_eq!(second?, json!({}));
        for (task, parent) in [
            (LINK_TASK, REOPEN_PARENT),
            (LINK_OTHER_TASK, REOPEN_OTHER_PARENT),
        ] {
            assert_eq!(task_owner(&client, task).await?, None);
            let parent_open: bool = client
                .query_one(
                    "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid",
                    &[&parent],
                )
                .await?
                .get(0);
            assert!(parent_open, "{parent}");
        }
        for owner in [LINK_OWNER, REOPEN_SECOND_OWNER] {
            let variables: Value = client
                .query_one(
                    "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                    &[&owner],
                )
                .await?
                .get(0);
            assert_eq!(variables["claimed_tasks"], json!({}), "{owner}");
        }
        Ok(())
    })
}

/// A task's escalation flag, its reason and its description.
async fn escalation(client: &Client, task: &str) -> Result<(bool, Option<String>, Option<String>)> {
    let row = client
        .query_one(
            "SELECT is_escalated IS TRUE OR escalated_at IS NOT NULL, escalation_reason, description
             FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

async fn session_variables(client: &Client, session: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )
        .await?
        .get(0))
}

/// Mark a task escalated as Python's storage does, keeping any claim.
async fn mark_escalated(client: &Client, task: &str, reason: &str) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET escalated_at = now(), escalation_reason = $2, is_escalated = TRUE
             WHERE id = $1::text::uuid",
            &[&task, &reason],
        )
        .await?;
    Ok(())
}

fn claim_conflict(action: &str, task_ref: &str, owner: &str) -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": format!("Cannot {action}: task {task_ref} is claimed by session '{owner}'."),
        "error_code": "TASK_CLAIM_CONFLICT",
        "claimed_by": owner,
        "message": "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.",
    })
}

fn link(task: &str, session: &str, action: &str) -> (String, String, String) {
    (task.to_owned(), session.to_owned(), action.to_owned())
}

#[test]
fn escalation_descriptors_match_python_listing() -> Result<()> {
    let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool("postgresql://test@127.0.0.1:1/test")?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?;
    let listing = recorded_listing(TASKS);
    for name in ["escalate_task", "de_escalate_task"] {
        let registered = registry.tool(TASKS, name).expect(name);
        let schema = recorded_schema(name);
        let listed = listing
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("listed in the recording");
        assert_eq!(registered.description(), schema["description"], "{name}");
        assert_eq!(registered.input_schema(), &schema["inputSchema"], "{name}");
        assert_eq!(
            registered.brief().map(Value::from),
            Some(listed["brief"].clone()),
            "{name}"
        );
        assert!(!registered.read_only(), "{name}");
    }
    Ok(())
}

#[test]
fn escalation_tools_replay_pythons_recorded_cases() -> Result<()> {
    let cases = [
        seeded!(
            "tasks_mcp_escalate_task_ok",
            "bd50356f-8eac-5ff2-ae16-f0011319ebc0"
        ),
        seeded!(
            "tasks_mcp_escalate_task_already_escalated",
            "40019ddf-48c5-50e9-8bc3-afaf18416571"
        ),
        seeded!(
            "tasks_mcp_de_escalate_task_ok",
            "70a1da05-eece-5450-84c5-22902a006670"
        ),
        seeded!(
            "tasks_mcp_de_escalate_task_not_escalated",
            "c2d74763-a9ca-58fb-8be5-849c24a8d7ad"
        ),
    ];
    for case in cases {
        with_database_url(async |url, client| {
            seed_machine(&client).await?;
            replay(&client, &case).await?;
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 1)",
                    &[&REOPEN_WRITER, &MACHINE, &case.project],
                )
                .await?;
            let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
                pool(&url)?,
                MACHINE.parse()?,
                None,
                None,
                None,
            ))?;
            call(
                &registry,
                &case,
                session_context(REOPEN_WRITER, case.project),
            )
            .await?;
            let task: String = client
                .query_one(
                    "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = 1",
                    &[&case.project],
                )
                .await?
                .get(0);
            let (expected, links) = match case.name {
                "tasks_mcp_escalate_task_ok" => (
                    (true, Some("Synthetic decision needed".to_owned()), None),
                    vec![link(&task, REOPEN_WRITER, "escalated")],
                ),
                "tasks_mcp_escalate_task_already_escalated" => (
                    (true, Some("Synthetic earlier escalation".to_owned()), None),
                    vec![],
                ),
                "tasks_mcp_de_escalate_task_ok" => (
                    (
                        false,
                        None,
                        Some("De-escalated: Synthetic decision recorded".to_owned()),
                    ),
                    vec![link(&task, REOPEN_WRITER, "de_escalated")],
                ),
                _ => ((false, None, None), vec![]),
            };
            assert_eq!(escalation(&client, &task).await?, expected, "{}", case.name);
            assert_eq!(session_task_links(&client).await?, links, "{}", case.name);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn escalate_task_overrides_another_sessions_claim_only_with_authority() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[
                    &LINK_OWNER,
                    &json!({
                        "claimed_tasks": {(LINK_TASK): "#1", (LINK_OTHER_TASK): "#2"},
                        "task_claimed": true,
                        "active_task_id": LINK_TASK,
                    }),
                ],
            )
            .await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let escalate = |caller: &'static str, task: &'static str, reason: &'static str| {
            registry.call(
                TASKS,
                "escalate_task",
                session_context(caller, LINK_PROJECT),
                json!({"task_id": task, "reason": reason}),
            )
        };

        assert_eq!(
            escalate(LINK_CALLER, "#1", "blocked").await?,
            claim_conflict("escalate_task", "#1", LINK_OWNER)
        );
        assert_eq!(
            task_owner(&client, LINK_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );
        assert_eq!(escalation(&client, LINK_TASK).await?, (false, None, None));
        assert_eq!(session_task_links(&client).await?, []);

        // An installed manage_task_claims grant admits the caller: the escalation drops the
        // owner's claim and releases it from the owner's claimed tasks.
        seed_link_claim_grant(&client).await?;
        assert_eq!(escalate(LINK_CALLER, "#1", "blocked").await?, json!({}));
        assert_eq!(task_owner(&client, LINK_TASK).await?, None);
        assert_eq!(
            escalation(&client, LINK_TASK).await?,
            (true, Some("blocked".to_owned()), None)
        );
        let owner_variables = session_variables(&client, LINK_OWNER).await?;
        assert_eq!(
            owner_variables["claimed_tasks"],
            json!({(LINK_OTHER_TASK): "#2"})
        );
        assert_eq!(owner_variables["task_claimed"], json!(true));
        assert_eq!(owner_variables["active_task_id"], Value::Null);

        // Escalated and still claimed (#23204): the owner escalating again releases its claim
        // and keeps the original escalation.
        mark_escalated(&client, LINK_OTHER_TASK, "first").await?;
        assert_eq!(escalate(LINK_OWNER, "#2", "second").await?, json!({}));
        assert_eq!(task_owner(&client, LINK_OTHER_TASK).await?, None);
        assert_eq!(
            escalation(&client, LINK_OTHER_TASK).await?,
            (true, Some("first".to_owned()), None)
        );
        let owner_variables = session_variables(&client, LINK_OWNER).await?;
        assert_eq!(owner_variables["claimed_tasks"], json!({}));
        assert_eq!(owner_variables["task_claimed"], json!(false));
        assert_eq!(owner_variables["task_has_commits"], json!(false));

        // A closed task answers TASK_CLOSED.
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, closed_at, closed_reason)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'closed task', 3, now(), 'done')",
                &[&LINK_PROJECT],
            )
            .await?;
        assert_eq!(
            escalate(LINK_CALLER, "#3", "late").await?,
            json!({
                "success": false,
                "status": "error",
                "error": "Cannot escalate task in state 'closed'.",
                "error_code": "TASK_CLOSED",
            })
        );

        // Only the escalating session is linked.
        assert_eq!(
            session_task_links(&client).await?,
            [
                link(LINK_TASK, LINK_CALLER, "escalated"),
                link(LINK_OTHER_TASK, LINK_OWNER, "escalated"),
            ]
        );
        Ok(())
    })
}

#[test]
fn de_escalate_task_admits_the_creator_and_delegator_and_keeps_the_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        mark_escalated(&client, LINK_TASK, "stuck").await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let de_escalate = |task: &'static str| {
            registry.call(
                TASKS,
                "de_escalate_task",
                session_context(LINK_CALLER, LINK_PROJECT),
                json!({"task_id": task, "reason": "resolved"}),
            )
        };

        // A stranger to the claim is refused before the state check.
        assert_eq!(
            de_escalate("#1").await?,
            claim_conflict("de_escalate_task", "#1", LINK_OWNER)
        );
        assert_eq!(
            de_escalate("#2").await?,
            claim_conflict("de_escalate_task", "#2", LINK_OWNER)
        );
        assert_eq!(
            escalation(&client, LINK_TASK).await?,
            (true, Some("stuck".to_owned()), None)
        );

        // The task's creator resolves the escalation; the owner keeps the claim.
        client
            .execute(
                "UPDATE tasks SET created_in_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&LINK_TASK, &LINK_CALLER],
            )
            .await?;
        assert_eq!(de_escalate("#1").await?, json!({}));
        assert_eq!(
            escalation(&client, LINK_TASK).await?,
            (false, None, Some("De-escalated: resolved".to_owned()))
        );
        assert_eq!(
            task_owner(&client, LINK_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );

        // So does its delegator.
        mark_escalated(&client, LINK_OTHER_TASK, "waiting").await?;
        client
            .execute(
                "UPDATE tasks SET delegated_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&LINK_OTHER_TASK, &LINK_CALLER],
            )
            .await?;
        assert_eq!(de_escalate("#2").await?, json!({}));
        assert_eq!(
            task_owner(&client, LINK_OTHER_TASK).await?.as_deref(),
            Some(LINK_OWNER)
        );

        // The not-escalated refusal echoes the reference as given.
        assert_eq!(
            de_escalate(LINK_OTHER_TASK).await?,
            json!({
                "success": false,
                "status": "error",
                "error": format!(
                    "Task {LINK_OTHER_TASK} is not escalated (current state: in_progress)"
                ),
                "error_code": "TASK_INVALID_STATUS",
            })
        );
        assert_eq!(
            session_task_links(&client).await?,
            [
                link(LINK_TASK, LINK_CALLER, "de_escalated"),
                link(LINK_OTHER_TASK, LINK_CALLER, "de_escalated"),
            ]
        );
        Ok(())
    })
}

#[test]
fn escalation_tools_answer_session_required_and_not_found() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let sessionless = ToolContext {
            project_id: Some(LINK_PROJECT.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..Default::default()
        };
        for tool in ["escalate_task", "de_escalate_task"] {
            assert_eq!(
                registry
                    .call(
                        TASKS,
                        tool,
                        sessionless.clone(),
                        json!({"task_id": "#1", "reason": "r"}),
                    )
                    .await?,
                json!({
                    "success": false,
                    "status": "error",
                    "error": "No session context available. Ensure session_id is set.",
                    "error_code": "SESSION_REQUIRED",
                }),
                "{tool}"
            );
        }
        // A project-qualified reference is project-scoped too (#26234), so its refusals are
        // TaskNotFoundError as well.
        let foreign = "Task reference 'other#1' does not match scoped project 'guarded-links'";
        for (tool, reference, error) in [
            (
                "escalate_task",
                "#99",
                "Task #99 not found in project".to_owned(),
            ),
            (
                "de_escalate_task",
                "#99",
                "Invalid task_id: Task #99 not found in project".to_owned(),
            ),
            (
                "escalate_task",
                "guarded-links#99",
                "Task guarded-links#99 not found in project".to_owned(),
            ),
            ("escalate_task", "other#1", foreign.to_owned()),
            (
                "de_escalate_task",
                "other#1",
                format!("Invalid task_id: {foreign}"),
            ),
        ] {
            assert_eq!(
                registry
                    .call(
                        TASKS,
                        tool,
                        session_context(LINK_CALLER, LINK_PROJECT),
                        json!({"task_id": reference, "reason": "r"}),
                    )
                    .await?,
                json!({
                    "success": false,
                    "status": "error",
                    "error": error,
                    "error_code": "TASK_NOT_FOUND",
                }),
                "{tool} {reference}"
            );
        }
        assert_eq!(escalation(&client, LINK_TASK).await?, (false, None, None));
        assert_eq!(session_task_links(&client).await?, []);
        Ok(())
    })
}

/// A granted escalation and a granted reopen by callers with no variables row, of tasks two
/// owners claim, released together once both wait on a lock. Each grant read holds the
/// variables table SHARE until commit and each release writes that table, so the two
/// transitions must not hold it at once.
#[test]
fn concurrent_granted_escalate_and_reopen_by_callers_without_variables_succeed() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- bounded poll for both transitions to wait on a PostgreSQL lock
    with_database_url(async |url, mut client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        client
            .batch_execute(&format!(
                "DELETE FROM session_variables WHERE session_id = '{LINK_CALLER}';
                 INSERT INTO session_variable_defaults (id, project_id, name, default_value)
                 VALUES (gen_random_uuid(), '{LINK_PROJECT}', '_agent_type',
                         '\"claim-link-fixture\"')"
            ))
            .await?;
        for (id, seq) in [(REOPEN_SECOND_OWNER, 3), (REOPEN_SECOND_CALLER, 4)] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                    &[&id, &MACHINE, &LINK_PROJECT, &seq],
                )
                .await?;
        }
        for (task, reference, owner) in [
            (LINK_TASK, "#1", LINK_OWNER),
            (LINK_OTHER_TASK, "#2", REOPEN_SECOND_OWNER),
        ] {
            client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                    &[&task, &owner],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                    &[
                        &owner,
                        &json!({
                            "claimed_tasks": {(task): reference},
                            "task_claimed": true,
                            "active_task_id": task,
                        }),
                    ],
                )
                .await?;
        }
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;

        // The gate holds both task rows until both transitions wait on a lock, then lets them
        // run on together.
        let gate = client.transaction().await?;
        gate.execute(
            "SELECT 1 FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid) FOR UPDATE",
            &[&LINK_TASK, &LINK_OTHER_TASK],
        )
        .await?;
        let release = async move {
            let mut waiting: i64 = 0;
            for _ in 0..100 {
                gate.batch_execute("SELECT pg_stat_clear_snapshot()")
                    .await?;
                waiting = gate
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND application_name = 'gobby-gdaemon-gtasks-mcp-test'
                           AND wait_event_type = 'Lock'",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            gate.commit().await?;
            anyhow::Ok(waiting)
        };
        let (waiting, reopened, escalated) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                release,
                registry.call(
                    TASKS,
                    "reopen_task",
                    session_context(LINK_CALLER, LINK_PROJECT),
                    json!({"task_id": "#1"}),
                ),
                registry.call(
                    TASKS,
                    "escalate_task",
                    session_context(REOPEN_SECOND_CALLER, LINK_PROJECT),
                    json!({"task_id": "#2", "reason": "blocked"}),
                ),
            )
        })
        .await?;
        assert_eq!(waiting?, 2);
        assert_eq!(reopened?, json!({}));
        assert_eq!(escalated?, json!({}));
        assert_eq!(task_owner(&client, LINK_TASK).await?, None);
        assert_eq!(task_owner(&client, LINK_OTHER_TASK).await?, None);
        assert_eq!(
            escalation(&client, LINK_OTHER_TASK).await?,
            (true, Some("blocked".to_owned()), None)
        );
        for owner in [LINK_OWNER, REOPEN_SECOND_OWNER] {
            assert_eq!(
                session_variables(&client, owner).await?["claimed_tasks"],
                json!({}),
                "{owner}"
            );
        }
        Ok(())
    })
}

/// Records each published frame; the filter of a `task_progress` frame is the frame itself.
#[derive(Default)]
struct ProgressPublisher {
    frames: std::sync::Mutex<Vec<Value>>,
}

impl gobby_core::family::FramePublisher for ProgressPublisher {
    fn publish_frames(
        &self,
        filter: &Value,
        frames: Vec<String>,
    ) -> std::result::Result<(), gobby_core::family::PublishRefused> {
        assert_eq!(
            frames,
            [filter.to_string()],
            "one frame, equal to its filter"
        );
        self.frames.lock().unwrap().push(filter.clone());
        Ok(())
    }
}

const PROGRESS_TASK: &str = "d5000000-0000-4000-8000-000000000006";

/// `escalated_at` as Python's `datetime.isoformat()` renders it in UTC.
async fn escalated_at_isoformat(client: &Client, task: &str) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT to_char(escalated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS')
                 || CASE WHEN date_part('microseconds', escalated_at)::bigint % 1000000 = 0
                         THEN '' ELSE to_char(escalated_at AT TIME ZONE 'UTC', '.US') END
                 || '+00:00'
             FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

/// `notify_parent_on_task_state_change` (`tasks/_notifications.py:17-75`): an applied
/// escalation or de-escalation tells the parent session of the task's newest live agent run,
/// once the transition commits. A refusal, a claim release on an already escalated task and
/// a task with no live run send nothing.
#[test]
fn escalation_tools_send_python_task_progress_to_the_live_runs_parent() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        // #3, unclaimed, with only a finished run.
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num)
                 VALUES ($1::text::uuid, $2::text::uuid, 'progress fixture', 3)",
                &[&PROGRESS_TASK, &LINK_PROJECT],
            )
            .await?;
        let mut runs = Vec::new();
        for (task, parent, status, age) in [
            (LINK_TASK, LINK_OWNER, "running", "2 hours"),
            (LINK_TASK, LINK_CALLER, "pending", "1 hour"),
            (LINK_TASK, LINK_OWNER, "completed", "1 minute"),
            (LINK_OTHER_TASK, LINK_CALLER, "running", "1 hour"),
            (PROGRESS_TASK, LINK_CALLER, "completed", "1 hour"),
        ] {
            let run: String = client
                .query_one(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status,
                                             prompt, task_id, created_at)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'codex', $3,
                             'fixture', $4::text::uuid, now() - $5::text::interval)
                     RETURNING id::text",
                    &[&MACHINE, &parent, &status, &task, &age],
                )
                .await?
                .get(0);
            runs.push(run);
        }
        let live_run = &runs[1];
        let publisher = Arc::new(ProgressPublisher::default());
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            Some(publisher.clone()),
            None,
            None,
        ))?;
        let call = |tool: &'static str, caller: &'static str, task: &'static str| {
            registry.call(
                TASKS,
                tool,
                session_context(caller, LINK_PROJECT),
                json!({"task_id": task, "reason": "progress"}),
            )
        };
        let published = || publisher.frames.lock().unwrap().clone();

        // A refused escalation sends nothing.
        assert_eq!(
            call("escalate_task", LINK_CALLER, "#1").await?,
            claim_conflict("escalate_task", "#1", LINK_OWNER)
        );
        assert_eq!(published(), [] as [Value; 0]);

        // The owner's escalation reaches the parent of the newest pending or running run.
        assert_eq!(call("escalate_task", LINK_OWNER, "#1").await?, json!({}));
        let frames = published();
        assert_eq!(frames.len(), 1, "escalate published no task_progress");
        let escalated_at = escalated_at_isoformat(&client, LINK_TASK).await?;
        let mut escalated = frames[0].clone();
        let timestamp = escalated["timestamp"].take();
        assert!(
            timestamp
                .as_str()
                .is_some_and(|stamp| stamp.ends_with("+00:00")),
            "timestamp is not isoformat UTC: {timestamp}"
        );
        assert_eq!(
            escalated,
            json!({
                "type": "task_event",
                "event": "task_progress",
                "task_id": LINK_TASK,
                "timestamp": null,
                "state": "escalated",
                "ref": "#1",
                "parent_session_id": LINK_CALLER,
                "run_id": live_run,
                "event_id": format!("task-escalated:{LINK_TASK}:{escalated_at}"),
            })
        );

        // Already escalated: a second escalation is refused, and the owner escalating its
        // escalated claim only releases the claim. Neither sends progress.
        assert_eq!(
            call("escalate_task", LINK_OWNER, "#1").await?["error_code"],
            "TASK_INVALID_STATUS"
        );
        mark_escalated(&client, LINK_OTHER_TASK, "first").await?;
        assert_eq!(call("escalate_task", LINK_OWNER, "#2").await?, json!({}));
        assert_eq!(task_owner(&client, LINK_OTHER_TASK).await?, None);
        // A task whose runs have all finished has no parent to tell.
        assert_eq!(call("escalate_task", LINK_CALLER, "#3").await?, json!({}));
        assert_eq!(published().len(), 1);

        // De-escalation sends the projected state, with no event_id.
        assert_eq!(
            call("de_escalate_task", LINK_CALLER, "#1").await?,
            json!({})
        );
        let frames = published();
        assert_eq!(frames.len(), 2, "de-escalate published no task_progress");
        let mut resumed = frames[1].clone();
        resumed["timestamp"].take();
        assert_eq!(
            resumed,
            json!({
                "type": "task_event",
                "event": "task_progress",
                "task_id": LINK_TASK,
                "timestamp": null,
                "state": "open",
                "ref": "#1",
                "parent_session_id": LINK_CALLER,
                "run_id": live_run,
            })
        );

        // The frame keys are those of Python's recorded close notice.
        let recorded = parsed(contract!("tasks_mcp_authority_lineage_close"))["side_effects"]
            .as_array()
            .and_then(|effects| {
                effects
                    .iter()
                    .find(|effect| effect["channel"] == "ws_publish")
            })
            .map(|effect| effect["recorded"][0].clone())
            .expect("recorded task_progress");
        assert_eq!(recorded["event"], "task_progress");
        let keys = |frame: &Value| {
            let mut keys: Vec<String> = frame.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&frames[1]), keys(&recorded));
        let mut with_event_id = keys(&recorded);
        with_event_id.push("event_id".into());
        with_event_id.sort();
        assert_eq!(keys(&frames[0]), with_event_id);
        Ok(())
    })
}

/// The verified caller of the claim-transfer cases: the recorder's seeded coordinator or
/// bystander, an unspawned root session of the case project on this machine.
const TRANSFER_CALLER: &str = "d7000000-0000-4000-8000-000000000001";
const TRANSFER_DEFINITION: &str = "claim-transfer-fixture";
/// The dirty attributed file the scripted probe reports; the recordings mask it as `@mask@`.
const DIRTY_PATH: &str = "/synthetic-root/synthetic/held.txt";

/// A holder-checkout probe that answers one scripted state and counts its calls.
struct ScriptedProbe {
    state: CheckoutState,
    calls: AtomicUsize,
}

impl ScriptedProbe {
    fn new(state: CheckoutState) -> Arc<Self> {
        Arc::new(Self {
            state,
            calls: AtomicUsize::new(0),
        })
    }

    fn dirty() -> Arc<Self> {
        Self::new(CheckoutState::Dirty(vec![DIRTY_PATH.to_owned()]))
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl CheckoutProbe for ScriptedProbe {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { self.state.clone() })
    }
}

fn transfer_definition(name: &str, capabilities: &[&str], scope: Option<Value>) -> Value {
    let mut definition = json!({
        "name": name,
        "capabilities": capabilities,
        "prompts": {"agent": "claim transfer fixture"},
        "workflows": {"rule_selectors": {}},
    });
    if let Some(scope) = scope {
        definition["task_claim_scope"] = scope;
    }
    definition
}

/// Give `session` the definition as its stored role, enabled in `project`.
async fn grant_definition(
    client: &Client,
    session: &str,
    project: &str,
    definition: &Value,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&session, &json!({"_agent_type": definition["name"]})],
        )
        .await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, true)",
            &[
                &project,
                &definition["name"].as_str().expect("definition name"),
                definition,
            ],
        )
        .await?;
    Ok(())
}

/// Seed the case project and the recorder's caller session (`<case>/<role>`, seq 1, this
/// machine) with `definition` as its stored role, then the case's own seed, whose sessions
/// take the caller's machine.
async fn seed_transfer(client: &Client, case: &Case, role: &str, definition: &Value) -> Result<()> {
    seed_machine(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&case.project, &case.name],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, 'active', 1)",
            &[
                &TRANSFER_CALLER,
                &format!("{}/{role}", case.name),
                &MACHINE,
                &case.project,
            ],
        )
        .await?;
    grant_definition(client, TRANSFER_CALLER, case.project, definition).await?;
    client.batch_execute(case.sql).await?;
    Ok(())
}

fn coordinator() -> Value {
    transfer_definition(TRANSFER_DEFINITION, &["manage_task_claims"], None)
}

/// The claim candidate with `probe` and a recording publisher. Python publishes no task event
/// for either tool: every recorded case's `ws_publish` side effect is empty.
fn transfer_registry(
    url: &str,
    probe: Option<Arc<dyn CheckoutProbe>>,
) -> Result<(ToolRegistry, Arc<ProgressPublisher>)> {
    let publisher = Arc::new(ProgressPublisher::default());
    let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        Some(publisher.clone()),
        probe,
        None,
    ))?;
    Ok((registry, publisher))
}

fn published(publisher: &ProgressPublisher) -> Vec<Value> {
    publisher.frames.lock().unwrap().clone()
}

/// A task's owner and state bucket.
async fn task_holding(client: &Client, task: &str) -> Result<(Option<String>, String)> {
    let row = client
        .query_one(
            "SELECT claimed_by_session_id::text, state_bucket::text FROM tasks
             WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

/// A task's lifecycle events as (from, to, reason, actor), sorted.
async fn lifecycle_events(
    client: &Client,
    task: &str,
) -> Result<Vec<(Option<String>, String, String, Option<String>)>> {
    let mut events: Vec<_> = client
        .query(
            "SELECT from_state, to_state, reason, by_actor::text FROM task_lifecycle_events
             WHERE task_id = $1::text::uuid",
            &[&task],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    events.sort();
    Ok(events)
}

fn event(
    from: Option<&str>,
    to: &str,
    reason: &str,
    actor: &str,
) -> (Option<String>, String, String, Option<String>) {
    (
        from.map(str::to_owned),
        to.to_owned(),
        reason.to_owned(),
        Some(actor.to_owned()),
    )
}

/// Call the recorded invocation of `case` as `caller` and return the REST-shaped answer.
async fn call_transfer(registry: &ToolRegistry, case: &Case, caller: &str) -> Result<Value> {
    let recorded = parsed(case.json);
    let invocation = &recorded["invocation"];
    let output = registry
        .call(
            TASKS,
            invocation["tool"].as_str().expect("tool"),
            session_context(caller, case.project),
            invocation["arguments"].clone(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", case.name))?;
    Ok(rest_payload(output))
}

/// Compare an answer with the expected one, then its text, whose key order an agent reads.
fn assert_answer(answer: &Value, expected: &Value, name: &str) {
    assert_eq!(answer, expected, "{name}");
    assert_eq!(answer.to_string(), expected.to_string(), "{name}");
}

/// The recorded answer of `case` with the recorder's masks filled in: the caller's id and the
/// probe's dirty path.
fn recorded_transfer_answer(case: &Case) -> Value {
    let text = parsed(case.json)["response"]
        .to_string()
        .replace("@uuid:1@", TRANSFER_CALLER)
        .replace("@mask@", DIRTY_PATH);
    serde_json::from_str(&text).expect("recorded answer")
}

const RELEASE_TASK: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5db1";
const RELEASE_HOLDER: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5f02";
const HAND_OFF_TASK: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc311";
const HAND_OFF_HOLDER: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc3f1";
const HAND_OFF_RECIPIENT: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc3f2";

fn release_ok() -> Case {
    seeded!(
        "tasks_mcp_release_task_claim_ok",
        "a91f2024-4be9-5971-ac96-2cbcd40ba8bf"
    )
}

fn hand_off_ok() -> Case {
    seeded!(
        "tasks_mcp_hand_off_task_claim_ok",
        "731899c6-c82e-59a8-8d36-dc90ecca1274"
    )
}

#[test]
fn claim_transfer_descriptors_match_python_listing() -> Result<()> {
    let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool("postgresql://test@127.0.0.1:1/test")?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?;
    let listing = recorded_listing(TASKS);
    for name in ["release_task_claim", "hand_off_task_claim"] {
        let registered = registry.tool(TASKS, name).expect(name);
        let schema = recorded_schema(name);
        let listed = listing
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("listed in the recording");
        assert_eq!(registered.description(), schema["description"], "{name}");
        assert_eq!(registered.input_schema(), &schema["inputSchema"], "{name}");
        assert_eq!(
            registered.brief().map(Value::from),
            Some(listed["brief"].clone()),
            "{name}"
        );
        assert!(!registered.read_only(), "{name}");
    }
    Ok(())
}

/// One recorded claim-transfer case: the caller's role, the probe's answer, how often the
/// probe must be asked, and the task, whose row a refused case leaves as it was.
struct TransferCase {
    case: Case,
    role: &'static str,
    state: CheckoutState,
    probed: usize,
    task: &'static str,
}

/// Python checks the named holder, the caller's authority and the recipient before it
/// inspects the holder's checkout (`_claim_release.py:116-150`, `:244-273`), so a refused
/// case never asks the probe.
#[test]
fn claim_transfer_tools_replay_pythons_recorded_cases() -> Result<()> {
    let dirty = || CheckoutState::Dirty(vec![DIRTY_PATH.to_owned()]);
    let cases = [
        TransferCase {
            case: release_ok(),
            role: "coordinator",
            state: CheckoutState::Clean,
            probed: 1,
            task: RELEASE_TASK,
        },
        TransferCase {
            case: seeded!(
                "tasks_mcp_release_task_claim_coordinator_required",
                "de1ef83d-cfb3-5d9f-a7f2-98dd0b5e9078"
            ),
            role: "bystander",
            state: dirty(),
            probed: 0,
            task: "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5dc1",
        },
        TransferCase {
            case: seeded!(
                "tasks_mcp_release_task_claim_task_has_uncommitted_changes",
                "e3c8879a-27d3-56f5-9486-0defbcbc97c5"
            ),
            role: "coordinator",
            state: dirty(),
            probed: 1,
            task: "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3ba011",
        },
        TransferCase {
            case: hand_off_ok(),
            role: "coordinator",
            state: CheckoutState::Clean,
            probed: 1,
            task: HAND_OFF_TASK,
        },
        TransferCase {
            case: seeded!(
                "tasks_mcp_hand_off_task_claim_transfer_refusal",
                "f61d1d24-171b-5561-b6dc-ddfbd5f7e63d"
            ),
            role: "coordinator",
            state: dirty(),
            probed: 0,
            task: "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc511",
        },
    ];
    for expected in cases {
        let name = expected.case.name;
        let definition = if expected.role == "bystander" {
            transfer_definition(TRANSFER_DEFINITION, &[], None)
        } else {
            coordinator()
        };
        with_database_url(async |url, client| {
            seed_transfer(&client, &expected.case, expected.role, &definition).await?;
            let before = task_holding(&client, expected.task).await?;
            let probe = ScriptedProbe::new(expected.state.clone());
            let (registry, publisher) = transfer_registry(&url, Some(probe.clone()))?;
            let answer = call_transfer(&registry, &expected.case, TRANSFER_CALLER).await?;
            assert_answer(&answer, &recorded_transfer_answer(&expected.case), name);
            assert_eq!(probe.calls(), expected.probed, "{name}");
            assert_eq!(published(&publisher), Vec::<Value>::new(), "{name}");
            // The recorded db_delta: the task row, the session links and the lifecycle events.
            let (holding, links, events) = match name {
                "tasks_mcp_release_task_claim_ok" => (
                    (None, "open".to_owned()),
                    vec![],
                    vec![event(
                        Some("claim:held"),
                        "claim:released",
                        &format!(
                            "Released claim held by {RELEASE_HOLDER}: Synthetic stalled holder"
                        ),
                        TRANSFER_CALLER,
                    )],
                ),
                // The recipient's claim arrived by hand-off (`record_claim_origin`,
                // storage/session_tasks.py:63-87), then was recorded as its first claim.
                "tasks_mcp_hand_off_task_claim_ok" => (
                    (Some(HAND_OFF_RECIPIENT.to_owned()), before.1.clone()),
                    vec![
                        link(HAND_OFF_TASK, HAND_OFF_RECIPIENT, "claim_handed"),
                        link(HAND_OFF_TASK, HAND_OFF_RECIPIENT, "claimed"),
                    ],
                    vec![
                        event(
                            None,
                            "claim:started",
                            "First task claim",
                            HAND_OFF_RECIPIENT,
                        ),
                        event(
                            Some("claim:held"),
                            "claim:handed_off",
                            &format!(
                                "Handed claim from {HAND_OFF_HOLDER} to {HAND_OFF_RECIPIENT}: \
                                 Synthetic hand-off to the recipient"
                            ),
                            TRANSFER_CALLER,
                        ),
                    ],
                ),
                _ => (before.clone(), vec![], vec![]),
            };
            assert_eq!(
                task_holding(&client, expected.task).await?,
                holding,
                "{name}"
            );
            let mut linked = session_task_links(&client).await?;
            linked.sort();
            assert_eq!(linked, links, "{name}");
            assert_eq!(
                lifecycle_events(&client, expected.task).await?,
                events,
                "{name}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn release_refuses_a_stale_holder_before_inspecting_its_checkout() -> Result<()> {
    let case = release_ok();
    with_database_url(async |url, client| {
        seed_transfer(&client, &case, "coordinator", &coordinator()).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1::text::uuid",
                &[&RELEASE_TASK],
            )
            .await?;
        let probe = ScriptedProbe::dirty();
        let (registry, publisher) = transfer_registry(&url, Some(probe.clone()))?;
        let answer = call_transfer(&registry, &case, TRANSFER_CALLER).await?;
        assert_answer(
            &answer,
            &json!({
                "error": "The named holder no longer owns this open task",
                "error_code": "task_claim_conflict",
                "success": false,
            }),
            case.name,
        );
        assert_eq!(probe.calls(), 0);
        assert_eq!(published(&publisher), Vec::<Value>::new());
        assert_eq!(task_owner(&client, RELEASE_TASK).await?, None);
        assert_eq!(lifecycle_events(&client, RELEASE_TASK).await?, vec![]);
        Ok(())
    })
}

/// A holder whose definition declares `release_own_claim` releases its own claim when the
/// task is inside its claim scope, and is refused outside it (`_may_release_own_claim`,
/// `_claim_release.py:38-52`).
#[test]
fn a_holder_releases_its_own_claim_within_its_claim_scope() -> Result<()> {
    for (task_type, admitted) in [("task", true), ("bug", false)] {
        let case = release_ok();
        with_database_url(async |url, client| {
            // The recorded seed puts the holder on the `<case>/coordinator` session's machine;
            // here that caller holds no claim capability.
            seed_transfer(
                &client,
                &case,
                "coordinator",
                &transfer_definition(TRANSFER_DEFINITION, &[], None),
            )
            .await?;
            grant_definition(
                &client,
                RELEASE_HOLDER,
                case.project,
                &transfer_definition(
                    "claim-release-own-fixture",
                    &["release_own_claim"],
                    Some(json!({"task_types": [task_type]})),
                ),
            )
            .await?;
            let probe = ScriptedProbe::new(CheckoutState::Clean);
            let (registry, publisher) = transfer_registry(&url, Some(probe.clone()))?;
            let answer = call_transfer(&registry, &case, RELEASE_HOLDER).await?;
            let (expected, probed, owner, events) = if admitted {
                (
                    json!({"success": true, "result": {
                        "task_id": RELEASE_TASK,
                        "released_from_session_id": RELEASE_HOLDER,
                        "released_by_session_id": RELEASE_HOLDER,
                        "reason": "Synthetic stalled holder",
                        "event_id": 906001,
                    }}),
                    1,
                    None,
                    vec![event(
                        Some("claim:held"),
                        "claim:released",
                        &format!(
                            "Released claim held by {RELEASE_HOLDER}: Synthetic stalled holder"
                        ),
                        RELEASE_HOLDER,
                    )],
                )
            } else {
                (
                    json!({
                        "error": "Caller lacks authority to release this claim",
                        "error_code": "coordinator_required",
                        "success": false,
                    }),
                    0,
                    Some(RELEASE_HOLDER),
                    vec![],
                )
            };
            assert_answer(&answer, &expected, task_type);
            assert_eq!(probe.calls(), probed, "{task_type}");
            assert_eq!(published(&publisher), Vec::<Value>::new(), "{task_type}");
            assert_eq!(
                task_owner(&client, RELEASE_TASK).await?.as_deref(),
                owner,
                "{task_type}"
            );
            assert_eq!(
                lifecycle_events(&client, RELEASE_TASK).await?,
                events,
                "{task_type}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// With no checkout probe bound, a transfer cannot inspect the holder's checkout, so it fails
/// closed with the answer Python gives an unresolvable root (`_uncommitted_refusal`,
/// `_claim_release.py:70-71`); approved for the dormant chunk until the Git-backed probe lands.
#[test]
fn claim_transfer_without_a_probe_refuses_an_unresolved_checkout() -> Result<()> {
    for (case, task, holder) in [
        (release_ok(), RELEASE_TASK, RELEASE_HOLDER),
        (hand_off_ok(), HAND_OFF_TASK, HAND_OFF_HOLDER),
    ] {
        with_database_url(async |url, client| {
            seed_transfer(&client, &case, "coordinator", &coordinator()).await?;
            let (registry, publisher) = transfer_registry(&url, None)?;
            let answer = call_transfer(&registry, &case, TRANSFER_CALLER).await?;
            assert_answer(
                &answer,
                &json!({
                    "error": "Holder checkout is unresolved",
                    "error_code": "checkout_unresolved",
                    "success": false,
                }),
                case.name,
            );
            assert_eq!(
                task_owner(&client, task).await?.as_deref(),
                Some(holder),
                "{}",
                case.name
            );
            assert_eq!(published(&publisher), Vec::<Value>::new(), "{}", case.name);
            assert_eq!(
                lifecycle_events(&client, task).await?,
                vec![],
                "{}",
                case.name
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A clean-checkout probe that commits `sql` while it is asked, after the transfer's unlocked
/// authority check has passed and before its locked write.
struct MutatingProbe {
    pool: Arc<Pool>,
    sql: String,
    calls: AtomicUsize,
}

impl MutatingProbe {
    fn new(url: &str, sql: String) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            pool: pool(url)?,
            sql,
            calls: AtomicUsize::new(0),
        }))
    }
}

impl CheckoutProbe for MutatingProbe {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let client = self.pool.get().await.expect("probe checkout");
            client
                .batch_execute(&self.sql)
                .await
                .expect("the probe's concurrent change");
            CheckoutState::Clean
        })
    }
}

/// The release-ok and hand-off-ok seeds, each task and its holder.
fn transfer_ok_cases() -> [(Case, &'static str, &'static str); 2] {
    [
        (release_ok(), RELEASE_TASK, RELEASE_HOLDER),
        (hand_off_ok(), HAND_OFF_TASK, HAND_OFF_HOLDER),
    ]
}

/// Run the release-ok and hand-off-ok seeds with a probe that commits `change(case)` mid-
/// transfer. Each outcome is the answer (as JSON and as text), the probe's call count, the
/// task's owner, the frames published and the lifecycle events written.
fn locked_recheck_outcomes(change: impl Fn(&Case) -> String) -> Result<Vec<Value>> {
    // Without a database the callers fail here by name; the shared helper would skip it and
    // leave them no outcomes to compare.
    database_url_for_tests()?;
    let mut outcomes = Vec::new();
    for (case, task, _) in transfer_ok_cases() {
        let sql = change(&case);
        with_database_url(async |url, client| {
            seed_transfer(&client, &case, "coordinator", &coordinator()).await?;
            let probe = MutatingProbe::new(&url, sql)?;
            let (registry, publisher) = transfer_registry(&url, Some(probe.clone()))?;
            let answer = call_transfer(&registry, &case, TRANSFER_CALLER).await?;
            outcomes.push(json!({
                "case": case.name,
                "text": answer.to_string(),
                "answer": answer,
                "probed": probe.calls.load(Ordering::SeqCst),
                "owner": task_owner(&client, task).await?,
                "frames": published(&publisher),
                "events": lifecycle_events(&client, task).await?.len(),
            }));
            Ok(())
        })?;
    }
    Ok(outcomes)
}

/// The outcomes of a transfer refused under the lock with `answers` (release, then hand-off):
/// probed once, the holder still owns the task, no frame and no lifecycle event.
fn refused_unmoved(answers: [Value; 2]) -> Vec<Value> {
    transfer_ok_cases()
        .into_iter()
        .zip(answers)
        .map(|((case, _, holder), answer)| {
            json!({
                "case": case.name,
                "text": answer.to_string(),
                "answer": answer,
                "probed": 1,
                "owner": holder,
                "frames": [],
                "events": 0,
            })
        })
        .collect()
}

/// The caller's authority is read again inside the locked write, so a definition disabled
/// after the unlocked check refuses the transfer and moves nothing, as Python's locked recheck
/// refuses it (`_claim_release.py:142-149`, `:255-266`). The hand-off answer is native's
/// documented wording.
#[test]
fn claim_transfer_rechecks_the_callers_definition_under_the_lock() -> Result<()> {
    let outcomes = locked_recheck_outcomes(|_| {
        format!("UPDATE agent_definitions SET enabled = false WHERE name = '{TRANSFER_DEFINITION}'")
    })?;
    let refused = |error: &str| json!({"error": error, "error_code": "claim_authority_required", "success": false});
    assert_eq!(
        outcomes,
        refused_unmoved([
            refused("Caller lacks authority to release this claim"),
            refused("Caller lacks authority to hand off this task's claim"),
        ])
    );
    Ok(())
}

/// A transfer stays bound to the project it was admitted in: when the caller, the other
/// parties and the task all move to another project before the lock, the locked task row is
/// outside the admitted project and is not found, as Python's locked row check answers
/// (`_claim_release.py:138-139`, `:251-252`). The admitted project's definition is never
/// applied to the moved caller.
#[test]
fn claim_transfer_stays_bound_to_the_admitted_project() -> Result<()> {
    const MOVED: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b0e00";
    let outcomes = locked_recheck_outcomes(|case| {
        format!(
            "INSERT INTO projects (id, name) VALUES ('{MOVED}', 'claim-transfer-moved');
             UPDATE sessions SET project_id = '{MOVED}' WHERE project_id = '{project}';
             UPDATE tasks SET project_id = '{MOVED}' WHERE project_id = '{project}';",
            project = case.project,
        )
    })?;
    let not_found =
        json!({"error": "Task not found", "error_code": "task_not_found", "success": false});
    assert_eq!(outcomes, refused_unmoved([not_found.clone(), not_found]));
    Ok(())
}

/// The holder's checkout evidence is read again under the lock: when the holder's workspace
/// moves while the probe inspects it, the transfer answers `holder_checkout_changed` and moves
/// nothing.
#[test]
fn claim_transfer_refuses_when_the_holders_checkout_changes() -> Result<()> {
    let outcomes = locked_recheck_outcomes(|case| {
        format!(
            "UPDATE sessions SET workspace_path = '/synthetic/holder-moved-' || gen_random_uuid()
             WHERE project_id = '{project}'",
            project = case.project,
        )
    })?;
    let changed = json!({
        "error": "The holder's checkout changed while it was checked. No claim changes were saved.",
        "error_code": "holder_checkout_changed",
        "success": false,
    });
    assert_eq!(outcomes, refused_unmoved([changed.clone(), changed]));
    Ok(())
}

// `delete_task` in the dormant delete candidate (RED 3651).

const DELETE_WRITER: &str = "d8000000-0000-4000-8000-000000000001";
const DELETE_CHILD: &str = "d8000000-0000-4000-8000-000000000002";
const DELETE_PARENT: &str = "d8000000-0000-4000-8000-000000000003";
const DELETE_OTHER_PROJECT: &str = "d8000000-0000-4000-8000-000000000004";
const DELETE_FOREIGN_TASK: &str = "d8000000-0000-4000-8000-000000000005";
const DELETE_MISSING: &str = "d8000000-0000-4000-8000-000000000006";
const DELETE_UNCLAIMED: &str = "d8000000-0000-4000-8000-000000000007";
const DELETE_DEPENDENT: &str = "d8000000-0000-4000-8000-000000000008";
const DELETE_ROOT: &str = "d8000000-0000-4000-8000-000000000009";
const DELETE_CLOSED_PARENT: &str = "d8000000-0000-4000-8000-00000000000a";
const DELETE_CLOSED_CHILD: &str = "d8000000-0000-4000-8000-00000000000b";

/// Answers every vacated-parent evaluation with one fixed decision and records each
/// evaluated task id with its `closure_intent`, in call order.
struct Vacated {
    allow: bool,
    calls: Mutex<Vec<(String, String)>>,
}

impl Vacated {
    fn new(allow: bool) -> Arc<Self> {
        Arc::new(Self {
            allow,
            calls: Mutex::default(),
        })
    }

    fn evaluated(&self) -> Vec<(String, String)> {
        self.calls.lock().expect("evaluations").clone()
    }
}

impl ClosureEvaluator for Vacated {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        let task = snapshot.task["id"].as_str().unwrap_or_default().to_owned();
        let intent = snapshot.facts["closure_intent"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.calls
            .lock()
            .expect("evaluations")
            .push((task.clone(), intent));
        let decision = ClosureDecision {
            allowed: self.allow,
            blockers: if self.allow {
                Vec::new()
            } else {
                vec!["synthetic block".into()]
            },
            policy_revision: "policy".into(),
            snapshot_revision: format!("revision-{task}"),
        };
        Box::pin(async move { Ok(decision) })
    }
}

fn delete_registry(url: &str, evaluator: &Arc<Vacated>) -> Result<ToolRegistry> {
    let evaluator: Arc<dyn ClosureEvaluator> = Arc::clone(evaluator) as _;
    Ok(registry(vec![delete_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        evaluator,
    )])?)
}

/// [`delete_registry`] over a pool armed with the write fence, as the daemon's pool is: the
/// vacated-parent close runs in a fenced transaction, which an unarmed pool refuses.
async fn armed_delete_registry(
    client: &Client,
    url: &str,
    evaluator: &Arc<Vacated>,
) -> Result<ToolRegistry> {
    const TOKEN: &str = "tasks-mcp-delete-test";
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&TOKEN],
        )
        .await?;
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-gtasks-mcp-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(TOKEN, 1));
    let evaluator: Arc<dyn ClosureEvaluator> = Arc::clone(evaluator) as _;
    Ok(registry(vec![delete_candidate_fragment(
        Arc::new(pool),
        MACHINE.parse()?,
        evaluator,
    )])?)
}

/// A stored task as (id, project, parent, sequence number, open).
type TaskRow = (String, String, Option<String>, i64, bool);
/// A dependency edge as (task, depends on, type).
type Edge = (String, String, String);
type Graph = (Vec<TaskRow>, Vec<Edge>);

/// Every stored task and dependency edge, in a stable order.
async fn task_graph(client: &Client) -> Result<Graph> {
    let tasks = client
        .query(
            "SELECT id::text, project_id::text, parent_task_id::text, seq_num::bigint,
                    closed_at IS NULL
             FROM tasks ORDER BY project_id, seq_num",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    let edges = client
        .query(
            "SELECT task_id::text, depends_on::text, dep_type FROM task_dependencies
             ORDER BY 1, 2, 3",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    Ok((tasks, edges))
}

/// `graph` with the named tasks and their edges gone.
fn without(graph: &Graph, removed: &[&str]) -> Graph {
    let gone = |id: &String| removed.contains(&id.as_str());
    (
        graph
            .0
            .iter()
            .filter(|row| !gone(&row.0))
            .cloned()
            .collect(),
        graph
            .1
            .iter()
            .filter(|edge| !gone(&edge.0) && !gone(&edge.1))
            .cloned()
            .collect(),
    )
}

async fn insert_task(
    client: &Client,
    id: &str,
    project: &str,
    seq: i32,
    parent: Option<&str>,
    owner: Option<&str>,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, parent_task_id, claimed_by_session_id)
             VALUES ($1::text::uuid, $2::text::uuid, 'delete fixture', $3,
                     $4::text::uuid, $5::text::uuid)",
            &[&id, &project, &seq, &parent, &owner],
        )
        .await?;
    Ok(())
}

/// An agent run on `task` from `parent` to `child` in `status`.
async fn delegate(
    client: &Client,
    parent: &str,
    child: &str,
    status: &str,
    task: &str,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                     'codex', $4, 'fixture', $5::text::uuid)",
            &[&MACHINE, &parent, &child, &status, &task],
        )
        .await?;
    Ok(())
}

async fn closed_state(
    client: &Client,
    task: &str,
) -> Result<(bool, Option<String>, Option<String>)> {
    let row = client
        .query_one(
            "SELECT closed_at IS NOT NULL, closed_reason, closed_in_session_id::text
             FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

#[test]
fn delete_candidate_descriptor_matches_python_listing() -> Result<()> {
    let registry = delete_registry("postgresql://test@127.0.0.1:1/test", &Vacated::new(true))?;
    assert_eq!(names(&registry, TASKS), ["delete_task"]);
    let registered = registry.tool(TASKS, "delete_task").expect("delete_task");
    let schema = recorded_schema("delete_task");
    let listed = recorded_listing(TASKS)
        .into_iter()
        .find(|entry| entry["name"] == "delete_task")
        .expect("delete_task in recording");
    assert_eq!(registered.description(), schema["description"]);
    assert_eq!(registered.input_schema(), &schema["inputSchema"]);
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    assert!(!registered.read_only());
    Ok(())
}

/// Python's three recorded calls, with their row deltas: the unclaimed leaf is removed, and
/// both refusals change no task or edge. None of the three vacates a parent.
#[test]
fn delete_task_replays_pythons_recorded_cases() -> Result<()> {
    let cases: [(Case, &[&str]); 3] = [
        (
            seeded!(
                "tasks_mcp_delete_task_ok",
                "c9f03b67-8254-555d-a5db-2fc93c3d685b"
            ),
            &["7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a71"],
        ),
        (
            seeded!(
                "tasks_mcp_delete_task_has_dependents",
                "f516f2ad-1e33-5dab-9759-caec90dc0c2d"
            ),
            &[],
        ),
        (
            seeded!(
                "tasks_mcp_delete_task_has_children",
                "72a6b864-8320-59db-b784-e096ae4f945a"
            ),
            &[],
        ),
    ];
    for (case, removed) in cases {
        with_database_url(async |url, client| {
            seed_machine(&client).await?;
            replay(&client, &case).await?;
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 1)",
                    &[&DELETE_WRITER, &MACHINE, &case.project],
                )
                .await?;
            let before = task_graph(&client).await?;
            let evaluator = Vacated::new(true);
            call(
                &delete_registry(&url, &evaluator)?,
                &case,
                session_context(DELETE_WRITER, case.project),
            )
            .await?;
            assert_eq!(
                task_graph(&client).await?,
                without(&before, removed),
                "{}",
                case.name
            );
            assert_eq!(evaluator.evaluated(), [], "{}", case.name);
            Ok(())
        })?;
    }
    Ok(())
}

/// Python checks the caller's authority over the named task before it deletes
/// (`_lifecycle_delete.py:36-38`), so another session's claim answers first: before the child
/// and dependent refusals, and before a cascade. An installed `manage_task_claims` grant
/// admits the caller; the delete then answers its own refusal, and a cascade removes the
/// child and the dependent.
#[test]
fn delete_task_refuses_another_sessions_claim_before_children_and_dependents() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        insert_task(
            &client,
            DELETE_CHILD,
            LINK_PROJECT,
            3,
            Some(LINK_TASK),
            None,
        )
        .await?;
        client
            .execute(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
                &[&LINK_OTHER_TASK, &LINK_TASK],
            )
            .await?;
        let evaluator = Vacated::new(true);
        let registry = delete_registry(&url, &evaluator)?;
        let delete = |arguments: Value| {
            registry.call(
                TASKS,
                "delete_task",
                session_context(LINK_CALLER, LINK_PROJECT),
                arguments,
            )
        };
        let before = task_graph(&client).await?;
        for arguments in [
            json!({"task_id": "#1"}),
            json!({"task_id": "#1", "unlink": true}),
            json!({"task_id": "#1", "cascade": true}),
        ] {
            assert_eq!(
                delete(arguments.clone()).await?,
                claim_conflict("delete_task", "#1", LINK_OWNER),
                "{arguments}"
            );
        }
        assert_eq!(task_graph(&client).await?, before);

        seed_link_claim_grant(&client).await?;
        assert_eq!(
            delete(json!({"task_id": "#1"})).await?,
            json!({
                "success": false,
                "error": "has_children",
                "message": format!("Task {LINK_TASK} has children. Use cascade=True to delete."),
                "suggestion": "Use cascade=True to delete task #1 and all its subtasks.",
            })
        );
        assert_eq!(task_graph(&client).await?, before);
        assert_eq!(
            delete(json!({"task_id": "#1", "cascade": true})).await?,
            json!({"ref": "#1", "deleted_task_id": LINK_TASK})
        );
        assert_eq!(
            task_graph(&client).await?,
            without(&before, &[LINK_TASK, DELETE_CHILD, LINK_OTHER_TASK])
        );
        assert_eq!(evaluator.evaluated(), []);
        Ok(())
    })
}

/// The owner deletes its own claimed task. Another session deletes it only while a pending or
/// running agent run on that task links the two, in either direction
/// (`_authorization.py:30-69`); an ended run admits nothing.
#[test]
fn delete_task_admits_the_owner_and_a_live_delegation() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let evaluator = Vacated::new(true);
        let registry = delete_registry(&url, &evaluator)?;
        let delete = |session: &'static str, task: &'static str| {
            registry.call(
                TASKS,
                "delete_task",
                session_context(session, LINK_PROJECT),
                json!({"task_id": task}),
            )
        };
        let before = task_graph(&client).await?;

        delegate(&client, LINK_OWNER, LINK_CALLER, "success", LINK_OTHER_TASK).await?;
        assert_eq!(
            delete(LINK_CALLER, "#2").await?,
            claim_conflict("delete_task", "#2", LINK_OWNER)
        );
        assert_eq!(task_graph(&client).await?, before);

        // The caller spawned the owner: a pending run in the other direction admits it.
        delegate(&client, LINK_CALLER, LINK_OWNER, "pending", LINK_OTHER_TASK).await?;
        assert_eq!(
            delete(LINK_CALLER, "#2").await?,
            json!({"ref": "#2", "deleted_task_id": LINK_OTHER_TASK})
        );
        assert_eq!(
            delete(LINK_OWNER, "#1").await?,
            json!({"ref": "#1", "deleted_task_id": LINK_TASK})
        );
        assert_eq!(
            task_graph(&client).await?,
            without(&before, &[LINK_TASK, LINK_OTHER_TASK])
        );
        Ok(())
    })
}

/// With no session a claimed task answers Python's SESSION_REQUIRED, which names the owner
/// (`_authorization.py:105-112`); an unclaimed task stays open to a call with no session.
#[test]
fn delete_task_without_a_session_needs_one_only_for_a_claimed_task() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        insert_task(&client, DELETE_UNCLAIMED, LINK_PROJECT, 3, None, None).await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;
        let sessionless = ToolContext {
            project_id: Some(LINK_PROJECT.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..Default::default()
        };
        let before = task_graph(&client).await?;
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "delete_task",
                    sessionless.clone(),
                    json!({"task_id": "#1", "cascade": true}),
                )
                .await?,
            json!({
                "success": false,
                "status": "error",
                "error": format!(
                    "Cannot delete_task: task #1 is claimed by session '{LINK_OWNER}' and no session context is available."
                ),
                "error_code": "SESSION_REQUIRED",
                "claimed_by": LINK_OWNER,
            })
        );
        assert_eq!(task_graph(&client).await?, before);
        assert_eq!(
            registry
                .call(TASKS, "delete_task", sessionless, json!({"task_id": "#3"}))
                .await?,
            json!({"ref": "#3", "deleted_task_id": DELETE_UNCLAIMED})
        );
        assert_eq!(
            task_graph(&client).await?,
            without(&before, &[DELETE_UNCLAIMED])
        );
        Ok(())
    })
}

/// Unresolvable references answer Python's bare error with the resolver's text
/// (`_lifecycle_delete.py:26-29`). A task of another project named by its UUID resolves
/// without project scope (`_resolution.py:52-56`) and is deleted as Python deletes it, by its
/// own `#N`.
#[test]
fn delete_task_answers_not_found_and_deletes_another_projects_task_by_uuid() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other')",
                &[&DELETE_OTHER_PROJECT],
            )
            .await?;
        insert_task(
            &client,
            DELETE_FOREIGN_TASK,
            DELETE_OTHER_PROJECT,
            1,
            None,
            None,
        )
        .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;
        let before = task_graph(&client).await?;
        for (reference, error) in [
            ("#99", "Task #99 not found in project".to_owned()),
            (DELETE_MISSING, format!("Task {DELETE_MISSING} not found")),
            (
                "other#1",
                "Task reference 'other#1' does not match scoped project 'guarded-links'".to_owned(),
            ),
        ] {
            assert_eq!(
                registry
                    .call(
                        TASKS,
                        "delete_task",
                        session_context(LINK_CALLER, LINK_PROJECT),
                        json!({"task_id": reference, "cascade": true}),
                    )
                    .await?,
                json!({"error": error}),
                "{reference}"
            );
        }
        assert_eq!(task_graph(&client).await?, before);
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "delete_task",
                    session_context(LINK_CALLER, LINK_PROJECT),
                    json!({"task_id": DELETE_FOREIGN_TASK, "cascade": true}),
                )
                .await?,
            json!({"ref": "#1", "deleted_task_id": DELETE_FOREIGN_TASK})
        );
        assert_eq!(
            task_graph(&client).await?,
            without(&before, &[DELETE_FOREIGN_TASK])
        );
        Ok(())
    })
}

/// Deleting a parent's last open child evaluates the vacated parent after the delete commits
/// (`_lifecycle.py:543-553`): an allowed parent closes as done with no session attribution,
/// and a denied one stays open while the delete still answers.
#[test]
fn delete_task_closes_the_vacated_parent_through_the_evaluator() -> Result<()> {
    for allow in [true, false] {
        with_database_url(async |url, client| {
            seed_guarded_links(&client).await?;
            insert_task(&client, DELETE_PARENT, LINK_PROJECT, 3, None, None).await?;
            insert_task(
                &client,
                DELETE_CHILD,
                LINK_PROJECT,
                4,
                Some(DELETE_PARENT),
                None,
            )
            .await?;
            let evaluator = Vacated::new(allow);
            let registry = armed_delete_registry(&client, &url, &evaluator).await?;
            assert_eq!(
                registry
                    .call(
                        TASKS,
                        "delete_task",
                        session_context(LINK_CALLER, LINK_PROJECT),
                        json!({"task_id": "#4"}),
                    )
                    .await?,
                json!({"ref": "#4", "deleted_task_id": DELETE_CHILD}),
                "allow {allow}"
            );
            assert_eq!(
                evaluator.evaluated(),
                [(DELETE_PARENT.to_owned(), "ancestor".to_owned())],
                "allow {allow}"
            );
            let expected = if allow {
                (true, Some("done".to_owned()), None)
            } else {
                (false, None, None)
            };
            assert_eq!(
                closed_state(&client, DELETE_PARENT).await?,
                expected,
                "allow {allow}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A cascade needs the caller's claim authority over every task it would delete. Python checks
/// the named task only (`_lifecycle_delete.py:36`, `_lifecycle.py:470-530`) and so deletes a
/// child or dependent another session claims; native refuses the whole cascade, naming the
/// claimed task, and keeps the graph (declared difference, coordinator ruling on order 3651).
/// Every member, closed ones included, takes the named task's authority rule. A member of
/// another project is deleted with the cascade, as Python's walk deletes it
/// (`_lifecycle.py:470-530` reads no project). An installed `manage_task_claims` grant admits
/// the cascade.
#[test]
fn delete_task_cascade_needs_authority_over_every_task_it_deletes() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        // #3 has a child #4 another session claims; #6, which that session claims, depends
        // on #5.
        insert_task(&client, DELETE_PARENT, LINK_PROJECT, 3, None, None).await?;
        insert_task(
            &client,
            DELETE_CHILD,
            LINK_PROJECT,
            4,
            Some(DELETE_PARENT),
            Some(LINK_OWNER),
        )
        .await?;
        insert_task(&client, DELETE_UNCLAIMED, LINK_PROJECT, 5, None, None).await?;
        insert_task(
            &client,
            DELETE_DEPENDENT,
            LINK_PROJECT,
            6,
            None,
            Some(LINK_OWNER),
        )
        .await?;
        client
            .execute(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
                &[&DELETE_DEPENDENT, &DELETE_UNCLAIMED],
            )
            .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;
        let cascade = |task: &'static str| {
            registry.call(
                TASKS,
                "delete_task",
                session_context(LINK_CALLER, LINK_PROJECT),
                json!({"task_id": task, "cascade": true}),
            )
        };
        let before = task_graph(&client).await?;
        assert_eq!(
            cascade("#3").await?,
            claim_conflict("delete_task", "#4", LINK_OWNER)
        );
        assert_eq!(
            cascade("#5").await?,
            claim_conflict("delete_task", "#6", LINK_OWNER)
        );
        assert_eq!(task_graph(&client).await?, before);

        // A cascade member of another project is deleted with the cascade. A closed member
        // that keeps a claim needs authority like any claimed task, as Python's named-task
        // rule reads the claim whatever the state.
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other')",
                &[&DELETE_OTHER_PROJECT],
            )
            .await?;
        insert_task(&client, DELETE_ROOT, LINK_PROJECT, 7, None, None).await?;
        insert_task(
            &client,
            DELETE_FOREIGN_TASK,
            DELETE_OTHER_PROJECT,
            1,
            None,
            None,
        )
        .await?;
        client
            .execute(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
                &[&DELETE_FOREIGN_TASK, &DELETE_ROOT],
            )
            .await?;
        insert_task(&client, DELETE_CLOSED_PARENT, LINK_PROJECT, 8, None, None).await?;
        insert_task(
            &client,
            DELETE_CLOSED_CHILD,
            LINK_PROJECT,
            9,
            Some(DELETE_CLOSED_PARENT),
            Some(LINK_OWNER),
        )
        .await?;
        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                 WHERE id = $1::text::uuid",
                &[&DELETE_CLOSED_CHILD],
            )
            .await?;
        let seeded = task_graph(&client).await?;
        assert_eq!(
            cascade("#7").await?,
            json!({"ref": "#7", "deleted_task_id": DELETE_ROOT})
        );
        let before = without(&seeded, &[DELETE_ROOT, DELETE_FOREIGN_TASK]);
        assert_eq!(task_graph(&client).await?, before);
        assert_eq!(
            cascade("#8").await?,
            claim_conflict("delete_task", "#9", LINK_OWNER)
        );
        assert_eq!(task_graph(&client).await?, before);

        seed_link_claim_grant(&client).await?;
        assert_eq!(
            cascade("#8").await?,
            json!({"ref": "#8", "deleted_task_id": DELETE_CLOSED_PARENT})
        );
        assert_eq!(
            cascade("#3").await?,
            json!({"ref": "#3", "deleted_task_id": DELETE_PARENT})
        );
        assert_eq!(
            cascade("#5").await?,
            json!({"ref": "#5", "deleted_task_id": DELETE_UNCLAIMED})
        );
        assert_eq!(
            task_graph(&client).await?,
            without(
                &before,
                &[
                    DELETE_CLOSED_PARENT,
                    DELETE_CLOSED_CHILD,
                    DELETE_PARENT,
                    DELETE_CHILD,
                    DELETE_UNCLAIMED,
                    DELETE_DEPENDENT
                ]
            )
        );
        Ok(())
    })
}
