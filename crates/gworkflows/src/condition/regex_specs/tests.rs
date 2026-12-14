use serde_json::{Value, json};

use super::jinja::TemplateRefusal;
use super::{
    MatchMode, NativeCompiler, PatternCompiler, RegexRefusal, RegexSpec, cap_patterns,
    extract_regex_specs, string_regex_specs,
};
use crate::normalize::python_source::parse_expression;

fn fields(definition: Value) -> Vec<(String, String)> {
    extract_regex_specs(&definition, &parse_expression)
        .expect("extracts")
        .into_iter()
        .map(|spec| (spec.field, spec.pattern))
        .collect()
}

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(field, pattern)| ((*field).to_owned(), (*pattern).to_owned()))
        .collect()
}

/// Each row is `[(r.field, r.pattern) for r in iter_definition_regexes(d)]` under Python 3.13.
#[test]
fn extraction_follows_python_order() {
    for (definition, expected) in [
        (
            json!({"when": "write_paths_match(a, b, \"x\") and assistant_response_matches_any((\"p\", \"q\"), true)"}),
            pairs(&[("when", "x"), ("when", "p"), ("when", "q")]),
        ),
        (
            json!({"when": "f(write_paths_match(a, b, pattern=\"inner\"), g=write_paths_match(a, b, \"kw\")) or write_paths_match(a, b, \"top\")"}),
            pairs(&[("when", "top"), ("when", "inner"), ("when", "kw")]),
        ),
        (
            json!({"when": "assistant_response_matches_any(patterns=[\"k\", 3], regex=True)"}),
            pairs(&[("when", "k")]),
        ),
        (
            json!({"when": "assistant_response_matches_any([\"n\"], regex=1)"}),
            Vec::new(),
        ),
        (
            json!({"a": {"b_regex": ["r0", 5, "r1"], "c": [{"pattern": "deep"}]}}),
            pairs(&[
                ("a.b_regex[0]", "r0"),
                ("a.b_regex[2]", "r1"),
                ("a.c[0].pattern", "deep"),
            ]),
        ),
        (
            json!({"v": "{{ x | regex_search(\"a\") | regex_replace(pattern=\"b\") }} {{ y | regex_search(z) }}"}),
            pairs(&[("v", "b"), ("v", "a")]),
        ),
        (
            json!({"when": "write_paths_match(a, b,\n  \"multi\")"}),
            pairs(&[("when", "multi")]),
        ),
    ] {
        assert_eq!(fields(definition.clone()), expected, "{definition}");
    }
}

#[test]
fn modes_follow_the_consuming_helper() {
    let definition = json!({"when": "write_paths_match(a, b, 'w') or assistant_response_matches_any(['r'], regex=True)", "regex": "k"});
    let specs = extract_regex_specs(&definition, &parse_expression).expect("extracts");
    let modes: Vec<_> = specs
        .iter()
        .map(|spec| (spec.mode, spec.ignore_case))
        .collect();
    assert_eq!(
        modes,
        [
            (MatchMode::FullMatch, false),
            (MatchMode::Search, true),
            (MatchMode::Search, false)
        ]
    );
}

#[test]
fn unreadable_templates_refuse() {
    for (text, refusal) in [
        ("{{ x | regex_search('a' }}", TemplateRefusal::Syntax),
        (
            "{{ x | regex_search('\\d') }}",
            TemplateRefusal::EscapedLiteral,
        ),
    ] {
        let error =
            extract_regex_specs(&json!({"value": text}), &parse_expression).expect_err("refuses");
        assert_eq!(error.refusal, RegexRefusal::Template(refusal), "{text}");
        assert_eq!(error.field, "value");
    }
}

/// One string yields what the definition walk yields for that string as a value.
#[test]
fn string_specs_match_the_definition_walk() {
    for text in [
        "write_paths_match(a, b, \"x\") and assistant_response_matches_any((\"p\", \"q\"), true)",
        "{{ x | regex_search(\"a\") | regex_replace(pattern=\"b\") }}",
        "assistant_response_matches_any([\"w\"]) {{ y | regex_search(\"t\") }}",
        "plain text",
        "{{ x | regex_search('a' }}",
        "{{ x | regex_search('\\d') }}",
    ] {
        assert_eq!(
            string_regex_specs(text, "value", &parse_expression),
            extract_regex_specs(&json!({"value": text}), &parse_expression),
            "{text}"
        );
    }
}

