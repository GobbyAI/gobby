//! The dormant `gobby-tasks-ops` annotation writes: `set_affected_files`, `set_artifact`,
//! `set_artifacts_atomic`, `clear_isolation_pair` and `append_description_section`
//! (`mcp_proxy/tools/tasks/_affected_files.py:177-241`, `tasks/_artifacts.py:104-290`).
//!
//! Oracles: descriptors, briefs and listing order come from the recorded
//! `tasks_mcp_schema_<tool>` and `tasks_mcp_list_tools_gobby_tasks_ops` cases; each tool's
//! answer and table delta from its recorded REST cases (ok, claim authority required, and under
//! protection, which Python does not gate). The rest pins Python's authority and source rules
//! beyond the recordings. A UUID names a task of any project, as Python's
//! `resolve_task_id_for_mcp` reads it (`tasks/_resolution.py:52-56`); `#N` and paths resolve
//! in the caller's project.
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::mcp::{annotation_candidate_fragments, compose, read_fragments, write_fragments};
use gobby_tasks::write::annotations::append_description_section;
use serde_json::{Value, json};
use tokio_postgres::Client;

use support::with_database_url;

const OPS: &str = "gobby-tasks-ops";
const MACHINE: &str = "7c000000-0000-4000-8000-000000000001";
const FENCE: &str = "annotation-tools-test";
const APPLICATION: &str = "gobby-gdaemon-annotation-tools-test";
const WRITES: [&str; 5] = [
    "set_affected_files",
    "set_artifact",
    "set_artifacts_atomic",
    "clear_isolation_pair",
    "append_description_section",
];
/// The ops reads already native, which the writes must list around.
const READS: [&str; 3] = ["get_affected_files", "find_file_overlaps", "get_artifacts"];

/// A synthetic project of the behavior tests, its owner, caller and tasks.
const PROJECT: &str = "7c000000-0000-4000-8000-000000000010";
const OTHER_PROJECT: &str = "7c000000-0000-4000-8000-000000000011";
const OWNER: &str = "7c000000-0000-4000-8000-000000000020";
const CALLER: &str = "7c000000-0000-4000-8000-000000000021";
const OPEN: &str = "7c000000-0000-4000-8000-000000000030";
const CLAIMED: &str = "7c000000-0000-4000-8000-000000000031";
const FOREIGN: &str = "7c000000-0000-4000-8000-000000000032";
const ABSENT: &str = "7c000000-0000-4000-8000-000000000039";
const SANCTIONED: &str =
    "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.";

macro_rules! contract {
    ($name:literal) => {
        include_str!(concat!("../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! case {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: contract!($name),
            sql: include_str!(concat!("../../../tests/contracts/v3/seeds/", $name, ".sql")),
        }
    };
}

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

fn recorded_schema(tool: &str) -> Value {
    let json = match tool {
        "set_affected_files" => contract!("tasks_mcp_schema_set_affected_files"),
        "set_artifact" => contract!("tasks_mcp_schema_set_artifact"),
        "set_artifacts_atomic" => contract!("tasks_mcp_schema_set_artifacts_atomic"),
        "clear_isolation_pair" => contract!("tasks_mcp_schema_clear_isolation_pair"),
        "append_description_section" => {
            contract!("tasks_mcp_schema_append_description_section_ok")
        }
        other => panic!("no recorded schema for {other}"),
    };
    structured(json)["tool"].clone()
}

fn recorded_listing() -> Vec<Value> {
    structured(contract!("tasks_mcp_list_tools_gobby_tasks_ops"))["tools"]
        .as_array()
        .expect("recorded tools")
        .clone()
}

/// The 15 recorded REST cases with each case's project.
fn cases() -> Vec<Case> {
    vec![
        case!(
            "tasks_ops_set_affected_files_ok",
            "df324a7b-a647-5082-b5c2-d0eda19e11f0"
        ),
        case!(
            "tasks_ops_set_affected_files_claim_authority_required",
            "0bab4986-c21e-58a8-87dc-bdce514ece08"
        ),
        case!(
            "tasks_ops_set_affected_files_under_protection",
            "d7553859-bd95-533d-b548-8260a18d6b13"
        ),
        case!(
            "tasks_ops_set_artifact_ok",
            "44c9e2f8-caf0-52e3-b356-3769b49c5bd0"
        ),
        case!(
            "tasks_ops_set_artifact_claim_authority_required",
            "4a869538-1308-5b5f-9438-91f35a72168d"
        ),
        case!(
            "tasks_ops_set_artifact_under_protection",
            "9537bea2-1e42-5dbd-9376-03357608e8bb"
        ),
        case!(
            "tasks_ops_set_artifacts_atomic_ok",
            "377f827c-b59b-5a0a-992d-14cd5b4dccd7"
        ),
        case!(
            "tasks_ops_set_artifacts_atomic_claim_authority_required",
            "320ef3e8-a536-5d99-b1c0-8ea3e769a4a7"
        ),
        case!(
            "tasks_ops_set_artifacts_atomic_under_protection",
            "26bf707b-507d-5ee1-95d0-e5e5fb485e46"
        ),
        case!(
            "tasks_ops_clear_isolation_pair_ok",
            "a0d194e8-9ea2-5a58-8e61-ffad157db953"
        ),
        case!(
            "tasks_ops_clear_isolation_pair_claim_authority_required",
            "a9ccf2ef-b0b7-541f-bd81-b6af4cb2bba9"
        ),
        case!(
            "tasks_ops_clear_isolation_pair_under_protection",
            "8139f4b2-451a-5800-a9bb-25da5cb5bc16"
        ),
        case!(
            "tasks_ops_append_description_section_ok",
            "99160da7-b5ad-5e61-84a3-20844daa6ffb"
        ),
        case!(
            "tasks_ops_append_description_section_claim_authority_required",
            "f667f5d1-b0af-531a-a797-3efd6c2cf53b"
        ),
        case!(
            "tasks_ops_append_description_section_under_protection",
            "2e82cd50-834c-5cdf-9fc1-fd73d2fb53fd"
        ),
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

/// A fenced pool of two connections, so a test can hold one and leave the tool exactly one.
fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: APPLICATION.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1)),
    ))
}

