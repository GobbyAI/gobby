//! Containment of the authored-input validation render (#26879), on synthetic rules.
//!
//! Forms whose size the render cannot bound are refused by form before it starts; metered
//! built-ins pay before they expand (unit-tested beside the helper); minijinja's own
//! pre-checked forms and the ambient refusals are pinned. Witness sizes stay small.

use gobby_workflows::rule_validation::{
    IssueCode, IssueLevel, RuleValidationReport, ValidationContext, validate_rule,
};
use serde_json::{Map, Value, json};

const WORK_LIMIT: &str = "template work limit exceeded";
const REPETITION: &str = "template form not admitted in validation: sequence repetition";
const CONTAINER_ITEM: &str = "template form not admitted in validation: non-literal container item";
const CONSTRUCTOR: &str =
    "template form not admitted in validation: non-literal constructor argument";
const ADDITION: &str = "template form not admitted in validation: non-literal addition";
const FILL: &str = "template form not admitted in validation: fill value";
const NAMESPACE_SET: &str =
    "template form not admitted in validation: namespace container assignment";
const MAPPED_DEFAULT: &str = "template form not admitted in validation: mapped default";
const NESTED_FIELD: &str = "template form not admitted in validation: nested format field";

/// Iterations of the compile witnesses: enough distinct patterns that paying for each
/// compile exceeds the validation budget, while repeating one pattern as often stays inside it.
const COMPILE_LOOP: usize = 500;

/// A subject long enough that a search paying per byte for the bounded program size exceeds
/// the budget, while today's linear charge (one unit per 64 bytes) does not.
const LONG_SUBJECT: usize = 30 * 1024;

/// A subject whose search stays inside the budget at the bounded rate.
const SHORT_SUBJECT: usize = 1024;

/// A request far beyond the validation budget (about 6 MB of data), well below anything that
/// would strain the host if a regression let it through.
const LARGE_REQUEST: usize = 32 * 1024 * 1024;

/// Size of one join item: 100 KiB of data, with no amplification in the template.
const JOINED_ITEM: usize = 100 * 1024;

/// Items of the join pins: 80 items join to about 8 MB, above the validation budget (about
/// 6 MB), so the charge minijinja takes on the joined result already refuses them.
const JOINED_ITEMS: usize = 80;

/// The summing witness: 100 items of 10 KiB sum to about 1 MB. minijinja charges that text
/// twice, as the result of `sum` and as the string `length` receives (`vm/mod.rs:868-871`),
/// about a third of the budget, while the string additions copy about 52 MB along the way
/// (eight times the budget).
const SUMMED_ITEMS: usize = 100;
const SUMMED_ITEM: usize = 10 * 1024;

fn block(reason: &str) -> Value {
    json!({"event": "before_tool", "effects": [{"type": "block", "reason": reason}]})
}

fn variables(pairs: &[(&str, Value)]) -> ValidationContext {
    let mut variables = Map::new();
    for (name, value) in pairs {
        variables.insert((*name).to_owned(), value.clone());
    }
    ValidationContext { variables }
}

async fn validate(reason: &str, context: &ValidationContext) -> RuleValidationReport {
    validate_rule(&block(reason), "fixture-containment", context).await
}

/// Asserts a single template error at the reason; `message` is compared when given.
fn assert_template_error(reason: &str, report: &RuleValidationReport, message: Option<&str>) {
    let observed: Vec<_> = report
        .issues
        .iter()
        .map(|issue| (issue.field.as_str(), issue.code, issue.level))
        .collect();
    assert_eq!(
        observed,
        [("effects.0.reason", IssueCode::Template, IssueLevel::Error)],
        "{reason}: {:?}",
        report.issues
    );
    if let Some(message) = message {
        assert_eq!(report.issues[0].message, message, "{reason}");
    }
    assert!(!report.valid(), "{reason}");
}

/// Asserts the template raised no error (warnings for unresolved values are allowed).
fn assert_admitted(reason: &str, report: &RuleValidationReport) {
    assert!(report.valid(), "{reason}: {:?}", report.issues);
}

