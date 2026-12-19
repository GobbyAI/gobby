//! `add_label`, `remove_label` and `update_task` labels in the dormant update candidate
//! (RED 4197, #26545).
//!
//! Python's eight recorded label calls replay through the recorded fixture of `update.rs`: the
//! answer, its text and the `labels` delta. The other cases follow
//! `tasks/_lifecycle_labels.py:22-90`, `tasks/_live_session_label.py:26-76`,
//! `tasks/_crud.py:521-588`, `storage/tasks/_lifecycle.py:235-269`,
//! `storage/tasks/_updates.py:255-268` and `storage/tasks/_label_policy.py:37-73`. A change of
//! the live-session label is admitted for an unspawned terminal session without Python's
//! instruction-loaded gate (coordinator ruling c09988f7, a documented difference).

use anyhow::Context;
use gobby_core::mcp::ToolError;

use super::update::{
    LABEL_REMOVER, insert_definitions, insert_session, seed_recorded, update_registry,
};
use super::*;

macro_rules! label_json {
    ($name:literal) => {
        include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! label_case {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: label_json!($name),
            sql: include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            )),
        }
    };
}

/// An unclaimed task (`#3`) of the guarded-links project, beside its two claimed tasks.
const LABEL_TASK: &str = "d5100000-0000-4000-8000-000000000001";
/// A session of the guarded-links project that is no terminal.
const LABEL_HEADLESS: &str = "d5100000-0000-4000-8000-000000000002";
/// A spawned session of the guarded-links project on the plain synthetic definition.
const LABEL_SPAWNED: &str = "d5100000-0000-4000-8000-000000000003";
/// An unspawned session of the guarded-links project on the plain synthetic definition.
const LABEL_PLAIN: &str = "d5100000-0000-4000-8000-000000000004";
/// Another project, and a seat there whose definition may remove security-review.
const LABEL_OTHER_PROJECT: &str = "d5100000-0000-4000-8000-000000000005";
const LABEL_REMOVER_ELSEWHERE: &str = "d5100000-0000-4000-8000-000000000006";
/// A session id no session row carries, and a task id no task row carries.
const LABEL_UNKNOWN_SESSION: &str = "d5100000-0000-4000-8000-0000000000fe";
const LABEL_MISSING_TASK: &str = "d5100000-0000-4000-8000-0000000000ff";

const LIVE: &str = "live-session";
const REVIEW: &str = "security-review";
const REVIEW_SESSIONLESS: &str =
    "Removing security-review requires an authenticated operator or policy owner.";
const REVIEW_OWNER: &str =
    "Removing security-review requires the operator or authorized policy owner.";

fn recorded_label_cases() -> [Case; 8] {
    [
        label_case!(
            "tasks_mcp_add_label_ok",
            "9cb939f0-d535-571a-8d3d-8c7bb7d1c1f9"
        ),
        label_case!(
            "tasks_mcp_add_label_not_live_session",
            "27230884-6810-5c71-b889-66228009e259"
        ),
        label_case!(
            "tasks_mcp_remove_label_ok",
            "b8801b58-2336-5172-9431-34b2e2627cc4"
        ),
        Case {
            name: "tasks_mcp_remove_label_not_found",
            project: "da99d0dd-1a9b-55f1-829b-4bf8bd3963f4",
            json: label_json!("tasks_mcp_remove_label_not_found"),
            sql: "",
        },
        label_case!(
            "tasks_mcp_authority_label_non_holder_label_remove",
            "7e471341-51b7-57c6-89de-bafe622fa00d"
        ),
        label_case!(
            "tasks_mcp_authority_label_remover_label_remove",
            "e591d9a3-baa4-56ed-b763-f53fbb701006"
        ),
        label_case!(
            "tasks_mcp_authority_protected_label_remove",
            "bc6c930a-3151-5d8c-b0db-4f12c92d031a"
        ),
        label_case!(
            "tasks_mcp_authority_team_seat_label_add_other",
            "123d7354-e4ac-5b17-9aa7-ba88c1fc8a15"
        ),
    ]
}

