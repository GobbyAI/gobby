use std::collections::BTreeSet;

use super::{RetirePlan, plan_retirement};

#[cfg(gcode_postgres_tests)]
#[path = "tests/serial_db.rs"]
mod serial_db;

fn hashes(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn referenced(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

/// A hash some selector or pin still names stays in the graph; the others are retired, and the
/// file node stays because a version survives.
#[test]
fn plan_keeps_referenced_hashes() {
    let plan = plan_retirement(
        &hashes(&["hash-old", "hash-selected", "hash-older"]),
        &referenced(&["hash-selected", "hash-not-in-graph"]),
    );

    assert_eq!(
        plan,
        RetirePlan {
            retired_hashes: hashes(&["hash-old", "hash-older"]),
            delete_file_node: false,
        },
        "only the unreferenced graph versions are retired, in graph order"
    );
}

/// When no graph version of the path is referenced, every version is retired and the bare file
/// node is deleted with them.
#[test]
fn plan_deletes_bare_file_node() {
    let plan = plan_retirement(
        &hashes(&["hash-old", "hash-older"]),
        &referenced(&["hash-not-in-graph"]),
    );

    assert_eq!(
        plan,
        RetirePlan {
            retired_hashes: hashes(&["hash-old", "hash-older"]),
            delete_file_node: true,
        },
        "a path left with no graph version loses its file node"
    );
}
