//! The composed rule pass reads the hub's checkout rows through its driver store: a delivery's
//! project path carries the spelling the hub machine registered for its checkout.

use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use serde_json::{Value, json};

use super::{Frames, context, run, seams, seed_rule, session_variables, tool, unconfigured};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

#[test]
fn rule_pass_reads_the_hub_checkout_row_spelling() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&hub.project_dir)
        .status()?;
    ensure!(
        init.success(),
        "git init of the hub checkout failed: {init}"
    );
    // `git rev-parse --show-toplevel` never prints this spelling, so only the row yields it.
    let registered = format!("{}/./", hub.project_dir);
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &registered],
    )?;
    seed_rule(
        &hub,
        "fixture-policy-project-path",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": "fixture_project_path",
             "value": "{{ event.metadata.project_path }}"},
        ]}),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        unconfigured(),
        seams(&hub),
    );
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);

    let glob = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Glob delivery failed: {error:?}"))?;
    ensure!(glob.evaluated, "the composed pass evaluated the Glob call");
    assert_eq!(
        session_variables(&hub)?.get("fixture_project_path"),
        Some(&json!(registered)),
        "the driver store reads the hub machine's checkout row, so the project path is its spelling"
    );
    Ok(())
}
