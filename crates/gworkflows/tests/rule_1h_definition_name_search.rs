//! The search for compound definition names (`condition_helpers_definition_pins.py:169-172`,
//! `:198-200`) finds what Python finds, in a source of any admitted size.
//!
//! The fixture is the exact file whose ordinary edit was refused as too large (#27658). All
//! names are synthetic, in the number a live catalog holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_workflows::condition::helpers::definition_pins::projection::{
    ProjectionFailure, SourceFiles, projected_definition_pins,
};
use gobby_workflows::condition::helpers::definition_pins::{
    PinRefusal, definition_pins, definition_pins_with, load_yaml,
};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::normalize::python_source::parse_module;
use gobby_workflows::seams::MAX_SOURCE_BYTES;
use serde_json::json;

const REFUSED: &str = include_str!("fixtures/rule_1h/refused_session_liveness.txt");
const ROOT: &str = "/synthetic/project";
const PATH: &str = "src/liveness.rs";

struct Memory(BTreeMap<String, Vec<u8>>);

impl SourceFiles for Memory {
    fn read(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, ProjectionFailure> {
        Ok(self
            .0
            .get(path)
            .map(|bytes| bytes[..bytes.len().min(limit)].to_vec()))
    }
}

fn catalog() -> BTreeSet<String> {
    (0..323).map(|n| format!("synthetic-name-{n:03}")).collect()
}

/// The failure lines of the refused patch, with `added` as its new line.
fn patch(added: &str) -> Option<Vec<String>> {
    let patch = format!(
        "*** Begin Patch\n*** Update File: {PATH}\n@@\n-#[cfg_attr(\n-    not(test),\n\
         -    expect(dead_code, reason = \"shared Codex activation is owned by P6\")\n-)]\n\
         +{added}\n pub(crate) mod codex_shared;\n*** End Patch\n"
    );
    let mut files = Memory(BTreeMap::from([(
        format!("{ROOT}/{PATH}"),
        REFUSED.as_bytes().to_vec(),
    )]));
    let input = Native::from_json(&json!({ "patch": patch })).expect("tool input converts");
    let event = Native::from_json(&json!({})).expect("event data converts");
    projected_definition_pins(&mut files, Some(ROOT), &input, &event, || {
        Some(Arc::new(catalog()))
    })
}

/// The name mentions alone: the source is searched, an empty module is analysed.
fn mentions(source: &str, names: &BTreeSet<String>) -> Result<Vec<String>, PinRefusal> {
    definition_pins_with(source, names, &|_| parse_module(""), &load_yaml)
}

#[test]
fn the_refused_file_has_no_pins() {
    assert_eq!(definition_pins(REFUSED, &catalog()), Ok(vec![]));
}

#[test]
fn the_refused_patch_is_admitted() {
    let line = "#[expect(dead_code, reason = \"shared Codex activation is owned by P6\")]";
    assert_eq!(patch(line), Some(vec![]));
}

#[test]
fn the_same_patch_adding_a_name_is_still_refused() {
    let expected = format!("{PATH}: definition:synthetic-name-007");
    assert_eq!(patch("// synthetic-name-007"), Some(vec![expected]));
}

#[test]
fn matches_are_pythons_in_border_order_and_repeats() {
    // Recorded from `_distinctive_name_pattern(names).finditer(source)`.
    let names = BTreeSet::from(
        [
            "amber",
            "amber-notation",
            "amber-notation-review",
            "x.y",
            "x.y z",
            "a b a",
            "café-lab",
            "9-lives",
        ]
        .map(str::to_owned),
    );
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("amber", &[]),
        ("Amber-notation", &[]),
        ("amber-notation", &["amber-notation"]),
        ("amber-notation-review", &["amber-notation-review"]),
        ("amber-notation-reviews", &[]),
        (
            "amber-notation, amber-notation",
            &["amber-notation", "amber-notation"],
        ),
        ("x.y z", &["x.y"]),
        ("x.y.x.y", &["x.y", "x.y"]),
        ("xxy x-y", &[]),
        ("a b a b a", &["a b a"]),
        (
            "x.y amber-notation-review x.y",
            &["x.y", "amber-notation-review", "x.y"],
        ),
        ("-amber-notation", &[]),
        ("amber-notation-", &[]),
        ("_amber-notation", &[]),
        ("amber-notation_", &[]),
        ("éamber-notation", &[]),
        ("amber-notationé", &[]),
        ("²amber-notation", &[]),
        ("amber-notation²", &[]),
        ("\u{301}amber-notation", &["amber-notation"]),
        ("amber-notation\u{301}", &["amber-notation"]),
        ("\u{203f}amber-notation", &["amber-notation"]),
        ("café-lab", &["café-lab"]),
        ("19-lives 9-lives", &["9-lives"]),
    ];
    let wrong: Vec<_> = cases
        .iter()
        .filter_map(|(source, expected)| {
            let expected: Vec<_> = expected
                .iter()
                .map(|name| format!("definition:{name}"))
                .collect();
            let found = mentions(source, &names);
            (found.as_ref() != Ok(&expected)).then_some((source, found, expected))
        })
        .collect();
    assert!(wrong.is_empty(), "differs from Python: {wrong:#?}");
}

#[test]
fn an_empty_name_matches_between_borders_as_in_python() {
    // The catalog admits an empty name. Alone, or with identifiers only, it has no pattern.
    let cases: &[(&[&str], &str, &[&str])] = &[
        (&["", "x.y"], "", &[""]),
        (&["", "x.y"], "a b", &[]),
        (&["", "x.y"], "a  b", &[""]),
        (&["", "x.y"], "é ", &[""]),
        (&["", "x.y"], ". x.y", &["", "", "x.y"]),
        (&["", ".x"], ".x", &["", ".x"]),
        (&[""], ". x.y", &[]),
        (&["", "amber"], "", &[]),
    ];
    for (names, source, expected) in cases {
        let names = names.iter().map(|&name| name.to_owned()).collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|name| format!("definition:{name}"))
            .collect();
        assert_eq!(
            mentions(source, &names),
            Ok(expected),
            "{names:?} {source:?}"
        );
    }
}

#[test]
fn a_source_at_the_size_limit_is_searched_in_time() {
    // Every word shares the names' first fifteen characters, the search's slow case.
    let last = "synthetic-name-322";
    let mut source = "synthetic-name- ".repeat(MAX_SOURCE_BYTES / 16 - 2);
    source.push_str(last);
    let started = Instant::now();
    let found = mentions(&source, &catalog());
    let took = started.elapsed();
    assert_eq!(found, Ok(vec![format!("definition:{last}")]));
    assert!(took < Duration::from_secs(10), "the search took {took:?}");
}
