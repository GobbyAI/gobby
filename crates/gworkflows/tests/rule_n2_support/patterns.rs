use gobby_workflows::matching::patterns::{
    PatternEngine, PatternRuntimeError, compile as compile_pattern,
};
use std::collections::HashSet;

use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
use serde_json::{Value, json};

use super::rule_n2_support::{Handler, require_handler};

pub(super) const HANDLERS: &[(&str, Handler)] = &[
    ("patterns.compile", compile),
    ("patterns.search", search),
    (
        "patterns.search_injected_fallback_error",
        search_injected_fallback_error,
    ),
    ("patterns.captures_at", captures_at),
    (
        "patterns.captures_injected_fallback_error",
        captures_injected_fallback_error,
    ),
    ("patterns.captures_iterate", captures_iterate),
];

fn compile(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    match compile_pattern(pattern) {
        Ok(compiled) => {
            let engine = match compiled.engine() {
                PatternEngine::Linear => "linear",
                PatternEngine::Fancy => "fancy",
            };
            json!({"engine": engine, "verbose": compiled.uses_verbose_flag()})
        }
        Err(error) => json!({"err": "incompatible", "verbose": error.verbose}),
    }
}

fn search(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    let mut compile_count = 0;
    let mut compile = || {
        compile_count += 1;
        compile_pattern(pattern).expect("search pattern compiles")
    };
    let compiled = compile();
    let matches: Vec<_> = input["subjects"]
        .as_array()
        .expect("subject inputs")
        .iter()
        .map(|subject| {
            compiled
                .search(subject.as_str().expect("subject input"))
                .expect("ordinary search succeeds")
        })
        .collect();
    json!({"compile_count": compile_count, "matches": matches})
}

fn search_injected_fallback_error(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    let subject = input["subject"].as_str().expect("subject input");
    let compiled = compile_pattern(pattern).expect("fallback pattern compiles");
    assert_eq!(compiled.engine(), PatternEngine::Fancy);
    let injected =
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded);
    match compiled.search_with_injected_fallback_error(subject, injected) {
        Err(PatternRuntimeError::BacktrackLimitExceeded) => json!({"err": "backtrack_limit"}),
        other => json!({"unexpected": format!("{other:?}")}),
    }
}

fn start_offset(input: &Value) -> usize {
    let start = input["start"].as_u64().expect("byte start offset");
    usize::try_from(start).expect("byte offset fits usize")
}

fn captures_at(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    let subject = input["subject"].as_str().expect("subject input");
    let compiled = compile_pattern(pattern).expect("capture pattern compiles");
    let captures = match compiled.captures_at(subject, start_offset(input)) {
        Ok(captures) => captures,
        Err(PatternRuntimeError::InvalidStart) => return json!({"err": "invalid_start"}),
        Err(error) => panic!("unexpected capture search error: {error}"),
    };
    let group_count = compiled.group_count();
    let group_spans = captures.as_ref().map(|captures| {
        (0..=group_count)
            .map(|index| captures.span(index).map(|span| [span.start, span.end]))
            .collect::<Vec<_>>()
    });
    let names = input["group_index"]
        .as_object()
        .expect("recorded group names");
    let mut indices = serde_json::Map::new();
    let mut named_spans = serde_json::Map::new();
    for name in names.keys() {
        let index = compiled.group_index(name).expect("recorded group exists");
        let span = captures
            .as_ref()
            .and_then(|captures| captures.span(index))
            .map(|span| [span.start, span.end]);
        indices.insert(name.clone(), json!(index));
        named_spans.insert(name.clone(), json!(span));
    }
    json!({
        "group_count": group_count,
        "group_index": indices,
        "group_spans": group_spans,
        "named_spans": named_spans,
    })
}

