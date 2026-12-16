use anyhow::{Context, Result};
use gobby_daemon::node_commands::round_trip_json;
use serde_json::Value;

#[test]
fn skills_wire_round_trips_correlated_commands_and_replies() -> Result<()> {
    let fixtures = include_str!("fixtures/node_commands/skills.jsonl");
    assert!(!fixtures.is_empty());
    for wire in fixtures.lines() {
        let frame: Value = serde_json::from_str(wire)?;
        let kind = frame["type"].as_str().context("fixture frame type")?;
        let encoded = round_trip_json(kind, wire).with_context(|| format!("decode {wire}"))?;
        assert_eq!(encoded, wire);
    }
    Ok(())
}