/// The patterns `iter_definition_regexes` yields for each string. Each half is read on its own,
/// so one that does not parse hides nothing the other carries.
#[test]
fn cap_patterns_read_each_half_on_its_own() {
    let cases: [(&str, &[&str]); 10] = [
        ("plain text", &[]),
        ("write_paths_match(a, b, 'x')", &["x"]),
        (
            "assistant_response_matches_any(['p', 'q'], regex=True)",
            &["p", "q"],
        ),
        ("assistant_response_matches_any(['p'])", &[]),
        (
            "{{ x | regex_search('a') }}{{ x | regex_replace(pattern='b', replacement='') }}",
            &["a", "b"],
        ),
        // A backslash in the literal.
        (r"{{ x | regex_search('\\d') }}", &[r"\d"]),
        // Only the template parses, then only the condition.
        (
            "Call write_paths_match first. {{ x | regex_search('a') }}",
            &["a"],
        ),
        (
            "write_paths_match(a, b, 'x') or c == '{{ regex_search('",
            &["x"],
        ),
        // Neither parses.
        ("Call write_paths_match(a, b, 'x') first.", &[]),
        ("Write {{ x | regex_search('a' }} to search.", &[]),
    ];
    for (text, expected) in cases {
        assert_eq!(cap_patterns(text), expected, "{text}");
    }
}

/// The cap reads a condition as the evaluator does, so it sees two that Python's cap misses: one
/// with a tokenizer error, whose whitespace the evaluator joins, and one whose helper name is
/// plain only after the parser's compatibility normalization.
#[test]
fn cap_patterns_read_conditions_as_the_evaluator_does() {
    for (text, expected) in [
        ("write_paths_match(a, b, 'x\n  y')", vec!["x y"]),
        (
            "assistant_response_matches_any(['p\nq'], regex=True)",
            vec!["p q"],
        ),
        ("\u{ff57}rite_paths_match(a, b, 'x')", vec!["x"]),
    ] {
        assert_eq!(cap_patterns(text), expected, "{text}");
    }
}

/// Born passing: the evaluator refuses a lone surrogate, so the cap has nothing to measure.
#[test]
fn cap_patterns_skip_a_lone_surrogate_condition() {
    assert!(cap_patterns(r"write_paths_match(a, b, '\ud800')").is_empty());
}

/// Born passing: rule admission refuses a tokenizer error, whatever the evaluator does with it.
#[test]
fn admission_refuses_a_tokenizer_error() {
    let definition = json!({"when": "write_paths_match(a, b, 'x\ny')"});
    let error = extract_regex_specs(&definition, &parse_expression).expect_err("refuses");
    assert_eq!(error.refusal, RegexRefusal::Tokenization);
    assert_eq!(error.field, "when");
}

/// `re.fullmatch("a|ab", "ab")` is true, though an unanchored search finds only `a`.
#[test]
fn fullmatch_is_anchored_at_compile() {
    let spec = |pattern: &str, mode, ignore_case| RegexSpec {
        field: "when".to_owned(),
        pattern: pattern.to_owned(),
        mode,
        ignore_case,
    };
    let compiled = NativeCompiler
        .compile(&spec("a|ab", MatchMode::FullMatch, false))
        .expect("compiles");
    let span = compiled
        .captures_at("ab", 0)
        .expect("searches")
        .and_then(|c| c.span(0));
    assert_eq!(span, Some(0..2));
    assert!(!compiled.search("abc").expect("searches"));
    let any = |subjects: &[&str]| {
        super::fullmatches_any(&mut NativeCompiler, &compiled, subjects.iter().copied())
    };
    assert_eq!(any(&["abc", "ab"]), Ok(true));
    assert_eq!(any(&["abc", "b"]), Ok(false));
    let folded = NativeCompiler
        .compile(&spec("WORD", MatchMode::Search, true))
        .expect("compiles");
    assert!(folded.search("a word").expect("searches"));
    assert_eq!(
        NativeCompiler
            .compile(&spec("(", MatchMode::Search, false))
            .err(),
        Some(RegexRefusal::Matcher)
    );
}
