//! The composer ledger's consumers over the genuine serve start: no test seeds the route latch.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{
    BOOT_WAIT, FixtureRoot, boot_with, client, fixture_path, memory_fixture_epoch,
    persist_fixture_epoch, ready_database, seed,
};

/// What the consumers find when serve starts with `route` for the terminal family.
fn owners_after_start(route: Option<&str>) -> Result<Value> {
    let run = ready_database().context("composer owners need the isolated test hub")?;
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let root = FixtureRoot::new(run.url());
    if let Some(route) = route {
        let path = root.bootstrap_path();
        let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        bootstrap["front_door"]["routes"]["terminal_ws"] = route.into();
        std::fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    }
    persist_fixture_epoch(&mut database, &root, &memory_fixture_epoch())?;
    let mut served = boot_with(&root, "composer-owners", &fixture_path(), |command| {
        command.arg("--composer-owners");
    });
    let report = root.path().join("composer-owners");
    let deadline = Instant::now() + BOOT_WAIT;
    while !report.exists() {
        anyhow::ensure!(
            served.exited().is_none() && Instant::now() < deadline,
            "serve reported no composer owners for {route:?}:\n{}",
            served.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(serde_json::from_slice(&std::fs::read(report)?)?)
}

/// FAIL at RED: serve keeps its latch to itself, so both consumers stay off.
#[test]
fn a_native_terminal_start_turns_both_composer_owners_on() -> Result<()> {
    assert_eq!(
        owners_after_start(Some("native"))?,
        json!({
            "latch": "owner",
            "linker_settles": true,
            "handoff_owner": true,
            "terminal_route_slot": true,
        })
    );
    Ok(())
}

/// Passes before and after: a latch that names no owner changes nothing.
#[test]
fn a_start_without_terminal_ownership_leaves_both_composer_owners_off() -> Result<()> {
    for route in [None, Some("proxy"), Some("compare")] {
        let owners = owners_after_start(route)?;
        assert_ne!(owners["latch"], "owner", "{route:?}");
        assert_eq!(owners["linker_settles"], false, "{route:?}");
        assert_eq!(owners["handoff_owner"], false, "{route:?}");
        assert_eq!(owners["terminal_route_slot"], true, "{route:?}");
    }
    Ok(())
}