fn candidate(pool: &Arc<Pool>) -> Result<Arc<ToolRegistry>> {
    Ok(Arc::new(ToolRegistry::new(compose(
        annotation_candidate_fragments(Arc::clone(pool), MACHINE.parse()?),
    ))?))
}

async fn seed_runtime(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&FENCE],
        )
        .await?;
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'annotation-tools@example.invalid', 'annotation tools',
                        'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT '{MACHINE}'::uuid, 'current', owner.id FROM owner;"
        ))
        .await?;
    Ok(())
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

fn agent_context(session: &str, project: &str) -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::Agent {
            session_id: session.to_owned(),
            project_id: project.to_owned(),
            user_id: None,
            agent_run_id: None,
        }),
        ..session_context(session, project)
    }
}

/// A verified call that carries no session, as Python's sessionless operator and scripted flows.
fn sessionless_context(project: &str) -> ToolContext {
    ToolContext {
        project_id: Some(project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::ApiKey {
            user_id: "synthetic-operator".into(),
        }),
        ..Default::default()
    }
}

/// Seed the case project and its credential's session, which the recorder creates outside the
/// seed SQL, then replay the seed. The session is the caller of the recorded call.
async fn replay(client: &Client, case: &Case) -> Result<ToolContext> {
    let recorded = parsed(case.json);
    let label = recorded["credential"]
        .as_str()
        .and_then(|credential| credential.strip_prefix("session:"))
        .context("session credential")?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&case.project, &case.name],
        )
        .await?;
    let session: String = client
        .query_one(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'claude', $3::text::uuid, 'active', 1)
             RETURNING id::text",
            &[&format!("{}/{label}", case.name), &MACHINE, &case.project],
        )
        .await?
        .get(0);
    client.batch_execute(case.sql).await?;
    Ok(session_context(&session, case.project))
}