async fn assert_refused_rows(rows: &[(&str, &str)], context: &ValidationContext) {
    for (reason, message) in rows {
        let report = validate(reason, context).await;
        assert_template_error(reason, &report, Some(message));
    }
}

/// Validates every row and returns the rows the validator admitted, so a failure names each
/// admitted row instead of stopping at the first. A refused row must be a single template
/// error, with `message` when given.
async fn admitted_of(
    rows: &[&str],
    context: &ValidationContext,
    message: Option<&str>,
) -> Vec<String> {
    let mut admitted = Vec::new();
    for reason in rows {
        let report = validate(reason, context).await;
        if report.valid() {
            admitted.push((*reason).to_owned());
        } else {
            assert_template_error(reason, &report, message);
        }
    }
    admitted
}

async fn assert_admitted_rows(rows: &[&str], context: &ValidationContext) {
    for reason in rows {
        assert_admitted(reason, &validate(reason, context).await);
    }
}

// --- Forms refused before the render ------------------------------------------------------

/// A `*` without a string-literal operand or two number literals is refused in every
/// expression position a template can hold.
#[tokio::test]
async fn sequence_repetition_is_refused_in_every_position() {
    let rows = [
        "{{ [0] * 3 }}",
        "{{ ([0] * 3) ~ '' }}",
        "{{ ([0] * 3) | string }}",
        "{% set x = [0] * 3 %}{{ x | length }}",
        "{% set x %}{{ [0] * 3 }}{% endset %}{{ x }}",
        "{% with x = [0] * 3 %}{{ x | length }}{% endwith %}",
        "{{ 'a' | default([0] * 3) }}",
        "{{ 0 is in([0] * 3) }}",
        "{{ range(([0] * 3) | length) | list }}",
        "{% for i in [0] * 3 %}{{ i }}{% endfor %}",
        "{% if [0] * 3 %}a{% endif %}",
        "{% if false %}a{% elif [0] * 3 %}b{% endif %}",
        "{% macro m() %}{{ [0] * 3 }}{% endmacro %}{{ m() }}",
        "{% macro m(x=[0] * 3) %}{{ x | length }}{% endmacro %}{{ m() }}",
        "{% macro m() %}{{ caller() }}{% endmacro %}{% call m() %}{{ [0] * 3 }}{% endcall %}",
        "{% filter upper %}{{ [0] * 3 }}{% endfilter %}",
        "{{ 1 if [0] * 3 else 2 }}",
    ];
    let rows: Vec<_> = rows.iter().map(|reason| (*reason, REPETITION)).collect();
    assert_refused_rows(&rows, &ValidationContext::default()).await;
}

/// A variable operand to `*` is refused whatever it holds: its type is unknown before the
/// render (named difference).
#[tokio::test]
async fn a_variable_operand_to_repetition_is_refused() {
    let context = variables(&[("xs", json!([0])), ("t", json!("a")), ("n", json!(3))]);
    let rows = [
        "{{ xs * 2 }}",
        "{{ t * 2 }}",
        "{{ 'a' * n }}",
        "{{ n * 2 }}",
    ];
    let rows: Vec<_> = rows.iter().map(|reason| (*reason, REPETITION)).collect();
    assert_refused_rows(&rows, &context).await;
}