fn captures_injected_fallback_error(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    let subject = input["subject"].as_str().expect("subject input");
    let compiled = compile_pattern(pattern).expect("fallback capture pattern compiles");
    assert_eq!(compiled.engine(), PatternEngine::Fancy);
    let injected =
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded);
    match compiled.captures_at_with_injected_fallback_error(subject, start_offset(input), injected)
    {
        Err(PatternRuntimeError::BacktrackLimitExceeded) => json!({"err": "backtrack_limit"}),
        other => json!({"unexpected": format!("{other:?}")}),
    }
}

fn captures_iterate(input: &Value) -> Value {
    let pattern = input["pattern"].as_str().expect("pattern input");
    let subject = input["subject"].as_str().expect("subject input");
    let compiled = compile_pattern(pattern).expect("capture iteration pattern compiles");
    let mut from = 0;
    let mut spans = Vec::new();
    while let Some(captures) = compiled
        .captures_at(subject, from)
        .expect("capture iteration succeeds")
    {
        let span = captures.span(0).expect("match has group 0");
        spans.push([span.start, span.end]);
        from = span.end;
        if span.is_empty() {
            let Some(next) = subject[from..].chars().next() else {
                break;
            };
            from += next.len_utf8();
        }
    }
    let Some(replacement) = input["replacement"].as_str() else {
        return json!({"spans": spans});
    };
    let mut substitution = String::new();
    let mut last = 0;
    for &[start, end] in &spans {
        substitution.push_str(&subject[last..start]);
        substitution.push_str(replacement);
        last = end;
    }
    substitution.push_str(&subject[last..]);
    json!({"spans": spans, "substitution": substitution})
}

fn fixture_rows() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/rule_n2/patterns.json"))
        .expect("valid recorded pattern fixture");
    assert_eq!(fixture["cpython_version"], "3.14.3");
    let Value::Array(rows) = fixture["rows"].clone() else {
        panic!("expected recorded pattern rows");
    };
    assert!(!rows.is_empty(), "missing recorded pattern rows");
    rows
}

#[test]
fn compiled_patterns_reuse_and_reject() {
    let compile = require_handler("patterns.compile");
    let search = require_handler("patterns.search");
    let search_injected_fallback_error = require_handler("patterns.search_injected_fallback_error");

    for row in fixture_rows() {
        let id = &row["id"];
        let pattern = &row["pattern"];
        let verbose = &row["verbose"];
        // A difference row names the engine compile() chooses apart from the raw engine's.
        let engine = if row["difference"].is_null() {
            &row["native_engine"]
        } else {
            &row["compiled_engine"]
        };
        let expected_compile = if engine == "incompatible" {
            json!({"err": "incompatible", "verbose": verbose})
        } else {
            json!({"engine": engine, "verbose": verbose})
        };
        assert_eq!(
            compile(&json!({"pattern": pattern})),
            expected_compile,
            "{id}: compile"
        );

        // compile() gives a user pattern Python's meaning, so the lane reads every difference
        // row as Python does; the raw engine's own reading stays recorded.
        let lane_matches = if row["difference"].is_null() {
            &row["native_matches"]
        } else {
            &row["python_matches"]
        };
        if let Some(matches) = lane_matches.as_array() {
            assert!(
                matches.contains(&Value::Bool(true)) && matches.contains(&Value::Bool(false)),
                "{id}: every searchable pattern needs positive and negative cases"
            );
            assert_eq!(
                search(&json!({"pattern": pattern, "subjects": row["subjects"]})),
                json!({"compile_count": 1, "matches": matches}),
                "{id}: searches using one compiled value"
            );
        }
    }

    assert_eq!(
        search_injected_fallback_error(&json!({"pattern": "foo(?=bar)", "subject": "foobar"})),
        json!({"err": "backtrack_limit"})
    );
}