/// One recorded table's rows in the case project, keyed by the recorded key columns.
async fn table_rows(
    client: &Client,
    spec: &Value,
    project: &str,
) -> Result<BTreeMap<String, Value>> {
    let table = spec["table"].as_str().context("delta table")?;
    let columns: Vec<&str> = spec["columns"]
        .as_array()
        .context("delta columns")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let object = columns
        .iter()
        .map(|column| format!("'{column}', {column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let scope = match table {
        "tasks" => "project_id = $1::text::uuid",
        _ => "task_id IN (SELECT id FROM tasks WHERE project_id = $1::text::uuid)",
    };
    let rows: Value = client
        .query_one(
            &format!(
                "SELECT COALESCE(jsonb_agg(jsonb_build_object({object})), '[]'::jsonb)
                 FROM {table} WHERE {scope}"
            ),
            &[&project],
        )
        .await?
        .get(0);
    let mut keyed = BTreeMap::new();
    for row in rows.as_array().context("rows")? {
        let key: serde_json::Map<String, Value> = spec["key"]
            .as_array()
            .context("delta key")?
            .iter()
            .filter_map(Value::as_str)
            .map(|column| (column.to_owned(), row[column].clone()))
            .collect();
        keyed.insert(Value::Object(key).to_string(), row.clone());
    }
    Ok(keyed)
}

fn sorted(mut values: Vec<Value>) -> Vec<Value> {
    values.sort_by_key(Value::to_string);
    values
}

/// The delta between two snapshots of one table in the recorder's shape.
fn delta(spec: &Value, before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) -> Value {
    let added = after
        .iter()
        .filter(|(key, _)| !before.contains_key(*key))
        .map(|(_, row)| row.clone())
        .collect();
    let removed = before
        .iter()
        .filter(|(key, _)| !after.contains_key(*key))
        .map(|(_, row)| row.clone())
        .collect();
    let mut changed = Vec::new();
    for (key, old) in before {
        let Some(new) = after.get(key) else { continue };
        for column in spec["columns"].as_array().into_iter().flatten() {
            let column = column.as_str().unwrap_or_default();
            if old[column] != new[column] {
                changed.push(json!({
                    "key": serde_json::from_str::<Value>(key).unwrap_or(Value::Null),
                    "column": column,
                    "before": old[column],
                    "after": new[column],
                }));
            }
        }
    }
    json!({"added": sorted(added), "removed": sorted(removed), "changed": sorted(changed)})
}

fn sorted_delta(recorded: &Value) -> Value {
    let list = |key: &str| sorted(recorded[key].as_array().cloned().unwrap_or_default());
    json!({"added": list("added"), "removed": list("removed"), "changed": list("changed")})
}

async fn call(
    registry: &ToolRegistry,
    context: ToolContext,
    tool: &str,
    args: Value,
) -> Result<Value> {
    registry
        .call(OPS, tool, context, args)
        .await
        .map_err(|error| anyhow::anyhow!("{tool}: {error}"))
}

#[test]
fn annotation_descriptors_match_python_listing_and_stay_dormant() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    for name in WRITES {
        assert!(production.tool(OPS, name).is_none(), "{name} is dormant");
    }
    // Contributed after the reads: the order comes from the slots, never the contribution order.
    let mut fragments = read_fragments(Arc::clone(&pool));
    fragments.extend(annotation_candidate_fragments(pool, MACHINE.parse()?));
    let registry = ToolRegistry::new(compose(fragments))?;
    let listing = recorded_listing();
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| WRITES.contains(name) || READS.contains(name))
        .collect();
    let actual: Vec<&str> = registry.tools(OPS).map(|tool| tool.name()).collect();
    assert_eq!(actual, expected);
    for name in WRITES {
        let registered = registry.tool(OPS, name).expect("annotation tool");
        let schema = recorded_schema(name);
        let listed = listing
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("annotation tool in recording");
        assert_eq!(schema["name"], name);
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
fn annotation_tools_replay_python_cases() -> Result<()> {
    with_database_url(async |client, url| {
        seed_runtime(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        for case in cases() {
            let recorded = parsed(case.json);
            let context = replay(&client, &case).await?;
            let specs = recorded["db_delta"].as_array().context("db_delta")?;
            let mut before = Vec::new();
            for spec in specs {
                before.push(table_rows(&client, spec, case.project).await?);
            }
            let invocation = &recorded["invocation"];
            let tool = invocation["tool"].as_str().context("tool")?;
            let output = call(&registry, context, tool, invocation["arguments"].clone()).await?;
            let answer = rest_payload(output);
            assert_eq!(answer, recorded["response"], "{}", case.name);
            assert_eq!(
                answer.to_string(),
                recorded["response"].to_string(),
                "{}",
                case.name
            );
            for (spec, before) in specs.iter().zip(&before) {
                let after = table_rows(&client, spec, case.project).await?;
                assert_eq!(
                    delta(spec, before, &after),
                    sorted_delta(&spec["recorded"]),
                    "{} {}",
                    case.name,
                    spec["table"]
                );
            }
        }
        Ok(())
    })
}

/// The behavior project: an unclaimed task, a task `OWNER` claims, and a task of another
/// project. `CALLER` and `OWNER` are local root sessions on the current machine.
async fn seed_project(client: &Client) -> Result<()> {
    seed_runtime(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'annotation-tools'),
                ($2::text::uuid, 'annotation-tools-other')",
            &[&PROJECT, &OTHER_PROJECT],
        )
        .await?;
    for (id, seq) in [(OWNER, 1), (CALLER, 2)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'claude', $3::text::uuid, 'active',
                         $4)",
                &[&id, &MACHINE, &PROJECT, &seq],
            )
            .await?;
    }
    for (id, project, seq, owner) in [
        (OPEN, PROJECT, 1, None),
        (CLAIMED, PROJECT, 2, Some(OWNER)),
        (FOREIGN, OTHER_PROJECT, 1, None),
    ] {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, description,
                                    claimed_by_session_id)
                 VALUES ($1::text::uuid, $2::text::uuid, 'annotation', $3, $5, 'Existing',
                         $4::text::uuid)",
                &[&id, &project, &seq, &owner, &seq.to_string()],
            )
            .await?;
    }
    Ok(())
}

