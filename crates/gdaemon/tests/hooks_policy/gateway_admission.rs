//! HOOK-3 C2: one admission FIFO per CLI session across the hook door and the gateway. A
//! gateway policy pass takes the session's slot for the pass only: it waits behind the
//! session's in-flight hook, never behind another session's, and fails closed as unavailable
//! when its deadline passes in the queue.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_daemon::front_door::hook_runtime::policy::{RulePasses, rule_pass};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyError};
use serde_json::Map;
use tokio::time::Instant;

use super::gateway_activation::{armed_hub, session_bearer, variables};
use super::seams;
use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// A session with no hook in flight.
const OTHER_SESSION: &str = "4a000000-0000-4000-8000-0000000000c2";
/// How long a pass may run before the test calls it held in the queue.
const HELD: Duration = Duration::from_millis(300);
/// The bound on a pass that is free to run.
const WAIT: Duration = Duration::from_secs(10);

fn passes() -> Result<(Hub, RulePasses)> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    Ok((hub, passes))
}

fn call() -> CanonicalCall {
    CanonicalCall {
        server: "fixture-server".to_owned(),
        tool: "fixture-tool".to_owned(),
        arguments: Map::new(),
    }
}

/// A gateway pass for the session waits while the session's hook holds the slot, a pass for
/// another session runs meanwhile, and the waiting pass runs once the hook lets go.
#[test]
fn a_gateway_pass_waits_behind_its_sessions_hook() -> Result<()> {
    let (_hub, passes) = passes()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let hook = passes
            .admission
            .acquire(SESSION, WAIT, Instant::now() + WAIT)
            .await
            .context("the hook takes its session's free slot")?;
        let own = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        let other = CallContext::new(OTHER_SESSION, Some(PROJECT.to_owned()));
        let call = call();

        let mut queued = Box::pin(passes.gateway.before(&own, &call));
        ensure!(
            tokio::time::timeout(HELD, &mut queued).await.is_err(),
            "the session's gateway pass waits behind its in-flight hook"
        );
        ensure!(
            tokio::time::timeout(WAIT, passes.gateway.before(&other, &call))
                .await
                .is_ok(),
            "another session's gateway pass runs while the hook holds its own slot"
        );
        drop(hook);
        ensure!(
            matches!(tokio::time::timeout(WAIT, queued).await, Ok(Ok(_))),
            "the waiting pass runs and answers once the hook lets go"
        );
        Ok(())
    })
}

/// A gateway pass still queued at its policy deadline refuses as unavailable, the fail-closed
/// answer of an unanswered preflight, and leaves the slot to its holder.
#[test]
fn a_queued_gateway_pass_fails_closed_at_its_deadline() -> Result<()> {
    let hub = armed_hub(HUB)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let _hook = passes
            .admission
            .acquire(SESSION, WAIT, Instant::now() + WAIT)
            .await
            .context("the hook takes its session's free slot")?;
        let own = CallContext::new(SESSION, Some(PROJECT.to_owned()))
            .with_authority(session_bearer(&hub, HUB).await?);
        let _ = own.policy_not_after.set(Instant::now() + HELD);
        let answer = tokio::time::timeout(WAIT, passes.gateway.before(&own, &call()))
            .await
            .context("the queued pass answers by its deadline")?;
        ensure!(
            matches!(answer, Err(PolicyError::Unavailable)),
            "a pass still queued at its deadline refuses as unavailable, got {answer:?}"
        );
        let taken = passes
            .admission
            .acquire(SESSION, WAIT, Instant::now() + HELD)
            .await;
        ensure!(taken.is_none(), "the hook still holds its slot");
        Ok::<(), anyhow::Error>(())
    })?;
    ensure!(
        variables(&hub)?.get("open_tool_errors").is_none(),
        "a verified caller still queued at the deadline records no evaluation failure"
    );
    Ok(())
}
