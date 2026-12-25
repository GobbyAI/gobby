//! validate_plan_file outside Unix: the tool stays listed, and every call is refused with the fixed
//! `platform_unsupported` answer before any pool, checkout or index access. The pool is lazy and
//! the connector unreachable, so a call that reached either would fail differently.
#![cfg(not(unix))]

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_tasks::mcp::{HubConnector, compose, plan_file_candidate_fragments};
use serde_json::json;
use uuid::Uuid;

const OPS: &str = "gobby-tasks-ops";
const TOOL: &str = "validate_plan_file";
const UNREACHABLE: &str = "postgresql://unreachable-user@127.0.0.1:1/unreachable-db";
const MACHINE: &str = "7f000000-0000-4000-8000-000000000001";
const SESSION: &str = "7f000000-0000-4000-8000-0000000000a1";
const PROJECT: &str = "7f000000-0000-4000-8000-0000000000b1";

#[test]
fn listed_and_refused_before_any_read() -> Result<()> {
    let pool = Arc::new(Pool::build(
        UNREACHABLE,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-plan-file-platform-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let connect: HubConnector =
        Arc::new(|| postgres::Client::connect(UNREACHABLE, postgres::NoTls));
    let machine = Uuid::parse_str(MACHINE)?;
    let registry = ToolRegistry::new(compose(plan_file_candidate_fragments(
        pool,
        machine,
        connect,
        config_channel(ConfigEpoch::unpublished()).1,
    )))?;
    registry.tool(OPS, TOOL).context("plan file tool listed")?;
    let context = ToolContext {
        session_id: Some(SESSION.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.to_owned(),
            project_id: PROJECT.to_owned(),
            user_id: None,
        }),
        ..Default::default()
    };
    let answer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(registry.call(OPS, TOOL, context, json!({"plan_file": "x.md"})))
        .map_err(|error| anyhow::anyhow!("{TOOL}: {error}"))?;
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": "plan file validation requires a Unix checkout reader; the plan was not read",
            "error_type": "platform_unsupported",
        })
    );
    Ok(())
}