fn claim_conflict(tool: &str, task_ref: &str) -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": format!("Cannot {tool}: task {task_ref} is claimed by session '{OWNER}'."),
        "error_code": "TASK_CLAIM_CONFLICT",
        "claimed_by": OWNER,
        "message": SANCTIONED,
    })
}

/// One call per tool against `task`, each argument set valid for its schema.
fn calls(task: &str) -> [(&'static str, Value); 5] {
    [
        (
            "set_affected_files",
            json!({"task_id": task, "files": ["a.py"]}),
        ),
        (
            "set_artifact",
            json!({"task_id": task, "field": "plan_file_path", "value": "plans/a.md"}),
        ),
        (
            "set_artifacts_atomic",
            json!({"task_id": task, "fields": {"plan_file_path": "plans/b.md"}}),
        ),
        (
            "clear_isolation_pair",
            json!({"task_id": task, "family": "clone"}),
        ),
        (
            "append_description_section",
            json!({"task_id": task, "heading": "Audit", "body": "Body."}),
        ),
    ]
}

/// A task's description, affected files and artifact row.
async fn annotations(client: &Client, task: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT jsonb_build_object(
                'description', (SELECT description FROM tasks WHERE id = $1::text::uuid),
                'files', (SELECT COALESCE(jsonb_object_agg(file_path, annotation_source), '{}')
                          FROM task_affected_files WHERE task_id = $1::text::uuid),
                'artifacts', (SELECT to_jsonb(a) - 'updated_at' FROM task_artifacts a
                              WHERE task_id = $1::text::uuid))",
            &[&task],
        )
        .await?
        .get(0))
}

fn set_plan(value: &str) -> Value {
    json!({"task_id": "#2", "field": "plan_file_path", "value": value})
}

#[test]
fn claim_authority_admits_owner_delegation_and_grant_only() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let caller = || session_context(CALLER, PROJECT);
        let untouched = annotations(&client, CLAIMED).await?;
        for (tool, args) in calls("#2") {
            let refused = call(&registry, caller(), tool, args).await?;
            let expected = claim_conflict(tool, "#2");
            assert_eq!(refused, expected, "{tool}");
            assert_eq!(refused.to_string(), expected.to_string(), "{tool}");
        }
        // Authority is checked before the blank heading, as Python orders it.
        let blank = json!({"task_id": "#2", "heading": "  ", "body": "Body."});
        let refused = call(&registry, caller(), "append_description_section", blank).await?;
        assert_eq!(refused, claim_conflict("append_description_section", "#2"));
        assert_eq!(annotations(&client, CLAIMED).await?, untouched);

        // The owner writes as a session and as an agent principal alike.
        for context in [
            session_context(OWNER, PROJECT),
            agent_context(OWNER, PROJECT),
        ] {
            for (tool, args) in calls("#2") {
                let owned = call(&registry, context.clone(), tool, args).await?;
                assert!(owned.get("error").is_none(), "{tool}: {owned}");
            }
        }

        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                         'codex', 'running', 'fixture', $4::text::uuid)",
                &[&MACHINE, &OWNER, &CALLER, &CLAIMED],
            )
            .await?;
        let delegated = call(&registry, caller(), "set_artifact", set_plan("plans/d.md")).await?;
        assert_eq!(delegated["ok"], true, "{delegated}");
        client
            .execute("UPDATE agent_runs SET status = 'success'", &[])
            .await?;
        let ended = call(&registry, caller(), "set_artifact", set_plan("plans/e.md")).await?;
        assert_eq!(ended, claim_conflict("set_artifact", "#2"));

        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, '{\"_agent_type\":\"annotation-claim-fixture\"}')",
                &[&CALLER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'annotation-claim-fixture',
                         '{\"name\":\"annotation-claim-fixture\",
                           \"capabilities\":[\"manage_task_claims\"],
                           \"prompts\":{\"agent\":\"annotation claim fixture\"},
                           \"workflows\":{\"rule_selectors\":{}}}', true)",
                &[&PROJECT],
            )
            .await?;
        let granted = call(&registry, caller(), "set_artifact", set_plan("plans/g.md")).await?;
        assert_eq!(granted["ok"], true, "{granted}");
        assert_eq!(granted["artifacts"]["plan_file_path"], "plans/g.md");
        Ok(())
    })
}

