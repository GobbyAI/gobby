//! An agent definition's block list holds for the session's first event, a gateway call.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    AgentSession, GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, RECORDING_SERVER,
    RECORDING_TOOL, SEED_PROJECT_ID, seed_recording_server,
};
use crate::mcp_gw2_agent::{call, poll_fixture};
use crate::mcp_gw2_replay::print_daemon_log;

const DEFINITION: &str = "synthetic-blocked-seat";
/// How long the worker may take to be admitted after the front door is ready.
const ADMITTED: Duration = Duration::from_secs(240);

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
        // The front door answers before the worker is admitted. Such a call may be refused for
        // any reason, and it never runs the tool.
        let early = blocked_agent(&harness, true);
        let case = format!("native_mount={native_mount} before admission");
        let (handled, _) = first_call(&harness, &early, &case);
        if handled != 0 {
            ran.push(case);
        }
        poll_fixture(Instant::now() + ADMITTED, || {
            let (_, health) = harness.get("/api/health");
            (health["gdaemon"]["admission"]["state"] == "open").then_some(())
        })
        .expect("the worker is admitted");
        let mut sessions = vec![early.session_id];
        // Every spawn names the agent on its run. A resume of a run stored without a name keeps
        // it nameless, and Python then takes the agent from `_agent_type`.
        for run_names_agent in [true, false] {
            let agent = blocked_agent(&harness, run_names_agent);
            let case = format!("native_mount={native_mount} run_names_agent={run_names_agent}");
            let (handled, answer) = first_call(&harness, &agent, &case);
            let refused = answer["success"] == false
                && answer["error"].as_str().is_some_and(|error| {
                    error.contains(&format!("[agent-enforcement:{DEFINITION}]"))
                });
            if handled != 0 || !refused {
                ran.push(case);
            }
            sessions.push(agent.session_id);
        }
        print_daemon_log(&harness.gobby_home(), &sessions);
        harness.teardown();
    }
    assert!(ran.is_empty(), "the block list did not refuse: {ran:?}");
}

/// A spawned agent of the blocked definition, before its first event.
fn blocked_agent(harness: &GatewayHarness, run_names_agent: bool) -> AgentSession {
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
    agent
}

/// Calls the blocked tool as `agent`'s first event. Answers how often the tool ran, and the reply.
fn first_call(harness: &GatewayHarness, agent: &AgentSession, case: &str) -> (usize, Value) {
    let handled = harness.recorded_calls().len();
    let started = Instant::now();
    let (status, answer) = call(harness, agent, "blocked-first-call", "blocked");
    let elapsed = started.elapsed().as_millis();
    let handled = harness.recorded_calls().len() - handled;
    let stored = harness.stored_variable(&agent.session_id, "_agent_blocked_mcp_tools");
    println!(
        "block list: {case} session={} handled={handled} status={status} elapsed_ms={elapsed} \
         stored={stored:?} {answer}",
        agent.session_id
    );
    (handled, answer)
}