/// Each form that can place one value in a container many times, or nest references, is
/// refused: a stringified container is not fueled, so nesting grows the text as 4^depth.
#[tokio::test]
async fn reference_duplicating_forms_are_refused() {
    let context = variables(&[("s", json!("a")), ("xs", json!(["a"]))]);
    let rows = [
        ("{{ [s, s] | length }}", CONTAINER_ITEM),
        ("{{ (s, 1) | length }}", CONTAINER_ITEM),
        ("{{ {'a': s} | length }}", CONTAINER_ITEM),
        ("{{ [[s]] | length }}", CONTAINER_ITEM),
        (
            "{% set a = [s, s, s, s] %}{% set b = [a, a, a, a] %}{{ ('' ~ b) | length }}",
            CONTAINER_ITEM,
        ),
        ("{{ dict(a=s) | length }}", CONSTRUCTOR),
        ("{{ namespace(a=s).a }}", CONSTRUCTOR),
        ("{{ (xs + xs) | length }}", ADDITION),
        (
            "{% set l2 = xs + xs %}{% set l3 = l2 + l2 %}{{ l3 | length }}",
            ADDITION,
        ),
        (
            "{% set ns = namespace(l=['a']) %}{% for i in range(3) %}\
             {% set ns.l = ns.l + ns.l %}{% endfor %}{{ ns.l | length }}",
            ADDITION,
        ),
        ("{{ (s + s) | length }}", ADDITION),
        ("{{ xs | batch(2, s) | list | length }}", FILL),
        ("{{ xs | batch(2, fill_with='a') | list | length }}", FILL),
        ("{{ xs | slice(2, s) | list | length }}", FILL),
        ("{{ xs | slice(2, fill_with='a') | list | length }}", FILL),
        (
            "{% set ns = namespace(l=['a']) %}{% set ns.l = ['a', 'b'] %}{{ ns.l | length }}",
            NAMESPACE_SET,
        ),
        (
            "{% set ns = namespace(l=['a']) %}{% set ns.l = dict(a=1) %}{{ ns.l | length }}",
            NAMESPACE_SET,
        ),
        (
            "{{ range(3) | map(attribute='x') | map('default', 'a') | list }}",
            MAPPED_DEFAULT,
        ),
        (
            "{{ range(3) | map(attribute='x') | map('d', 'a') | list }}",
            MAPPED_DEFAULT,
        ),
        (
            "{{ range(3) | map(attribute='x', default='a') | list }}",
            MAPPED_DEFAULT,
        ),
        (
            "{{ range(3) | map(attribute='x', default=s) | list }}",
            MAPPED_DEFAULT,
        ),
    ];
    assert_refused_rows(&rows, &context).await;
}

/// A nested replacement field in a format spec cannot be sized before formatting.
#[tokio::test]
async fn a_nested_format_field_is_refused() {
    let rows = [("{{ '{:{w}}'.format(1, w=3) }}", NESTED_FIELD)];
    assert_refused_rows(&rows, &ValidationContext::default()).await;
}

// --- Forms that stay admitted --------------------------------------------------------------

/// The shapes of the live templates the scan found, plus literal and linear forms.
#[tokio::test]
async fn live_and_literal_forms_stay_admitted() {
    let context = variables(&[
        ("block_state", json!({"consecutive_tool_blocks": 2})),
        ("variables", json!({"parent_turn_seq": "4", "flag": false})),
        ("xs", json!(["b", "a"])),
    ]);
    let rows = [
        // The four live shapes (scan of 312 bundled and 316 installed rules).
        "{{ block_state.get('consecutive_tool_blocks', 0) + 1 }}",
        "{{ (variables.parent_turn_seq | int) + 1 }}",
        "{{ (['a'] + ([] if variables.get('flag') else ['b'])) | join(',') }}",
        "{{ (['a'] + ([] if variables.get('flag') else ['b']) + ['c']) | length }}",
        // Literal forms.
        "{{ 'ab' * 3 }}",
        "{{ 3 * 'ab' }}",
        "{{ 2 * 3 }}",
        "{{ 2.5 * 2 }}",
        "{{ 1 + 2 }}",
        "{{ [1, 'a', [2, {'k': 'v'}]] | length }}",
        "{{ dict(a=1, b='x') | length }}",
        "{% set ns = namespace(n=0) %}{% for i in xs %}{% set ns.n = ns.n + 1 %}{% endfor %}\
         {{ ns.n }}",
        // Linear container forms.
        "{{ xs | map('upper') | join(',') }}",
        "{{ xs | map(attribute='x') | list | length }}",
        "{{ xs | batch(1) | list | length }}",
        "{{ xs | slice(2) | list | length }}",
        "{{ xs | sort | join(',') }}",
        "{{ xs | unique | list | length }}",
        "{{ xs | select | list | length }}",
        // Small metered forms.
        "{{ xs | join(', ') }}",
        "{{ xs | join('') }}",
        "{{ xs | sum(start='') }}",
        "{{ '-'.join(xs) }}",
        "{{ '{:>5}'.format(1) }}",
        "{{ '{:.2f}'.format(1.5) }}",
        "{{ 'a' ~ 'b' }}",
        "{% for i in xs %}{{ i }}{% endfor %}",
    ];
    assert_admitted_rows(&rows, &context).await;
}

