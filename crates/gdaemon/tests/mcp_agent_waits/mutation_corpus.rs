#![cfg(any(target_os = "linux", target_os = "macos"))]

use super::*;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::route_family::BoxFut;
use gobby_daemon::UnregisterServices;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::mcp::routing::{Backend, BackendTable};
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
    let completions = Arc::new(RecordingCompletion::default());
    let recorded = Arc::clone(&completions);
    fixture_with(
        move |_, services| {
            let (stop, _) = StopControl::new();
            services.insert(UnregisterServices {
                sessions: Arc::new(|_| {}),
                stop,
                delivery: completions,
                credentials: None,
                machine: MACHINE.parse().expect("fixture machine ID"),
                occupancy: None,
                worker: None,
            });
        },
        async move |pool, registry, _| {
            let routing = BackendTable::compiled_default(&registry);
            for case in selected {
                assert_eq!(routing.backend("gobby-agents", &case.tool), Backend::Proxy);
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
                    let expected = ACTIVE.parse().expect("fixture run ID");
                    assert!(recorded.0.lock().unwrap().contains(&expected));
                }
            }
        },
    )
}

#[derive(Default)]
struct RecordingCompletion(std::sync::Mutex<Vec<uuid::Uuid>>);

impl CompletionDelivery for RecordingCompletion {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        let CompletionHandoff::Existing { run_id, .. } = handoff else {
            panic!("unregister hands off the existing ending");
        };
        self.0.lock().unwrap().push(run_id);
        Box::pin(async { Ok(()) })
    }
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