#[test]
fn sessionless_callers_write_only_unclaimed_tasks() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        for (tool, args) in calls("#1") {
            let written = call(&registry, sessionless_context(PROJECT), tool, args).await?;
            assert!(written.get("error").is_none(), "{tool}: {written}");
        }
        let untouched = annotations(&client, CLAIMED).await?;
        for (tool, args) in calls("#2") {
            let refused = call(&registry, sessionless_context(PROJECT), tool, args).await?;
            let expected = json!({
                "success": false,
                "status": "error",
                "error": format!(
                    "Cannot {tool}: task #2 is claimed by session '{OWNER}' and no session \
                     context is available."
                ),
                "error_code": "SESSION_REQUIRED",
                "claimed_by": OWNER,
            });
            assert_eq!(refused, expected, "{tool}");
            assert_eq!(refused.to_string(), expected.to_string(), "{tool}");
        }
        assert_eq!(annotations(&client, CLAIMED).await?, untouched);
        Ok(())
    })
}

/// Python takes the project from the task a UUID names, so an operator's call needs none of its
/// own. The claim refusal stays.
#[test]
fn an_operator_without_a_project_writes_an_unclaimed_task_by_uuid() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let context = || ToolContext {
            project_id: None,
            ..sessionless_context(PROJECT)
        };
        for (tool, args) in calls(OPEN) {
            let written = call(&registry, context(), tool, args).await?;
            assert!(written.get("error").is_none(), "{tool}: {written}");
        }
        let stored = annotations(&client, OPEN).await?;
        assert_eq!(stored["files"], json!({"a.py": "manual"}));
        assert_eq!(stored["artifacts"]["plan_file_path"], "plans/b.md");
        let untouched = annotations(&client, CLAIMED).await?;
        for (tool, args) in calls(CLAIMED) {
            let refused = call(&registry, context(), tool, args).await?;
            assert_eq!(
                refused["error_code"], "SESSION_REQUIRED",
                "{tool}: {refused}"
            );
        }
        assert_eq!(annotations(&client, CLAIMED).await?, untouched);
        Ok(())
    })
}

#[test]
fn unresolved_references_answer_as_the_reads_do() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let pool = pool(&url)?;
        let mut fragments = read_fragments(Arc::clone(&pool));
        fragments.extend(annotation_candidate_fragments(pool, MACHINE.parse()?));
        let registry = ToolRegistry::new(compose(fragments))?;
        let caller = || session_context(CALLER, PROJECT);
        for reference in [ABSENT, "#99"] {
            let read = json!({"task_id": reference});
            let expected = call(&registry, caller(), "get_artifacts", read).await?;
            assert!(expected.get("error").is_some(), "{expected}");
            for (tool, args) in calls(reference) {
                let refused = call(&registry, caller(), tool, args).await?;
                assert_eq!(refused, expected, "{tool} {reference}");
            }
        }
        Ok(())
    })
}

