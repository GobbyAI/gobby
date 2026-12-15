//! `tests/contracts/shutdown_phase_order.json` holds the stop's phase order: the worker phases,
//! Python's own sequence inside W2 and the teardown phases. Each step is pinned to its source.

use super::*;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn order() -> Value {
    let path = repo().join("tests/contracts/shutdown_phase_order.json");
    let text = std::fs::read_to_string(path).expect("the phase order is readable");
    serde_json::from_str(&text).expect("the phase order is JSON")
}

fn entries<'a>(order: &'a Value, group: &str) -> &'a [Value] {
    let entries = order[group].as_array().expect("the group is a list");
    assert!(!entries.is_empty(), "{group} lists its steps");
    entries
}

fn text<'a>(entry: &'a Value, field: &str) -> &'a str {
    entry[field].as_str().expect("the field is a string")
}

/// The source line an entry names.
fn source_line(entry: &Value) -> String {
    let file = text(entry, "file");
    let line = entry["line"].as_u64().expect("the line is a number");
    let source = std::fs::read_to_string(repo().join(file)).expect("the source is readable");
    let index = usize::try_from(line).expect("a line index") - 1;
    source.lines().nth(index).unwrap_or_default().to_owned()
}

/// The entries of `group` whose source logs no such phase.
fn unlogged<'a>(order: &'a Value, group: &str) -> Vec<&'a str> {
    entries(order, group)
        .iter()
        .filter(|entry| {
            let source = std::fs::read_to_string(repo().join(text(entry, "file")))
                .expect("the source is readable");
            !source.contains(&format!("phase(\"{}\")", text(entry, "phase")))
        })
        .map(|entry| text(entry, "phase"))
        .collect()
}

#[test]
fn worker_phases_follow_the_pinned_order() {
    let order = order();
    let phases: Vec<String> = entries(&order, "worker")
        .iter()
        .map(|entry| format!("stop phase {}", text(entry, "phase")))
        .collect();
    assert_eq!(phases, PHASES);
    assert_eq!(unlogged(&order, "worker"), Vec::<&str>::new());
}

#[test]
fn python_steps_in_w2_match_their_source_lines() {
    let order = order();
    for entry in entries(&order, "python_in_w2") {
        let line = source_line(entry);
        assert!(
            line.contains(text(entry, "text")),
            "{} at {}:{}: {line}",
            text(entry, "step"),
            text(entry, "file"),
            entry["line"]
        );
    }
}

#[test]
fn teardown_phases_are_logged_at_their_source() {
    let order = order();
    assert_eq!(unlogged(&order, "teardown"), Vec::<&str>::new());
}

#[test]
fn drain_timeout_terms_match_their_source_lines_and_sum() {
    let order = order();
    let mut sum = 0.0;
    for entry in entries(&order, "drain_timeout_terms") {
        let seconds = entry["seconds"].as_f64().expect("seconds are a number");
        let wanted = format!("{} = {seconds:?}", text(entry, "constant"));
        assert_eq!(source_line(entry), wanted);
        sum += seconds * entry["times"].as_f64().expect("times are a number");
    }
    assert_eq!(Duration::from_secs_f64(sum), budget::DRAIN_TIMEOUT);
}
