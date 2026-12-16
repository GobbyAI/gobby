use gobby_workflows::condition::Args;
use gobby_workflows::condition::helpers as native_helpers;
use gobby_workflows::condition::regex_specs::jinja::TemplateRefusal;
use gobby_workflows::condition::regex_specs::{
    MatchMode, NativeCompiler, PatternCompiler, RegexRefusal, admit_definition_regexes,
    extract_regex_specs, fullmatches_any,
};
use gobby_workflows::condition::value::Value;
use gobby_workflows::normalize::python_source::parse_expression;
use serde_json::json;

// The shared red-4 driver also contains cases exercised in its own binary.
#[allow(dead_code)]
#[path = "rule_1h_support/helpers_v2.rs"]
mod support;

#[test]
fn malformed_template_refuses_executable_carrier_but_not_description() {
    // regex_validation.py:20-55; coordinator disposition: unproved executable
    // template syntax refuses. sync_rules.py:364 keeps description metadata out.
    let malformed = "{{ text | regex_search('word') }";
    let definition = json!({"effects": [{
        "type": "set_variable", "variable": "synthetic", "value": malformed,
    }]});
    let error = extract_regex_specs(&definition, &parse_expression).unwrap_err();
    assert_eq!(error.field, "effects[0].value");
    assert_eq!(
        error.refusal,
        RegexRefusal::Template(TemplateRefusal::Syntax)
    );

    let input = json!({"rule_data": {"when": "True", "description": malformed}});
    let actual = support::run(
        support::HelperCase::SyncDescription(support::DescriptionSite::Input),
        input,
        &mut |call| panic!("unexpected matcher call: {call:?}"),
        &mut |source| panic!("description unexpectedly evaluated: {source}"),
    );
    assert_eq!(actual, Ok(json!([])));
}

#[test]
fn regex_response_mode_matches_only_the_three_fixed_contrastive_patterns() {
    // assistant_response_matching.py:20-25,85-116. Fixed text from Python,
    // intentionally independent of the Rust allowlist under test.
    let rows = [
        (
            r"\bnot\b\s+[^.!?\n,;:]{1,80}?,\s*\bnot\b\s+[^.!?\n,;:]{1,80}?,\s*\bbut\b\s+[^.!?\n]{1,120}",
            "not blue, not green, but amber",
            "Blue and green can both appear.",
        ),
        (
            r"\bnot\b\s+[^.!?\n,;:]{1,120}?,\s*\bbut\b\s+[^.!?\n]{1,120}",
            "not blue, but amber",
            "not blue nor amber",
        ),
        (
            r"\b(?!not\b)[A-Z0-9][^.!?\n,;:]{1,120}?,\s*\bnot\b\s+[^.!?\n]{1,120}",
            "Blue, not green",
            "Blue and green",
        ),
    ];
    let match_response = |pattern: &str, text: &str| {
        let args = Args {
            positional: vec![
                Value::from_json(&json!([pattern])).expect("shallow fixture"),
                Value::Bool(true),
            ],
            keywords: vec![],
        };
        native_helpers::assistant_response_matches_any(text, &args)
            .expect("valid helper arguments")
            .to_json()
    };
    for (pattern, positive, negative) in rows {
        assert_eq!(match_response(pattern, positive), json!(positive));
        assert_eq!(match_response(pattern, negative), json!(null));
    }
    assert_eq!(match_response("blue", "blue"), json!(null));
}

#[test]
fn fullmatch_alternation_uses_the_whole_subject() {
    // regex_validation.py:83-90; condition_helpers_paths.py:74-93.
    // Python re.fullmatch('a|ab', 'ab') chooses the whole-subject alternative.
    let definition = json!({"when": "write_paths_match(event.data, tool_input, 'a|ab')"});
    let mut compiler = NativeCompiler;
    let admitted = admit_definition_regexes(&definition, &parse_expression, &mut compiler)
        .expect("valid regex");
    assert_eq!(admitted.len(), 1);
    let (spec, prepared) = &admitted[0];
    assert_eq!(spec.mode, MatchMode::FullMatch);
    assert_eq!(spec.pattern, "a|ab");
    assert_eq!(compiler.group0(prepared, "ab"), Ok(Some(0..2)));
    assert_eq!(fullmatches_any(&mut compiler, prepared, ["ab"]), Ok(true));
    assert_eq!(fullmatches_any(&mut compiler, prepared, ["abc"]), Ok(false));
}