/// A task of another project named by its UUID is written as Python writes it: the five
/// handlers resolve it without project scope (`_artifacts.py:88-101`,
/// `_affected_files.py:186-241`) and check claim authority on the task alone
/// (`_authorization.py:87-129`). An unclaimed task answers and changes exactly as the
/// caller's own unclaimed task does; a claimed one is refused by its `#N`, and the caller's
/// `manage_task_claims` grant, read in the caller's own project, admits it.
#[test]
fn another_projects_task_named_by_uuid_is_written_as_python_writes_it() -> Result<()> {
    const FOREIGN_CLAIMED: &str = "7c000000-0000-4000-8000-000000000033";
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, description,
                                    claimed_by_session_id)
                 VALUES ($1::text::uuid, $2::text::uuid, 'annotation', 2, '2', 'Existing',
                         $3::text::uuid)",
                &[&FOREIGN_CLAIMED, &OTHER_PROJECT, &OWNER],
            )
            .await?;
        let registry = candidate(&pool(&url)?)?;
        let caller = || session_context(CALLER, PROJECT);
        let as_foreign = |value: &Value| -> Result<Value> {
            Ok(serde_json::from_str(
                &value.to_string().replace(OPEN, FOREIGN),
            )?)
        };
        for (tool, args) in calls(OPEN) {
            let own = call(&registry, caller(), tool, args).await?;
            assert!(own.get("error").is_none(), "{tool}: {own}");
            let (_, foreign_args) = calls(FOREIGN)
                .into_iter()
                .find(|(name, _)| *name == tool)
                .expect("each tool has a call");
            let foreign = call(&registry, caller(), tool, foreign_args).await?;
            assert_eq!(
                without_times(&foreign),
                without_times(&as_foreign(&own)?),
                "{tool}"
            );
        }
        assert_eq!(
            annotations(&client, FOREIGN).await?,
            as_foreign(&annotations(&client, OPEN).await?)?
        );

        let untouched = annotations(&client, FOREIGN_CLAIMED).await?;
        for (tool, args) in calls(FOREIGN_CLAIMED) {
            let refused = call(&registry, caller(), tool, args).await?;
            assert_eq!(refused, claim_conflict(tool, "#2"), "{tool}");
        }
        assert_eq!(annotations(&client, FOREIGN_CLAIMED).await?, untouched);

        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, '{\"_agent_type\":\"annotation-claim-fixture\"}')",
                &[&CALLER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'annotation-claim-fixture',
                         '{\"name\":\"annotation-claim-fixture\",
                           \"capabilities\":[\"manage_task_claims\"],
                           \"prompts\":{\"agent\":\"annotation claim fixture\"},
                           \"workflows\":{\"rule_selectors\":{}}}', true)",
                &[&PROJECT],
            )
            .await?;
        let granted = json!({
            "task_id": FOREIGN_CLAIMED,
            "field": "plan_file_path",
            "value": "plans/g.md",
        });
        let granted = call(&registry, caller(), "set_artifact", granted).await?;
        assert_eq!(granted["ok"], true, "{granted}");
        assert_eq!(granted["task_id"], FOREIGN_CLAIMED);
        assert_eq!(granted["artifacts"]["plan_file_path"], "plans/g.md");
        Ok(())
    })
}

/// `value` without the write-time stamps two separate writes cannot share.
fn without_times(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !matches!(key.as_str(), "updated_at" | "created_at"))
                .map(|(key, value)| (key.clone(), without_times(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_times).collect()),
        other => other.clone(),
    }
}

/// A call with no verified caller, or a daemon-owned one, has no provenance and writes nothing.
#[test]
fn unverified_callers_are_refused_before_any_write() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let untouched = annotations(&client, OPEN).await?;
        for caller in [
            None,
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            }),
        ] {
            let context = ToolContext {
                caller,
                project_id: Some(PROJECT.to_owned()),
                machine_id: Some(MACHINE.to_owned()),
                ..Default::default()
            };
            for (tool, args) in calls("#1") {
                assert!(registry.tool(OPS, tool).is_some(), "{tool} is registered");
                let refused = registry.call(OPS, tool, context.clone(), args).await;
                assert!(refused.is_err(), "{tool}: {refused:?}");
            }
        }
        assert_eq!(annotations(&client, OPEN).await?, untouched);
        Ok(())
    })
}

/// The recorded schemas refuse a bad field, family, source or value before the handler runs.
#[test]
fn schema_violations_are_refused_before_the_handler() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let registry = candidate(&pool)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        for (tool, args) in [
            (
                "set_affected_files",
                json!({"task_id": "#1", "files": ["a.py"], "source": "hypothesis"}),
            ),
            (
                "set_artifact",
                json!({"task_id": "#1", "field": "updated_at", "value": "x"}),
            ),
            (
                "set_artifacts_atomic",
                json!({"task_id": "#1", "fields": {"unknown_field": "x"}}),
            ),
            (
                "clear_isolation_pair",
                json!({"task_id": "#1", "family": "integration"}),
            ),
            (
                "append_description_section",
                json!({"task_id": "#1", "heading": 5, "body": "Body."}),
            ),
        ] {
            let context = session_context(CALLER, PROJECT);
            assert!(registry.tool(OPS, tool).is_some(), "{tool} is registered");
            let refused = registry.call(OPS, tool, context, args).await;
            assert!(
                matches!(refused, Err(ToolError::InvalidArguments(_))),
                "{tool}: {refused:?}"
            );
        }
        Ok(())
    })
}

fn set_open(field: &str, value: Value) -> Value {
    json!({"task_id": "#1", "field": field, "value": value})
}

