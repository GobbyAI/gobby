#![cfg(any(target_os = "linux", target_os = "macos"))]

use super::*;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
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

fn replay(tool: &str) -> anyhow::Result<usize> {
    let cases: Vec<Case> = serde_json::from_str(include_str!("agent_mutation_recording.json"))?;
    let selected: Vec<_> = cases.into_iter().filter(|case| case.tool == tool).collect();
    let case_count = selected.len();
    let needs_write_fence = tool == "unregister_agent";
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
            if needs_write_fence {
                let deployment = "agent-mutation-replay";
                pool.get()
                    .await
                    .expect("connect to fixture database")
                    .execute(
                        "INSERT INTO deployment_runtime
                         (deployment_token, fencing_epoch, grant_signing_secret)
                         VALUES ($1, 1, 'synthetic')",
                        &[&deployment],
                    )
                    .await
                    .expect("seed fixture write fence");
                pool.rebind_fence(WriteFence::new(deployment, 1));
            }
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
    )?;
    Ok(case_count)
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
    assert_eq!(replay("stop_agent")?, 2);
    Ok(())
}

#[test]
fn kill_agent_matches_python() -> anyhow::Result<()> {
    assert_eq!(replay("kill_agent")?, 2);
    Ok(())
}

#[test]
fn end_agent_run_matches_python() -> anyhow::Result<()> {
    assert_eq!(replay("end_agent_run")?, 1);
    Ok(())
}

#[test]
fn unregister_agent_matches_python() -> anyhow::Result<()> {
    assert_eq!(replay("unregister_agent")?, 3);
    Ok(())
}

#[test]
fn cancel_stale_helpers_matches_python() -> anyhow::Result<()> {
    assert_eq!(replay("cancel_stale_helpers")?, 1);
    Ok(())
}

#[test]
fn checkpoint_agent_worktree_matches_python() -> anyhow::Result<()> {
    assert_eq!(replay("checkpoint_agent_worktree")?, 4);
    Ok(())
}

#[test]
fn checkpoint_refuses_a_queued_run_before_publication() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        pool.get()
            .await
            .expect("connect to fixture database")
            .execute(
                "UPDATE agent_runs SET status = 'queued' WHERE id = $1::text::uuid",
                &[&ACTIVE],
            )
            .await
            .expect("queue the fixture run before it starts");
        let answer = call(
            &registry,
            "checkpoint_agent_worktree",
            json!({"run_id": ACTIVE}),
        )
        .await;
        assert_eq!(answer["error_code"], "run_active");
        assert_eq!(answer["success"], false);
    })
}
