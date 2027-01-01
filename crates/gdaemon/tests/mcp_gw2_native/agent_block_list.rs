//! An agent definition's block list holds for the session's first event, a gateway call.

use serde_json::json;

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, RECORDING_SERVER, RECORDING_TOOL,
    SEED_PROJECT_ID, seed_recording_server,
};
use crate::mcp_gw2_agent::call;

const DEFINITION: &str = "synthetic-blocked-seat";

#[test]
fn an_agents_first_gateway_call_to_a_blocked_tool_never_runs_it() {
    let mut ran = Vec::new();
    for native_mount in [false, true] {
        let selection: &[&str] = if native_mount {
            &[NATIVE_EXTERNAL_FIXTURE]
        } else {
            &[]
        };
        let harness = GatewayHarness::start_with_native_tools(
            HarnessOptions {
                configure: Some(Box::new(seed_recording_server)),
                native_mount,
                ..HarnessOptions::default()
            },
            selection,
        );
        let definition = json!({
            "name": DEFINITION,
            "prompts": {"agent": "Synthetic blocked seat."},
            "workflows": {"rule_selectors": {}},
            "blocked_mcp_tools": [format!("{RECORDING_SERVER}:{RECORDING_TOOL}")],
        });
        assert_eq!(
            harness.execute(
                "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
                 VALUES (gen_random_uuid(), $1, true, 'installed', '[]'::jsonb, $2)",
                &[&DEFINITION, &definition],
            ),
            1
        );
        // A spawn names the agent on the run. The recorded sessions name it in the variable only.
        for run_names_agent in [true, false] {
            let agent = harness.agent_session(SEED_PROJECT_ID);
            if run_names_agent {
                harness.execute(
                    "UPDATE agent_runs SET agent_name = $1 WHERE id = $2::text::uuid",
                    &[&DEFINITION, &agent.run_id],
                );
            }
            harness.execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, $2)
                 ON CONFLICT (session_id) DO UPDATE
                 SET variables = session_variables.variables || EXCLUDED.variables",
                &[&agent.session_id, &json!({"_agent_type": DEFINITION})],
            );
            let handled = harness.recorded_calls().len();
            let (status, answer) = call(&harness, &agent, "blocked-first-call", "blocked");
            let handled = harness.recorded_calls().len() - handled;
            let stored = harness.stored_variable(&agent.session_id, "_agent_blocked_mcp_tools");
            let case = format!("native_mount={native_mount} run_names_agent={run_names_agent}");
            println!(
                "block list: {case} handled={handled} status={status} stored={stored:?} {answer}"
            );
            let refused = answer["success"] == false
                && answer["error"].as_str().is_some_and(|error| {
                    error.contains(&format!("[agent-enforcement:{DEFINITION}]"))
                });
            if handled != 0 || !refused {
                ran.push(case);
            }
        }
        harness.teardown();
    }
    assert!(ran.is_empty(), "the block list did not refuse: {ran:?}");
}