#[test]
fn artifact_values_clear_count_and_refuse_broken_pairs() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let caller = || session_context(CALLER, PROJECT);
        let plan = set_open("plan_file_path", json!("plans/x.md"));
        let stored = call(&registry, caller(), "set_artifact", plan).await?;
        assert_eq!(stored["artifacts"]["plan_file_path"], "plans/x.md");
        let clear = set_open("plan_file_path", Value::Null);
        let cleared = call(&registry, caller(), "set_artifact", clear).await?;
        assert_eq!(cleared["ok"], true, "{cleared}");
        assert_eq!(cleared["task_id"], OPEN);
        assert_eq!(cleared["artifacts"]["plan_file_path"], Value::Null);
        let count = set_open("expansion_attempts", json!(3));
        let counted = call(&registry, caller(), "set_artifact", count).await?;
        assert_eq!(counted["artifacts"]["expansion_attempts"], 3, "{counted}");
        let before = annotations(&client, OPEN).await?;
        let half = set_open("worktree_path", json!("worktrees/x"));
        let broken = call(&registry, caller(), "set_artifact", half).await?;
        let expected = json!({
            "ok": false,
            "error": "artifact_constraint",
            "predicate": "worktree_pair",
            "message": "worktree_path and worktree_id must be set or cleared together",
        });
        assert_eq!(broken, expected);
        assert_eq!(broken.to_string(), expected.to_string());
        let batch = json!({"task_id": "#1", "fields":
            {"worktree_path": "worktrees/x", "plan_file_path": "plans/y.md"}});
        let refused = call(&registry, caller(), "set_artifacts_atomic", batch).await?;
        assert_eq!(refused, expected);
        assert_eq!(annotations(&client, OPEN).await?, before);
        Ok(())
    })
}

#[test]
fn description_sections_append_once_and_refuse_blank_headings() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let caller = || session_context(CALLER, PROJECT);
        let section =
            |heading: &str| json!({"task_id": "#1", "heading": heading, "body": "Body.\n\n"});
        let tool = "append_description_section";
        let first = call(&registry, caller(), tool, section(" Audit ")).await?;
        assert_eq!(
            first,
            json!({"ok": true, "task_id": OPEN, "appended": true})
        );
        let again = call(&registry, caller(), tool, section("Audit")).await?;
        assert_eq!(
            again,
            json!({"ok": true, "task_id": OPEN, "appended": false})
        );
        let blank = call(&registry, caller(), tool, section(" ")).await?;
        let expected = json!({
            "ok": false,
            "error": "invalid_description_section",
            "message": "heading must not be blank",
        });
        assert_eq!(blank, expected);
        assert_eq!(blank.to_string(), expected.to_string());
        assert_eq!(
            annotations(&client, OPEN).await?["description"],
            "Existing\n\n## Audit\nBody.\n"
        );
        Ok(())
    })
}

fn source_files(source: &str, files: Value) -> Value {
    json!({"task_id": "#1", "files": files, "source": source})
}

#[test]
fn affected_file_sources_replace_only_their_own_rows() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        let caller = || session_context(CALLER, PROJECT);
        let tool = "set_affected_files";
        client
            .execute(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 VALUES ($1::text::uuid, 'manual.py', 'manual'),
                        ($1::text::uuid, 'old.py', 'expansion'),
                        ($1::text::uuid, 'seen.py', 'observed'),
                        ($1::text::uuid, 'guess.py', 'hypothesis')",
                &[&OPEN],
            )
            .await?;
        let paths = json!(["manual.py", "new.py", "new.py"]);
        let expansion = call(&registry, caller(), tool, source_files("expansion", paths)).await?;
        let expected = json!({"task_id": OPEN, "files_set": 1, "files": ["new.py"]});
        assert_eq!(expansion, expected);
        assert_eq!(expansion.to_string(), expected.to_string());
        assert_eq!(
            annotations(&client, OPEN).await?["files"],
            json!({"manual.py": "manual", "new.py": "expansion", "seen.py": "observed",
                   "guess.py": "hypothesis"})
        );
        let paths = json!(["later.py"]);
        let observed = call(&registry, caller(), tool, source_files("observed", paths)).await?;
        assert_eq!(
            observed,
            json!({"task_id": OPEN, "files_set": 1, "files": ["later.py"]})
        );
        assert_eq!(
            annotations(&client, OPEN).await?["files"],
            json!({"manual.py": "manual", "new.py": "expansion", "later.py": "observed",
                   "guess.py": "hypothesis"})
        );
        // The default source replaces the whole declared scope and keeps observed evidence.
        let declared = json!({"task_id": "#1", "files": ["later.py", "only.py", "only.py"]});
        let manual = call(&registry, caller(), tool, declared).await?;
        assert_eq!(
            manual,
            json!({"task_id": OPEN, "files_set": 2, "files": ["later.py", "only.py"]})
        );
        assert_eq!(
            annotations(&client, OPEN).await?["files"],
            json!({"later.py": "manual", "only.py": "manual"})
        );
        Ok(())
    })
}

