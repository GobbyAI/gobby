//! Native replay of the recorded embedding-switch HTTP rows.

use std::collections::BTreeMap;

use super::corpus::{Case, load_manifest};
use super::differential::Observation;
use super::{Replay, classify, no_waivers, open_window, v3_manifest};

fn observe_native(_case: &Case) -> Option<Observation> {
    // No native replay fixtures are registered yet.
    None
}

#[test]
fn recorded_switch_rows_match_or_have_a_ruled_disposition() {
    let cases = load_manifest(&v3_manifest()).expect("load the v3 corpus");
    let cases: Vec<_> = cases
        .iter()
        .filter(|case| {
            case.name.starts_with("catalog_ai_switch_")
                || case
                    .name
                    .starts_with("callers_get_embeddings_switch_status_")
        })
        .collect();
    let mut rows = BTreeMap::new();
    for case in &cases {
        let row = case.ledger_key.as_deref().expect("a v3 switch ledger row");
        *rows.entry(row).or_insert(0) += 1;
    }
    assert_eq!(
        rows,
        BTreeMap::from([
            ("HTTP GET /api/embeddings/switch/status", 6),
            ("HTTP POST /api/embeddings/switch/abort", 2),
            ("HTTP POST /api/embeddings/switch/resume", 13),
            ("HTTP POST /api/embeddings/switch/start", 10),
        ])
    );

    let window = open_window();
    let waivers = no_waivers();
    let mut differences = Vec::new();
    for case in cases {
        let Some(observed) = observe_native(case) else {
            differences.push(format!("{}: no native replay observation", case.name));
            continue;
        };
        match classify(case, &waivers, &observed, &window) {
            Ok(Replay::Match) => {}
            outcome => differences.push(format!("{}: {outcome:?}", case.name)),
        }
    }
    assert!(
        differences.is_empty(),
        "embedding switch replay differences ({}):\n{}",
        differences.len(),
        differences.join("\n")
    );
}
