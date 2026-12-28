//! Lane-level rows for the agent lane (C6 L3b wave A).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::BackgroundWaits;
use super::background_waits::PoolBackgroundWaits;
use crate::hook_handlers::agent::{AgentSessionAction, SubagentAdjustment};
use crate::hook_handlers::composer::agent_ports::subagent_count;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

const PROJECT: Uuid = Uuid::from_u128(0x3b01);
const MACHINE: Uuid = Uuid::from_u128(0x3b02);
const WAITER: Uuid = Uuid::from_u128(0x3b03);
const OTHER: Uuid = Uuid::from_u128(0x3b04);

const START: AgentSessionAction<'static> =
    AgentSessionAction::AdjustSubagents(SubagentAdjustment::Increment);
const STOP: AgentSessionAction<'static> =
    AgentSessionAction::AdjustSubagents(SubagentAdjustment::Decrement);

/// Applies each action in turn to the stored counter, as the variables update does.
fn counted(mut stored: Option<Value>, actions: &[AgentSessionAction<'_>]) -> (i64, bool) {
    let mut count = 0;
    for action in actions {
        count = subagent_count(stored.as_ref(), action);
        stored = Some(json!(count));
    }
    (count, count > 0)
}

#[test]
fn two_starts_then_a_stop_count_one_subagent() {
    assert_eq!(counted(None, &[START, START, STOP]), (1, true));
}

#[test]
fn a_stop_at_zero_stays_at_zero() {
    assert_eq!(counted(None, &[STOP]), (0, false));
}

#[test]
fn a_negative_stored_count_clamps_after_the_delta() {
    // Python: max(0, stored + delta) (state_manager.py adjust_counter_and_derive_boolean).
    assert_eq!(counted(Some(json!(-3)), &[START]), (0, false));
    assert_eq!(counted(Some(json!(-1)), &[START]), (0, false));
    assert_eq!(counted(Some(json!(-3)), &[STOP]), (0, false));
}

#[test]
fn a_non_integer_stored_count_reads_as_zero() {
    assert_eq!(counted(Some(json!(true)), &[START]), (1, true));
    assert_eq!(counted(Some(json!(2.0)), &[START]), (1, true));
    assert_eq!(counted(Some(json!("4")), &[START]), (1, true));
}

#[test]
fn a_reset_gives_zero() {
    assert_eq!(
        counted(Some(json!(5)), &[AgentSessionAction::ResetSubagents]),
        (0, false)
    );
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agent-lane-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

pub(super) async fn database() -> Result<(RunDatabase, Arc<Pool>)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = pool(database.url())?;
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
             ('00000000-0000-0000-0000-000000000001', 'agent-lane@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
             ('{MACHINE}', 'agent-lane', '00000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'agent-lane');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
             ('{WAITER}', 'waiter', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
             ('{OTHER}', 'other', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active');
         INSERT INTO coordination_waits
             (id, waiter_session_id, owner_session_id, condition_key, coordination_key,
              expires_at, outcome, completed_at)
         VALUES
             ('self_a', '{WAITER}', '{WAITER}', 'a', 'a', now() + interval '1 hour', 'waiting', NULL),
             ('self_b', '{WAITER}', '{WAITER}', 'b', 'b', now() + interval '1 hour', 'waiting', NULL),
             ('done', '{WAITER}', '{WAITER}', 'c', 'c', now() + interval '1 hour', 'released', now()),
             ('foreign', '{WAITER}', '{OTHER}', 'd', 'd', now() + interval '1 hour', 'waiting', NULL),
             ('other_waiter', '{OTHER}', '{OTHER}', 'e', 'e', now() + interval '1 hour', 'waiting', NULL);"
    ))
    .await?;
    Ok((database, pool))
}

#[tokio::test]
async fn the_next_turn_ends_only_the_sessions_own_background_waits() -> Result<()> {
    let (_database, pool) = database().await?;
    let waits = PoolBackgroundWaits::new(Arc::clone(&pool));
    let cleared = waits
        .clear(WakeBinding {
            session: WAITER,
            scope: HookMutationScope {
                machine_id: MACHINE,
                project_id: PROJECT,
            },
            source: "claude",
            external_id: "waiter",
        })
        .await
        .is_ok();
    assert!(cleared, "clearing background waits failed");
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT id, outcome, completed_at IS NOT NULL, delivered_at IS NOT NULL
             FROM coordination_waits ORDER BY id",
            &[],
        )
        .await?;
    let rows: Vec<(String, String, bool, bool)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    let row = |id: &str, outcome: &str, completed: bool, delivered: bool| {
        (id.to_owned(), outcome.to_owned(), completed, delivered)
    };
    assert_eq!(
        rows,
        vec![
            row("done", "released", true, false),
            row("foreign", "waiting", false, false),
            row("other_waiter", "waiting", false, false),
            row("self_a", "cancelled", true, true),
            row("self_b", "cancelled", true, true),
        ]
    );
    Ok(())
}
