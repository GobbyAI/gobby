//! `literal_shell_workdir` rows recorded from live Python
//! (`tests/fixtures/literal_shell_workdir/record_cases.py`, oracle
//! `src/gobby/hooks/shell_execution.py` `literal_shell_workdir`): the proving form and each early
//! return that leaves a command's directory unproven.

use gobby_workflows::normalize::literal_shell_workdir;
use serde_json::Value;

fn command(row: &Value) -> String {
    match row.get("repeat") {
        None => row["command"].as_str().expect("command").to_owned(),
        Some(repeat) => {
            let count = repeat["count"].as_u64().expect("repeat count");
            let fragment = repeat["fragment"].as_str().expect("repeat fragment");
            let prefix = repeat["prefix"].as_str().expect("repeat prefix");
            prefix.to_owned() + &fragment.repeat(usize::try_from(count).expect("count range"))
        }
    }
}

#[test]
fn literal_shell_workdir_matches_python() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/literal_shell_workdir/cases.json"))
            .expect("recorded rows");
    let rows = fixture["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 25, "recorded rows");
    let mut mismatches = Vec::new();
    for row in rows {
        let expected = row["expect"].as_str().map(str::to_owned);
        if literal_shell_workdir(&command(row)) != expected {
            mismatches.push(row["id"].as_str().expect("row id").to_owned());
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
