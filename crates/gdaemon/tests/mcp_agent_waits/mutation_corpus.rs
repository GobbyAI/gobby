use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
struct Case {
    name: String,
    tool: String,
    arguments: Value,
    caller: Option<String>,
    result: Value,
}

fn replay(tool: &str) -> anyhow::Result<()> {
    let cases: Vec<Case> = serde_json::from_str(include_str!("agent_mutation_recording.json"))?;
    let selected: Vec<_> = cases.into_iter().filter(|case| case.tool == tool).collect();
    assert!(!selected.is_empty(), "no Python cases for {tool}");
    fixture(async |pool, registry, _| {
        for case in selected {
            let session = case.caller.as_deref();
            let actual = call_in(
                &registry,
                session,
                &case.tool,
                case.arguments,
                session.map(|session| caller(session, PROJECT)),
            )
            .await;
            assert_eq!(actual, case.result, "{}", case.name);
            if case.name == "unregister_active" {
                let client = pool.get().await.expect("connect to fixture database");
                let row = client
                    .query_one(
                        "SELECT status, completed_at IS NOT NULL FROM agent_runs
                         WHERE id = $1::text::uuid",
                        &[&ACTIVE],
                    )
                    .await
                    .expect("read unregistered fixture run");
                assert_eq!(row.get::<_, &str>(0), "cancelled");
                assert!(row.get::<_, bool>(1), "unregister records completion");
            }
        }
    })
}

#[test]
fn stop_agent_matches_python() -> anyhow::Result<()> {
    replay("stop_agent")
}

#[test]
fn kill_agent_matches_python() -> anyhow::Result<()> {
    replay("kill_agent")
}

#[test]
fn end_agent_run_matches_python() -> anyhow::Result<()> {
    replay("end_agent_run")
}

#[test]
fn unregister_agent_matches_python() -> anyhow::Result<()> {
    replay("unregister_agent")
}

#[test]
fn cancel_stale_helpers_matches_python() -> anyhow::Result<()> {
    replay("cancel_stale_helpers")
}

#[test]
fn checkpoint_agent_worktree_matches_python() -> anyhow::Result<()> {
    replay("checkpoint_agent_worktree")
}