// --- Metered and pre-checked forms are refused as the work limit ---------------------------

/// Large requests through the metered built-ins and minijinja's own pre-checked forms end in
/// the work limit. Whether the check precedes the allocation is proven by the helper's unit
/// tests and the enumerated code read; these rows pin the outcome.
#[tokio::test]
async fn large_requests_end_in_the_work_limit() {
    let context = variables(&[("s", json!("a".repeat(100 * 1024)))]);
    let width = LARGE_REQUEST;
    let rows = [
        format!("{{{{ '{{:>{width}}}'.format(1) | length }}}}"),
        format!("{{{{ '{{:.{width}f}}'.format(1.5) | length }}}}"),
        "{{ ('{0}' ~ ('{0}' * 400)).format(s) | length }}".to_owned(),
        "{{ 'x' * 200000000 }}".to_owned(),
        "{{ s | replace('a', s) | length }}".to_owned(),
        "{{ s.replace('a', s) | length }}".to_owned(),
        format!("{{{{ '%{width}s' | format(1) | length }}}}"),
        format!("{{{{ 'a\\na' | indent({width}) | length }}}}"),
        "{{ range(100000) | join(s) | length }}".to_owned(),
    ];
    for reason in &rows {
        let report = validate(reason, &context).await;
        assert_template_error(reason, &report, Some(WORK_LIMIT));
    }
    // Data-only joins past the budget. A linear join builds exactly what it is charged for, so
    // these rows pin the outcome; the order is proven by the helper's unit tests.
    let items = vec![json!("a".repeat(JOINED_ITEM)); JOINED_ITEMS];
    let joined = variables(&[("xs", Value::Array(items))]);
    for reason in ["{{ xs | join('') | length }}", "{{ ''.join(xs) | length }}"] {
        assert_template_error(reason, &validate(reason, &joined).await, Some(WORK_LIMIT));
    }
    // Summing strings copies the growing text at every step: the result fits the charge taken
    // after the call, but the work done along the way does not.
    let items = vec![json!("a".repeat(SUMMED_ITEM)); SUMMED_ITEMS];
    let summed = variables(&[("xs", Value::Array(items))]);
    let admitted = admitted_of(
        &["{{ xs | sum(start='') | length }}"],
        &summed,
        Some(WORK_LIMIT),
    )
    .await;
    assert!(
        admitted.is_empty(),
        "admitted past the budget: {admitted:?}"
    );
}

/// Forms bounded by construction stay as before.
#[tokio::test]
async fn bounded_forms_stay_as_before() {
    let none = ValidationContext::default();
    for reason in [
        "{{ range(200000) | list | length }}",
        "{{ 10 ** 100000 }}",
        "{{ 1 // 0 }}",
    ] {
        assert_template_error(reason, &validate(reason, &none).await, None);
    }
}

// --- No ambient reads ----------------------------------------------------------------------

/// The validation render has no loader, no clock, no debug dump and no generated text, and
/// the width methods and filters security listed are absent.
#[tokio::test]
async fn ambient_reads_and_absent_forms_stay_refused() {
    let none = ValidationContext::default();
    for reason in [
        "{% include 'fixture' %}",
        "{% import 'fixture' as f %}",
        "{% from 'fixture' import f %}",
        "{% extends 'fixture' %}",
        "{{ debug() }}",
        "{{ lipsum() }}",
        "{{ now() }}",
        "{{ 'a' | wordwrap(3) }}",
        "{{ 'a' | center(3) }}",
        "{{ 'a'.center(3) }}",
        "{{ 'a'.ljust(3) }}",
        "{{ 'a'.rjust(3) }}",
        "{{ 'a'.zfill(3) }}",
        "{{ 'a'.expandtabs(3) }}",
        "{{ ['a'] | zip(['b']) | list }}",
        "{{ ['a'] | chain(['b']) | list }}",
    ] {
        assert_template_error(reason, &validate(reason, &none).await, None);
    }
}