#[test]
fn recorded_pattern_differences_match_locked_engines() {
    let mut measured = 0;
    for row in fixture_rows() {
        let Some(difference) = row["difference"].as_str() else {
            continue;
        };
        measured += 1;
        let pattern = row["pattern"].as_str().expect("recorded pattern");
        let subjects = row["subjects"].as_array().expect("recorded subjects");
        assert_eq!(row["python_compile"], "accepted", "{difference}");
        assert_ne!(row["python_matches"], row["native_matches"], "{difference}");

        match row["native_engine"].as_str() {
            Some("incompatible") => {
                assert!(regex::Regex::new(pattern).is_err(), "{difference}");
                assert!(fancy_regex::Regex::new(pattern).is_err(), "{difference}");
            }
            Some("linear") => {
                let regex = regex::Regex::new(pattern).expect("linear pattern");
                let matches: Vec<_> = subjects
                    .iter()
                    .map(|subject| regex.is_match(subject.as_str().expect("recorded subject")))
                    .collect();
                assert_eq!(json!(matches), row["native_matches"], "{difference}");
            }
            other => panic!("unexpected native engine for {difference}: {other:?}"),
        }
    }
    assert!(measured > 0, "missing recorded engine differences");
}

#[test]
fn case_insensitive_literals_fold_as_python() {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/rule_n2/folds.json"))
        .expect("valid recorded fold fixture");
    assert_eq!(fixture["cpython_version"], "3.14.3");
    let rows = fixture["rows"].as_array().expect("recorded fold rows");
    let candidates: Vec<&str> = rows
        .iter()
        .map(|row| row["char"].as_str().expect("fold candidate"))
        .collect();
    // Each subject is one character and each pattern one literal, so a search is a fullmatch.
    let mismatches: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            let pattern = row["pattern"].as_str().expect("fold pattern");
            let folds = match compile_pattern(pattern) {
                Ok(compiled) => json!(
                    candidates
                        .iter()
                        .copied()
                        .filter(|subject| compiled.search(subject).expect("fold search"))
                        .collect::<Vec<_>>()
                ),
                Err(_) => json!("refused"),
            };
            (folds != row["folds"])
                .then(|| format!("{pattern:?}: lane {folds}, Python {}", row["folds"]))
        })
        .collect();
    // The native tables may fold a code point Python reads as uncased, so every code point
    // with a native simple-fold partner must be a recorded candidate.
    let recorded: HashSet<&str> = candidates.iter().copied().collect();
    let unrecorded: Vec<String> = (0..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|&code_point| {
            let single = ClassUnicodeRange::new(code_point, code_point);
            let mut class = ClassUnicode::new([single]);
            class.case_fold_simple();
            class.ranges() != [single] && !recorded.contains(code_point.to_string().as_str())
        })
        .map(|code_point| format!("U+{:04X}", u32::from(code_point)))
        .collect();
    assert!(
        mismatches.is_empty() && unrecorded.is_empty(),
        "{} of {} fold rows differ:\n{}\n{} natively cased code points are not candidates, first: {}",
        mismatches.len(),
        rows.len(),
        mismatches.join("\n"),
        unrecorded.len(),
        unrecorded[..unrecorded.len().min(20)].join(" ")
    );
}

fn capture_fixtures() -> Value {
    let rows: Value = serde_json::from_str(include_str!("../fixtures/rule_n2/captures.json"))
        .expect("valid recorded capture fixtures");
    assert_eq!(rows["cpython_version"], "3.14.3");
    rows
}

fn capture_case<'a>(rows: &'a Value, section: &str, id: &str) -> &'a Value {
    rows[section]
        .as_array()
        .expect("recorded capture section")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing capture case {id}"))
}

fn assert_recorded_capture(run: Handler, row: &Value) {
    let groups = row["group_index"]
        .as_object()
        .expect("recorded group index");
    let named_spans: serde_json::Map<String, Value> = groups
        .iter()
        .map(|(name, index)| {
            let index = index.as_u64().expect("recorded index");
            let index = usize::try_from(index).expect("index fits usize");
            (name.clone(), row["group_spans"][index].clone())
        })
        .collect();
    assert_eq!(
        run(row),
        json!({
            "group_count": row["group_count"],
            "group_index": row["group_index"],
            "group_spans": row["group_spans"],
            "named_spans": named_spans,
        }),
        "{}",
        row["id"]
    );
}