/// Call `tool` on the tasks server and answer as the REST transport does. An error the registry
/// raises, an unknown tool included, answers `{"raised": <its text>}` so an assertion reports it.
async fn rest_call(
    registry: &ToolRegistry,
    tool: &str,
    context: ToolContext,
    arguments: Value,
) -> Value {
    match registry.call(TASKS, tool, context, arguments).await {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

/// Every stored task as (id, labels, updated_at), by id.
async fn stored_labels(client: &Client) -> Result<Vec<(String, Option<Value>, String)>> {
    Ok(client
        .query(
            "SELECT id::text, labels, updated_at::text FROM tasks ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

async fn task_labels(client: &Client, task: &str) -> Result<Option<Value>> {
    Ok(client
        .query_one(
            "SELECT labels FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

/// `before`'s (id, labels) with the recording's `tasks` label changes applied.
fn with_recorded_labels(
    before: &[(String, Option<Value>, String)],
    recording: &Value,
) -> Vec<(String, Option<Value>)> {
    let mut expected: Vec<(String, Option<Value>)> = before
        .iter()
        .map(|(id, labels, _)| (id.clone(), labels.clone()))
        .collect();
    let changed = recording["db_delta"][0]["recorded"]["changed"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for change in changed {
        assert_eq!(
            change["column"], "labels",
            "only label changes are recorded"
        );
        let id = change["key"]["id"].as_str().expect("changed id");
        let row = expected
            .iter_mut()
            .find(|(known, _)| known == id)
            .expect("the changed task is seeded");
        row.1 = Some(change["after"].clone());
    }
    expected
}

fn sessionless() -> ToolContext {
    ToolContext {
        project_id: Some(LINK_PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        ..Default::default()
    }
}

fn written(task: &str) -> Value {
    json!({"success": true, "result": {"task_id": task}})
}

fn refused(error: &str) -> Value {
    json!({"error": error, "success": false})
}

fn session_required(action: &str, owner: &str) -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": format!(
            "Cannot {action}: task #1 is claimed by session '{owner}' and no session context is available."
        ),
        "error_code": "SESSION_REQUIRED",
        "claimed_by": owner,
    })
}

/// The guarded-links fixture with `labels` on its claimed `#1` and on the unclaimed
/// [`LABEL_TASK`] (`#3`), the synthetic definitions, a spawned, a plain and a headless session
/// of that project, and a seat of [`LABEL_OTHER_PROJECT`] that may remove security-review.
async fn seed_labels(client: &Client, labels: &Value) -> Result<()> {
    seed_guarded_links(client).await?;
    insert_definitions(client, LINK_PROJECT).await?;
    client
        .execute(
            "UPDATE tasks SET labels = $2 WHERE id = $1::text::uuid",
            &[&LINK_TASK, labels],
        )
        .await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, labels)
             VALUES ($1::text::uuid, $2::text::uuid, 'label fixture', 3, $3)",
            &[&LABEL_TASK, &LINK_PROJECT, labels],
        )
        .await?;
    insert_session(
        client,
        (LABEL_SPAWNED, "labels/spawned", LINK_PROJECT, 3),
        "synthetic-plain",
        true,
    )
    .await?;
    insert_session(
        client,
        (LABEL_PLAIN, "labels/plain", LINK_PROJECT, 4),
        "synthetic-plain",
        false,
    )
    .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                   seq_num, session_type)
             VALUES ($1::text::uuid, 'labels/headless', $2::text::uuid, 'codex',
                     $3::text::uuid, 'active', 5, 'headless')",
            &[&LABEL_HEADLESS, &MACHINE, &LINK_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'labels elsewhere')",
            &[&LABEL_OTHER_PROJECT],
        )
        .await?;
    insert_definitions(client, LABEL_OTHER_PROJECT).await?;
    insert_session(
        client,
        (
            LABEL_REMOVER_ELSEWHERE,
            "labels/remover",
            LABEL_OTHER_PROJECT,
            1,
        ),
        LABEL_REMOVER.0,
        false,
    )
    .await?;
    Ok(())
}

#[test]
fn label_descriptors_match_python_listing() -> Result<()> {
    let registry = update_registry("postgresql://test@127.0.0.1:1/test", &Vacated::new(true))?;
    for (tool, json) in [
        ("add_label", label_json!("tasks_mcp_schema_add_label")),
        ("remove_label", label_json!("tasks_mcp_schema_remove_label")),
    ] {
        let schema = structured(json)["tool"].clone();
        let listed = recorded_listing(TASKS)
            .into_iter()
            .find(|entry| entry["name"] == tool)
            .expect("the tool in the recorded listing");
        let registered = registry.tool(TASKS, tool);
        assert!(
            registered.is_some(),
            "{tool} is not in the update candidate"
        );
        let Some(registered) = registered else {
            continue;
        };
        assert_eq!(registered.description(), schema["description"], "{tool}");
        assert_eq!(registered.input_schema(), &schema["inputSchema"], "{tool}");
        assert_eq!(
            registered.brief().map(Value::from),
            Some(listed["brief"].clone()),
            "{tool}"
        );
        assert!(!registered.read_only(), "{tool}");
    }
    Ok(())
}

/// Python's recorded label calls: additions and removals, the spawned live-session refusal, a
/// missing task, security-review removal refused to a plain seat and admitted to a granted one,
/// a protected label removed with no policy check, and a claimed task refused to a team seat
/// (Python on 0.9.0 has no team-label exemption; coordinator 2aa62cf5).
#[test]
fn label_tools_replay_pythons_recorded_calls() -> Result<()> {
    for case in recorded_label_cases() {
        with_database_url(async |url, client| {
            let (context, _checkout) = seed_recorded(&client, &case, None).await?;
            let recording = parsed(case.json);
            let before = stored_labels(&client).await?;
            let registry = update_registry(&url, &Vacated::new(true))?;
            let invocation = &recording["invocation"];
            let answer = rest_call(
                &registry,
                invocation["tool"].as_str().expect("recorded tool"),
                context,
                invocation["arguments"].clone(),
            )
            .await;
            assert_eq!(answer, recording["response"], "{}", case.name);
            assert_eq!(
                answer.to_string(),
                recording["response"].to_string(),
                "{}",
                case.name
            );
            let after: Vec<(String, Option<Value>)> = stored_labels(&client)
                .await?
                .into_iter()
                .map(|(id, labels, _)| (id, labels))
                .collect();
            assert_eq!(
                after,
                with_recorded_labels(&before, &recording),
                "{}",
                case.name
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A repeated addition and the removal of an absent label answer success and change nothing,
/// `updated_at` included (`_lifecycle.py:235-269`); a new label is appended after the others.
/// Unresolvable references answer the resolver's text.
#[test]
fn label_tools_write_once_and_answer_missing_tasks() -> Result<()> {
    with_database_url(async |url, client| {
        seed_labels(&client, &json!(["synthetic-label"])).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let caller = || session_context(LINK_CALLER, LINK_PROJECT);
        let before = stored_labels(&client).await?;
        for (tool, label) in [
            ("add_label", "synthetic-label"),
            ("remove_label", "synthetic-absent"),
        ] {
            assert_eq!(
                rest_call(
                    &registry,
                    tool,
                    caller(),
                    json!({"task_id": "#3", "label": label})
                )
                .await,
                written(LABEL_TASK),
                "{tool}"
            );
        }
        assert_eq!(
            stored_labels(&client).await?,
            before,
            "a repeated addition or an absent removal wrote"
        );
        assert_eq!(
            rest_call(
                &registry,
                "add_label",
                caller(),
                json!({"task_id": "#3", "label": "synthetic-second"})
            )
            .await,
            written(LABEL_TASK)
        );
        assert_eq!(
            task_labels(&client, LABEL_TASK).await?,
            Some(json!(["synthetic-label", "synthetic-second"]))
        );
        let before = stored_labels(&client).await?;
        for tool in ["add_label", "remove_label"] {
            for (task_id, error) in [
                ("#99", "Task #99 not found in project".to_owned()),
                (
                    LABEL_MISSING_TASK,
                    format!("Task {LABEL_MISSING_TASK} not found"),
                ),
            ] {
                assert_eq!(
                    rest_call(
                        &registry,
                        tool,
                        caller(),
                        json!({"task_id": task_id, "label": "synthetic-label"})
                    )
                    .await,
                    refused(&error),
                    "{tool} {task_id}"
                );
            }
        }
        assert_eq!(stored_labels(&client).await?, before);
        Ok(())
    })
}

/// Another session's claim refuses every label write, `update_task` labels included, with
/// Python's claim envelopes (`_authorization.py:87-136`); the claim's owner writes.
#[test]
fn label_writes_need_claim_authority_over_a_claimed_task() -> Result<()> {
    with_database_url(async |url, client| {
        seed_labels(&client, &json!(["synthetic-label"])).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let caller = || session_context(LINK_CALLER, LINK_PROJECT);
        let before = stored_labels(&client).await?;
        for (tool, label) in [
            ("add_label", "synthetic-added"),
            ("remove_label", "synthetic-label"),
        ] {
            let arguments = json!({"task_id": "#1", "label": label});
            assert_eq!(
                rest_call(&registry, tool, caller(), arguments.clone()).await,
                claim_conflict(tool, "#1", LINK_OWNER),
                "{tool}"
            );
            assert_eq!(
                rest_call(&registry, tool, sessionless(), arguments).await,
                session_required(tool, LINK_OWNER),
                "{tool}"
            );
        }
        let update = json!({"task_id": "#1", "title": "Unused", "labels": []});
        assert_eq!(
            rest_call(&registry, "update_task", caller(), update.clone()).await,
            claim_conflict("update_task labels", "#1", LINK_OWNER)
        );
        assert_eq!(
            rest_call(&registry, "update_task", sessionless(), update).await,
            session_required("update_task labels", LINK_OWNER)
        );
        assert_eq!(stored_labels(&client).await?, before);
        assert_eq!(
            rest_call(
                &registry,
                "add_label",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": "#1", "label": "synthetic-added"})
            )
            .await,
            written(LINK_TASK)
        );
        assert_eq!(
            rest_call(
                &registry,
                "update_task",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": "#1", "labels": ["synthetic-replaced"]})
            )
            .await,
            json!({"success": true, "result": {}})
        );
        assert_eq!(
            task_labels(&client, LINK_TASK).await?,
            Some(json!(["synthetic-replaced"]))
        );
        Ok(())
    })
}

/// A label change waits for its caller's session row before it holds the caller's variables. An
/// edit record locks the two in that order, so the opposite order could deadlock with it. The
/// caller is admitted by a claim grant, whose read holds the variables until commit.
#[test]
fn label_changes_wait_for_the_session_before_holding_its_variables() -> Result<()> {
    // Without a database this row fails; the shared helper would skip it.
    database_url_for_tests()?;
    with_database_url(async |url, mut client| {
        seed_labels(&client, &json!([])).await?;
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-claim-manager', $2, true)",
                &[
                    &LINK_PROJECT,
                    &json!({
                        "prompts": {"agent": "Synthetic."},
                        "capabilities": ["manage_task_claims"],
                        "workflows": {"rule_selectors": {}},
                    }),
                ],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[
                    &LINK_CALLER,
                    &json!({"_agent_type": "synthetic-claim-manager"}),
                ],
            )
            .await?;
        let registry = update_registry(&url, &Vacated::new(true))?;

        let gate = client.transaction().await?;
        gate.query_one(
            "SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE",
            &[&LINK_CALLER],
        )
        .await?;
        let probe = async {
            let waited = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let waiting: bool = gate
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                                AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await?
                        .get(0);
                    if waiting {
                        return Ok::<_, tokio_postgres::Error>(());
                    }
                    // test-quality: allow SLEEP_IN_TEST -- bounded poll for the label change to wait on the held session row
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            // SKIP LOCKED answers no row when the waiting change already holds it.
            let variables = gate
                .query_opt(
                    "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid
                     FOR UPDATE SKIP LOCKED",
                    &[&LINK_CALLER],
                )
                .await;
            gate.rollback().await?;
            waited.context("the label change must wait on the held session row")??;
            Ok::<_, anyhow::Error>(variables?.is_some())
        };
        let (variables_free, changed) = tokio::join!(
            probe,
            rest_call(
                &registry,
                "add_label",
                session_context(LINK_CALLER, LINK_PROJECT),
                json!({"task_id": "#1", "label": LIVE})
            ),
        );
        let variables_free = variables_free?;
        assert_eq!(changed, written(LINK_TASK));
        assert_eq!(task_labels(&client, LINK_TASK).await?, Some(json!([LIVE])));
        assert!(
            variables_free,
            "the label change held its caller's variables while it waited for the session row"
        );
        Ok(())
    })
}

/// Adding or removing the live-session label needs a session context that resolves to an
/// unspawned terminal session (`_live_session_label.py:47-76`); such a session changes it with
/// no instruction-loaded gate (ruling c09988f7). `update_task` checks its caller's session for
/// the mutation policy first.
#[test]
fn live_session_label_changes_need_an_unspawned_terminal_session() -> Result<()> {
    with_database_url(async |url, client| {
        seed_labels(&client, &json!([])).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let before = stored_labels(&client).await?;
        let refusals = [
            (
                sessionless(),
                "Changing the live-session label requires an active session context.",
                "Changing the live-session label requires an active session context.",
            ),
            (
                session_context(LABEL_UNKNOWN_SESSION, LINK_PROJECT),
                "Changing the live-session label requires a resolvable session.",
                "Task mutation requires an active session.",
            ),
            (
                session_context(LABEL_HEADLESS, LINK_PROJECT),
                "Changing the live-session label requires an interactive terminal session.",
                "Changing the live-session label requires an interactive terminal session.",
            ),
            (
                session_context(LABEL_SPAWNED, LINK_PROJECT),
                "Spawned and automated sessions cannot change the live-session label.",
                "Spawned and automated sessions cannot change the live-session label.",
            ),
        ];
        for (context, label_error, update_error) in refusals {
            assert_eq!(
                rest_call(
                    &registry,
                    "add_label",
                    context.clone(),
                    json!({"task_id": "#3", "label": LIVE})
                )
                .await,
                refused(label_error),
                "{context:?}"
            );
            assert_eq!(
                rest_call(
                    &registry,
                    "update_task",
                    context,
                    json!({"task_id": "#3", "labels": [LIVE]})
                )
                .await,
                refused(update_error),
                "{label_error}"
            );
        }
        assert_eq!(stored_labels(&client).await?, before);

        let terminal = || session_context(LINK_CALLER, LINK_PROJECT);
        let add = json!({"task_id": "#3", "label": LIVE});
        assert_eq!(
            rest_call(&registry, "add_label", terminal(), add).await,
            written(LABEL_TASK)
        );
        assert_eq!(task_labels(&client, LABEL_TASK).await?, Some(json!([LIVE])));
        let remove = json!({"task_id": "#3", "label": LIVE});
        assert_eq!(
            rest_call(
                &registry,
                "remove_label",
                session_context(LABEL_SPAWNED, LINK_PROJECT),
                remove.clone()
            )
            .await,
            refused("Spawned and automated sessions cannot change the live-session label.")
        );
        assert_eq!(
            rest_call(&registry, "remove_label", terminal(), remove).await,
            written(LABEL_TASK)
        );
        assert_eq!(task_labels(&client, LABEL_TASK).await?, Some(json!([])));
        assert_eq!(
            rest_call(
                &registry,
                "update_task",
                terminal(),
                json!({"task_id": "#3", "labels": [LIVE, "synthetic-label"]})
            )
            .await,
            json!({"success": true, "result": {}})
        );
        assert_eq!(
            task_labels(&client, LABEL_TASK).await?,
            Some(json!([LIVE, "synthetic-label"]))
        );
        Ok(())
    })
}

/// Dropping security-review is checked twice. The tool's rule refuses a sessionless call and a
/// session that is neither the operator nor granted `remove_security_review_label`
/// (`_live_session_label.py:34-46`); storage then refuses a granted seat of another project
/// (`_label_policy.py:58-73`), which `remove_label` raises and `update_task` would answer. Adding
/// labels beside it is not checked, and the operator's own terminal removes it.
#[test]
fn security_review_removal_needs_the_operator_or_a_granted_seat_of_the_project() -> Result<()> {
    with_database_url(async |url, client| {
        seed_labels(&client, &json!([REVIEW])).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let plain = || session_context(LABEL_PLAIN, LINK_PROJECT);
        let removal = json!({"task_id": "#3", "label": REVIEW});
        let cleared = json!({"task_id": "#3", "labels": []});
        let before = stored_labels(&client).await?;
        for (context, error) in [(sessionless(), REVIEW_SESSIONLESS), (plain(), REVIEW_OWNER)] {
            assert_eq!(
                rest_call(&registry, "remove_label", context.clone(), removal.clone()).await,
                refused(error),
                "{context:?}"
            );
            assert_eq!(
                rest_call(&registry, "update_task", context, cleared.clone()).await,
                refused(error),
                "{error}"
            );
        }
        let raised = registry
            .call(
                TASKS,
                "remove_label",
                session_context(LABEL_REMOVER_ELSEWHERE, LABEL_OTHER_PROJECT),
                json!({"task_id": LABEL_TASK, "label": REVIEW}),
            )
            .await;
        assert!(
            matches!(
                &raised,
                Err(ToolError::Failed { code, message })
                    if code == "EXECUTION_ERROR" && message == REVIEW_OWNER
            ),
            "{raised:?}"
        );
        assert_eq!(stored_labels(&client).await?, before);

        assert_eq!(
            rest_call(
                &registry,
                "add_label",
                plain(),
                json!({"task_id": "#3", "label": "synthetic-extra"})
            )
            .await,
            written(LABEL_TASK)
        );
        assert_eq!(
            rest_call(
                &registry,
                "update_task",
                plain(),
                json!({"task_id": "#3", "labels": [REVIEW, "synthetic-kept"]})
            )
            .await,
            json!({"success": true, "result": {}})
        );
        assert_eq!(
            rest_call(
                &registry,
                "remove_label",
                session_context(LINK_CALLER, LINK_PROJECT),
                removal
            )
            .await,
            written(LABEL_TASK)
        );
        assert_eq!(
            task_labels(&client, LABEL_TASK).await?,
            Some(json!(["synthetic-kept"]))
        );
        Ok(())
    })
}

/// Python raises when it cannot read the session's role or the definition it names. Native
/// raises one fixed text for both, never the storage error's, and writes nothing.
#[test]
fn a_label_change_raises_a_fixed_text_when_the_definition_cannot_be_read() -> Result<()> {
    // Without a database this row fails; the shared helper would skip it.
    database_url_for_tests()?;
    for table in ["session_variables", "agent_definitions"] {
        with_database_url(async |url, client| {
            seed_labels(&client, &json!([REVIEW])).await?;
            client
                .batch_execute(&format!("ALTER TABLE {table} RENAME TO {table}_away"))
                .await?;
            let before = stored_labels(&client).await?;
            let registry = update_registry(&url, &Vacated::new(true))?;
            for (tool, request) in [
                ("remove_label", json!({"task_id": "#3", "label": REVIEW})),
                ("update_task", json!({"task_id": "#3", "labels": []})),
            ] {
                let caller = session_context(LABEL_PLAIN, LINK_PROJECT);
                let raised = registry.call(TASKS, tool, caller, request).await;
                assert!(
                    matches!(
                        &raised,
                        Err(ToolError::Failed { code, message })
                            if code == "EXECUTION_ERROR"
                                && message == "The caller's definition could not be read"
                    ),
                    "{table} {tool}: {raised:?}"
                );
            }
            assert_eq!(stored_labels(&client).await?, before);
            Ok(())
        })?;
    }
    Ok(())
}