/// The claim is checked inside the write's transaction: a claim committed while the write waits
/// on the task row refuses it, where a separate earlier check would have admitted it.
#[test]
fn a_claim_committed_during_the_write_refuses_it() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let registry = candidate(&pool(&url)?)?;
        for (tool, args) in calls("#1") {
            client
                .batch_execute(&format!(
                    "BEGIN; UPDATE tasks SET claimed_by_session_id = '{OWNER}' WHERE id = '{OPEN}'"
                ))
                .await?;
            let untouched = annotations(&client, OPEN).await?;
            let pending = tokio::spawn({
                let registry = Arc::clone(&registry);
                async move { call(&registry, session_context(CALLER, PROJECT), tool, args).await }
            });
            let waiting = lock_waiters(&client, 1).await?;
            client.batch_execute("COMMIT").await?;
            let answer = pending.await??;
            ensure!(waiting, "{tool} never waited on the task row: {answer}");
            assert_eq!(answer, claim_conflict(tool, "#1"), "{tool}");
            assert_eq!(annotations(&client, OPEN).await?, untouched, "{tool}");
            client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1::text::uuid",
                    &[&OPEN],
                )
                .await?;
        }
        Ok(())
    })
}

/// Wait up to five seconds until `count` of the tools' connections to this test's database wait
/// on a lock. `client` may be inside the row holder's transaction, whose activity snapshot is
/// kept until cleared, so each poll clears it first.
async fn lock_waiters(client: &Client, count: i64) -> Result<bool> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        client
            .execute("SELECT pg_stat_clear_snapshot()", &[])
            .await?;
        let waiting: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1
                   AND wait_event_type = 'Lock'",
                &[&APPLICATION],
            )
            .await?
            .get(0);
        if waiting >= count {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(false)
}

/// A claimed append and an unclaimed append to one task take their locks in one order, so both
/// land. The claimed append queues first on the held task row; had it taken the row before the
/// lifecycle lock the unclaimed append holds, the two would deadlock and one would abort.
#[test]
fn claimed_and_unclaimed_appends_to_one_task_both_land() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let pool = pool(&url)?;
        let registry = candidate(&pool)?;
        client
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM tasks WHERE id = '{OPEN}' FOR UPDATE"
            ))
            .await?;
        let claimed = tokio::spawn({
            let registry = Arc::clone(&registry);
            let args = json!({"task_id": "#1", "heading": "Claimed", "body": "One."});
            async move {
                let context = session_context(CALLER, PROJECT);
                call(&registry, context, "append_description_section", args).await
            }
        });
        let claimed_waits = lock_waiters(&client, 1).await?;
        let unclaimed = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { append_description_section(&pool, OPEN, "Unclaimed", "Two.").await }
        });
        let both_wait = lock_waiters(&client, 2).await?;
        client.batch_execute("COMMIT").await?;
        let claimed = claimed.await??;
        let unclaimed = unclaimed.await?;
        ensure!(
            claimed_waits && both_wait,
            "the appends never queued on the task"
        );
        assert_eq!(
            claimed,
            json!({"ok": true, "task_id": OPEN, "appended": true})
        );
        assert!(matches!(unclaimed, Ok(true)), "{unclaimed:?}");
        let description = annotations(&client, OPEN).await?["description"].clone();
        let description = description.as_str().context("description")?;
        assert!(
            description.contains("## Claimed\nOne.\n")
                && description.contains("## Unclaimed\nTwo.\n"),
            "{description}"
        );
        Ok(())
    })
}

/// Each tool needs one connection at a time: resolving the task gives its connection back
/// before the write takes one.
#[test]
fn each_tool_completes_with_one_free_connection() -> Result<()> {
    with_database_url(async |client, url| {
        seed_project(&client).await?;
        let pool = pool(&url)?;
        let registry = candidate(&pool)?;
        let _held = pool.get().await?;
        for (tool, args) in calls("#1") {
            let answer = call(&registry, session_context(CALLER, PROJECT), tool, args).await?;
            assert!(answer.get("error").is_none(), "{tool}: {answer}");
        }
        Ok(())
    })
}