// --- Regex filters compile and search within a bound ---------------------------------------

/// A pattern whose program exceeds the bounded compile size is refused on the linear engine
/// and on the fallback engine a lookaround selects. Every row sits between the bounded size
/// and the regex crate's default limit (10 MiB), so only the new bound refuses it: before the
/// bound the validator admits all three, and the failure lists each.
#[tokio::test]
async fn an_oversized_pattern_is_refused() {
    let none = ValidationContext::default();
    let rows = [
        "{{ 'a' | regex_search('a{20000}') }}",
        "{{ 'a' | regex_search('(?=a)a{20000}') }}",
        "{{ 'a' | regex_replace('\\\\w{50}', '') }}",
    ];
    let admitted = admitted_of(&rows, &none, None).await;
    assert!(
        admitted.is_empty(),
        "admitted past the bounded size: {admitted:?}"
    );
}

/// Each distinct pattern pays for its compile; repeating one pattern pays once.
#[tokio::test]
async fn distinct_patterns_pay_for_each_compile() {
    let none = ValidationContext::default();
    let distinct = format!(
        "{{% for i in range({COMPILE_LOOP}) %}}{{{{ 'a' | regex_search('a{{' ~ i ~ '}}') }}}}\
         {{% endfor %}}"
    );
    let report = validate(&distinct, &none).await;
    assert_template_error(&distinct, &report, Some(WORK_LIMIT));
    let repeated = format!(
        "{{% for i in range({COMPILE_LOOP}) %}}{{{{ 'a' | regex_search('a{{3}}') }}}}{{% endfor %}}"
    );
    assert_admitted(&repeated, &validate(&repeated, &none).await);
}

/// A search pays for its subject in proportion to the bounded program size, before it runs.
#[tokio::test]
async fn a_search_pays_for_subject_times_program() {
    let reason = "{{ s | regex_search('b') }}";
    let long = variables(&[("s", json!("a".repeat(LONG_SUBJECT)))]);
    assert_template_error(reason, &validate(reason, &long).await, Some(WORK_LIMIT));
    let short = variables(&[("s", json!("a".repeat(SHORT_SUBJECT)))]);
    assert_admitted(reason, &validate(reason, &short).await);
}

/// Measures the worst admitted pattern over the longest subject the budget admits, on each
/// engine, for docs/port/record.md (security condition on the regex charge). For each engine
/// it takes the largest counted repetition that still compiles within the bound.
#[tokio::test]
#[ignore = "measurement for docs/port/record.md; run explicitly"]
async fn worst_admitted_search_time() {
    let subject = "ab".repeat(10 * 1024);
    let engines = [
        ("linear", "", ""),
        ("fallback", "(?=[ab])", ""),
        ("exact form", "", "\\b"),
    ];
    for (engine, prefix, suffix) in engines {
        for count in [2000, 1000, 500, 250, 120, 60, 30, 15] {
            let pattern = format!("{prefix}[ab]*a[ab]{{{count}}}{suffix}");
            let context = variables(&[("s", json!(subject)), ("p", json!(pattern))]);
            let started = std::time::Instant::now();
            let report = validate("{{ s | regex_search(p) }}", &context).await;
            let elapsed = started.elapsed();
            if report.issues.is_empty() {
                println!(
                    "{engine}: {pattern} over {} bytes took {elapsed:?}",
                    subject.len()
                );
                break;
            }
            println!(
                "{engine}: {pattern} refused after {elapsed:?}: {:?}",
                report.issues
            );
        }
    }
}