#[test]
fn captures_at_matches_recorded_group_metadata() {
    let captures_at = require_handler("patterns.captures_at");
    let rows = capture_fixtures();
    let row = capture_case(&rows, "captures", "indexed-named-optional");
    assert_recorded_capture(captures_at, row);
}

#[test]
fn captures_at_preserves_context_and_uses_fallback() {
    let captures_at = require_handler("patterns.captures_at");
    let rows = capture_fixtures();
    for id in [
        "anchor-keeps-subject",
        "lookbehind-keeps-prefix",
        "backreference",
    ] {
        assert_recorded_capture(captures_at, capture_case(&rows, "captures", id));
    }
}

#[test]
fn captures_at_rejects_offset_inside_char() {
    let captures_at = require_handler("patterns.captures_at");
    let rows = capture_fixtures();
    let row = &rows["invalid_offset"];
    assert_eq!(row["python_error"], "UnicodeDecodeError");
    assert_eq!(captures_at(row), json!({"err": "invalid_start"}));
}

#[test]
fn captures_at_maps_injected_backtrack_limit() {
    let capture_injected = require_handler("patterns.captures_injected_fallback_error");
    let rows = capture_fixtures();
    let row = capture_case(&rows, "captures", "backreference");
    assert_eq!(capture_injected(row), json!({"err": "backtrack_limit"}));
}

/// Named and numbered groups read as Python's with the end-anchor rewrite present.
#[test]
fn captures_at_reads_rewritten_anchor_groups_as_python() {
    let captures_at = require_handler("patterns.captures_at");
    let rows = capture_fixtures();
    for id in [
        "anchor-named-final-newline",
        "anchor-named-no-newline",
        "inner-anchor-named",
        "anchor-branches-second-final-newline",
        "anchor-branches-second-no-newline",
        "anchor-branches-first-final-newline",
        "anchor-branches-named-final-newline",
    ] {
        assert_recorded_capture(captures_at, capture_case(&rows, "captures", id));
    }
}

/// An injected fallback error on a rewritten pattern maps as it does on an unrewritten one,
/// for the trailing-anchor wrap and the inner-anchor lookahead.
#[test]
fn rewritten_anchor_patterns_map_injected_backtrack_limit() {
    let search_injected = require_handler("patterns.search_injected_fallback_error");
    let capture_injected = require_handler("patterns.captures_injected_fallback_error");
    for (pattern, subject) in [(r"(a)\1$", "aa\n"), ("a$\n", "a\n")] {
        let input = json!({"pattern": pattern, "subject": subject, "start": 0});
        assert_eq!(
            search_injected(&input),
            json!({"err": "backtrack_limit"}),
            "{pattern}: search"
        );
        assert_eq!(
            capture_injected(&input),
            json!({"err": "backtrack_limit"}),
            "{pattern}: captures"
        );
    }
}

#[test]
fn captures_iteration_matches_python_for_ordinary_patterns() {
    let iterate = require_handler("patterns.captures_iterate");
    let rows = capture_fixtures();
    let row = capture_case(&rows, "iterations", "captures-finditer");
    assert_eq!(iterate(row)["spans"], row["python_spans"]);
}

#[test]
fn captures_zero_width_progression_has_a_recorded_difference() {
    let iterate = require_handler("patterns.captures_iterate");
    let rows = capture_fixtures();
    let row = capture_case(&rows, "iterations", "captures-zero-width-empty-alternative");
    assert_ne!(row["python_spans"], row["rust_spans"]);
    assert_ne!(row["python_substitution"], row["rust_substitution"]);
    assert_eq!(
        iterate(row),
        json!({"spans": row["rust_spans"], "substitution": row["rust_substitution"]})
    );
}
