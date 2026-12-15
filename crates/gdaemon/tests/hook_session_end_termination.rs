use std::sync::Arc;
use std::time::Duration;

use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::termination::{EndedRunAction, EndedRunOutcome, EndedSessionRun};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::hook_session_end::terminate_session_end;
use uuid::Uuid;

const DEPLOYMENT: &str = "session-end-binding";

struct NoCompletion;

impl CompletionDelivery for NoCompletion {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        panic!("a missing run must not deliver completion");
    }
}

#[test]
fn dormant_session_end_preserves_missing_run_outcome() -> anyhow::Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'synthetic')",
        &[&DEPLOYMENT],
    )?;
    let request = EndedSessionRun {
        run_id: Uuid::from_u128(401),
        session_id: Uuid::from_u128(301),
        action: EndedRunAction::Complete,
        result: None,
        tool_calls_count: 0,
        turns_used: 0,
        sandbox_violations: None,
        held_terminals: &[],
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-session-end-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1));
            Ok::<_, anyhow::Error>(
                terminate_session_end(&pool, &NoCompletion, Arc::new(|_| {}), &request).await,
            )
        });
    database.teardown()?;
    let outcome = outcome?;
    assert!(
        matches!(outcome, Ok(EndedRunOutcome::NotFound)),
        "expected Ok(NotFound), got {outcome:?}"
    );
    Ok(())
}
