//! A Native write after a `/clear`: the pane keeps its run's token, which names the replaced
//! session, and the tool compares its caller with the call's session itself.

use super::*;

const UPDATE_TASK: &str = "update_task";
const SEEDED_TITLE: &str = "Synthetic native task";

fn writer_harness() -> GatewayHarness {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[&format!("{TASKS}:{UPDATE_TASK}")],
    );
    seed_tasks(&harness);
    harness.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-task-writer', $2::text::jsonb, true)",
        &[
            &SEED_PROJECT_ID,
            &json!({"capabilities": [], "surfaces": [], "workflows": {"rule_selectors": {}}})
                .to_string(),
        ],
    );
    harness
}

/// Makes `session` one whose definition is active, as a task write requires: the run that owns
/// it and its stored agent type name the same definition.
fn let_write(harness: &GatewayHarness, session: &str) {
    const DEFINITION: &str = "fixture-task-writer";
    let named = harness.execute(
        "UPDATE agent_runs SET agent_name = $1 WHERE child_session_id = $2::text::uuid",
        &[&DEFINITION, &session],
    );
    assert_eq!(named, 1, "one run owns the session");
    harness.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)
         ON CONFLICT (session_id) DO UPDATE
         SET variables = session_variables.variables || EXCLUDED.variables",
        &[&session, &json!({"_agent_type": DEFINITION}).to_string()],
    );
}

fn update(
    harness: &GatewayHarness,
    headers: &[(&'static str, String)],
    title: &str,
) -> (u16, Value) {
    post(
        harness,
        CALL_PATH,
        headers,
        &json!({
            "server_name": TASKS,
            "tool_name": UPDATE_TASK,
            "arguments": {"task_id": TASK, "title": title},
        }),
    )
}

fn title(harness: &GatewayHarness) -> String {
    harness.query(
        "SELECT title FROM tasks WHERE id = $1::text::uuid",
        &[&TASK],
    )[0]
    .get(0)
}

/// The session of every Native update, in order. Python ran none.
fn updates(harness: &GatewayHarness) -> Vec<Option<String>> {
    assert!(
        !harness.backend_log().iter().any(|record| {
            record["event"] == "internal_call" && record["tool_name"] == UPDATE_TASK
        }),
        "Python ran an update"
    );
    harness
        .query(
            "SELECT session_id::text FROM metrics_events
             WHERE event_type = 'tool_call' AND server_name = $1 AND name = $2
             ORDER BY id",
            &[&TASKS, &UPDATE_TASK],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
fn a_cleared_panes_native_update_is_its_successors() {
    let harness = writer_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let_write(&harness, &agent.session_id);

    let answer = update(&harness, &agent.headers(), "Before the clear");
    assert_eq!(
        (answer.0, &answer.1["success"]),
        (200, &json!(true)),
        "before the clear: {}",
        answer.1
    );
    assert_eq!(title(&harness), "Before the clear");

    let successor = harness.clear(&agent);
    let_write(&harness, &successor);
    let answer = update(&harness, &agent.headers(), "After the clear");
    assert_eq!(
        (answer.0, &answer.1["success"]),
        (200, &json!(true)),
        "after the clear: {}",
        answer.1
    );
    assert_eq!(title(&harness), "After the clear");
    assert_eq!(
        updates(&harness),
        [Some(agent.session_id.clone()), Some(successor)],
        "each update ran in the run's session of that time"
    );
    harness.teardown();
}

#[test]
fn a_native_update_for_a_session_the_run_does_not_own_changes_nothing() {
    let harness = writer_harness();
    let run_refusal = || (403, json!({"detail": "Invalid agent run identity"}));
    let refused = |headers: &[(&'static str, String)], case: &str, refusal: (u16, Value)| {
        assert_eq!(update(&harness, headers, case), refusal, "{case}");
        assert_eq!(title(&harness), SEEDED_TITLE, "{case}");
        assert_eq!(updates(&harness), Vec::<Option<String>>::new(), "{case}");
    };

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let other = harness.agent_session(SEED_PROJECT_ID);
    let_write(&harness, &other.session_id);
    refused(
        &with(agent.headers(), "x-gobby-session-id", &other.session_id),
        "an unrelated session",
        (
            401,
            json!({"error": "Request rejected", "code": "identity_mismatch"}),
        ),
    );

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let_write(&harness, &harness.clear(&agent));
    harness.execute(
        "UPDATE agent_runs SET status = 'completed' WHERE id = $1::text::uuid",
        &[&agent.run_id],
    );
    refused(
        &agent.headers(),
        "an ended run",
        (
            401,
            json!({"error": "Request rejected", "code": "run_inactive"}),
        ),
    );

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let successor = harness.clear(&agent);
    let_write(&harness, &successor);
    harness.execute(
        "UPDATE sessions SET project_id = $1::text::uuid WHERE id = $2::text::uuid",
        &[&OTHER_PROJECT, &successor],
    );
    refused(
        &agent.headers(),
        "a successor in another project",
        run_refusal(),
    );

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let_write(&harness, &clear_onto_another_machine(&harness, &agent));
    refused(
        &agent.headers(),
        "a successor on another machine",
        run_refusal(),
    );
    harness.teardown();
}
