//! Containment of the authored-input validation render (#26879), on synthetic rules.
//!
//! Rule validation keeps parity with the Python validator (ruling: "rules must have parity"):
//! every template form Python's dry run renders is rendered here, and only the budget bounds
//! (fuel, output bytes, regex program size) refuse. Metered built-ins pay before they expand
//! (unit-tested beside the helper); minijinja's own pre-checked forms and the ambient refusals
//! are pinned. Witness sizes stay small. Containment of values whose expanded size outgrows
//! their fuel is post-port task #26989.

use gobby_workflows::rule_validation::{
    IssueCode, IssueLevel, RuleValidationReport, ValidationContext, validate_rule,
};
use serde_json::{Map, Value, json};

const WORK_LIMIT: &str = "template work limit exceeded";

/// Templated fields in the shared-budget witness: more than the 24 a flat 4,096-fuel charge per
/// regex program would allow, since the fields share one budget of 100,000.
const SHARED_FIELDS: usize = 30;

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

/// The summing loop witness: 1,000 one-byte items copy 1 + 2 + ... + 1,000, about 500 KB or
/// 7,800 fuel, per sum, within one budget of 100,000; 20 sums copy about 156,000 fuel's worth,
/// while their results charge only about 16 fuel each.
const SUMMED_LOOP_ITEMS: usize = 1_000;
const SUMMED_LOOPS: usize = 20;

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

/// Asserts every row is admitted, naming each refused row with its issues instead of stopping
/// at the first.
async fn assert_admitted_rows(rows: &[&str], context: &ValidationContext) {
    let mut refused = Vec::new();
    for reason in rows {
        let report = validate(reason, context).await;
        if !report.valid() {
            refused.push(format!("{reason}: {:?}", report.issues));
        }
    }
    assert!(refused.is_empty(), "refused:\n{}", refused.join("\n"));
}

// --- Forms Python renders are rendered ------------------------------------------------------

/// Sequence repetition renders in every expression position a template can hold.
#[tokio::test]
async fn sequence_repetition_renders_in_every_position() {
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
        // Jinja refuses a call block on a macro that never names `caller` (TypeError), so the
        // macro names it without calling it; function admission refuses only a call.
        "{% macro m() %}{{ caller is defined }}{% endmacro %}{% call m() %}{{ [0] * 3 }}{% endcall %}",
        "{% filter upper %}{{ [0] * 3 }}{% endfilter %}",
        "{{ 1 if [0] * 3 else 2 }}",
    ];
    assert_admitted_rows(&rows, &ValidationContext::default()).await;
}

/// A call block whose macro calls `caller()` never reaches the render: function admission
/// refuses `caller`, as Python's validator does (RED row amendment, readers 0688dccd and
/// f1769563).
#[tokio::test]
async fn a_caller_call_is_refused_at_function_admission() {
    let reason =
        "{% macro m() %}{{ caller() }}{% endmacro %}{% call m() %}{{ [0] * 3 }}{% endcall %}";
    let report = validate(reason, &ValidationContext::default()).await;
    assert_template_error(reason, &report, Some("Function not allowed: caller"));
}

/// A variable operand to `*` renders whatever it holds.
#[tokio::test]
async fn a_variable_operand_to_repetition_renders() {
    let context = variables(&[("xs", json!([0])), ("t", json!("a")), ("n", json!(3))]);
    let rows = [
        "{{ xs * 2 }}",
        "{{ t * 2 }}",
        "{{ 'a' * n }}",
        "{{ n * 2 }}",
    ];
    assert_admitted_rows(&rows, &context).await;
}

/// Forms that place one value in a container many times, or nest references, render as Python
/// renders them: container literals and constructors with variable items, variable addition,
/// fill values, namespace container assignment and mapped defaults in every spelling.
#[tokio::test]
async fn reference_duplicating_forms_render() {
    let context = variables(&[("s", json!("a")), ("xs", json!(["a"]))]);
    let rows = [
        "{{ [s, s] | length }}",
        "{{ (s, 1) | length }}",
        "{{ {'a': s} | length }}",
        "{{ [[s]] | length }}",
        "{% set a = [s, s, s, s] %}{% set b = [a, a, a, a] %}{{ ('' ~ b) | length }}",
        "{{ dict(a=s) | length }}",
        "{{ namespace(a=s).a }}",
        "{{ (xs + xs) | length }}",
        "{% set l2 = xs + xs %}{% set l3 = l2 + l2 %}{{ l3 | length }}",
        "{% set ns = namespace(l=['a']) %}{% for i in range(3) %}\
         {% set ns.l = ns.l + ns.l %}{% endfor %}{{ ns.l | length }}",
        "{{ (s + s) | length }}",
        "{{ xs | batch(2, s) | list | length }}",
        "{{ xs | batch(2, fill_with='a') | list | length }}",
        "{{ xs | slice(2, s) | list | length }}",
        "{{ xs | slice(2, fill_with='a') | list | length }}",
        "{% set ns = namespace(l=['a']) %}{% set ns.l = ['a', 'b'] %}{{ ns.l | length }}",
        "{% set ns = namespace(l=['a']) %}{% set ns.l = dict(a=1) %}{{ ns.l | length }}",
        "{{ range(3) | map(attribute='x') | map('default', 'a') | list }}",
        "{{ range(3) | map(attribute='x') | map('d', 'a') | list }}",
        "{{ range(3) | map(attribute='x', default='a') | list }}",
        "{{ range(3) | map(attribute='x', default=s) | list }}",
    ];
    assert_admitted_rows(&rows, &context).await;
}

/// A nested replacement field in a format spec renders; the width it produces is charged like
/// any other field width before the text is built, so a width past the budget ends in the work
/// limit.
#[tokio::test]
async fn a_nested_format_field_renders_and_pays_for_its_width() {
    let none = ValidationContext::default();
    assert_admitted_rows(&["{{ '{:{w}}'.format(1, w=3) }}"], &none).await;
    let width = LARGE_REQUEST;
    let reason = format!("{{{{ '{{:{{w}}}}'.format(1, w={width}) | length }}}}");
    assert_template_error(&reason, &validate(&reason, &none).await, Some(WORK_LIMIT));
}

/// A nested value whose text holds a brace is refused, as Python refuses it, before its braces
/// can become format markup; the refusal quotes nothing from the value (readers 892d2051).
#[tokio::test]
async fn a_nested_value_holding_a_brace_is_refused() {
    let reason = "{{ '{:{w}}'.format(1, w='}{0}{') }}";
    let report = validate(reason, &ValidationContext::default()).await;
    assert_template_error(reason, &report, None);
    let message = &report.issues[0].message;
    assert!(
        message.contains("Invalid format specifier") && !message.contains("{0}"),
        "{message}"
    );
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

/// The summing pre-check counts the values the additions see: each item's attribute, with
/// items that lack it skipped, so the same items are refused through the attribute and
/// admitted when the attribute leaves nothing to add.
#[tokio::test]
async fn summing_counts_the_mapped_values() {
    let item = json!({"t": "a".repeat(SUMMED_ITEM)});
    let summed = variables(&[("xs", Value::Array(vec![item; SUMMED_ITEMS]))]);
    for reason in [
        "{{ xs | sum('t', start='') | length }}",
        "{{ xs | sum(attribute='t', start='') | length }}",
    ] {
        assert_template_error(reason, &validate(reason, &summed).await, Some(WORK_LIMIT));
    }
    let reason = "{{ xs | sum(attribute='missing', start='') | length }}";
    assert_admitted(reason, &validate(reason, &summed).await);
}

/// The summing copy work is paid, not only checked: one sum of short items fits the budget,
/// and a loop of the same sum, each call under the per-call check, runs out of it.
#[tokio::test]
async fn summing_pays_for_its_copy_work() {
    let items = vec![json!("a"); SUMMED_LOOP_ITEMS];
    let context = variables(&[("xs", Value::Array(items))]);
    let once = "{{ xs | sum(start='') | length }}";
    assert_admitted(once, &validate(once, &context).await);
    let looped = format!(
        "{{% for i in range({SUMMED_LOOPS}) %}}{{{{ xs | sum(start='') | length }}}}{{% endfor %}}"
    );
    assert_template_error(
        &looped,
        &validate(&looped, &context).await,
        Some(WORK_LIMIT),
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
/// and on the fallback engine a lookaround or a backreference selects. Every row sits between
/// the bounded size and the regex crate's default limit (10 MiB), so only the new bound
/// refuses it: before the bound the validator admits each, and the failure lists each.
#[tokio::test]
async fn an_oversized_pattern_is_refused() {
    let none = ValidationContext::default();
    let rows = [
        "{{ 'a' | regex_search('a{20000}') }}",
        "{{ 'a' | regex_search('(?=a)a{20000}') }}",
        "{{ 'a' | regex_replace('\\\\w{50}', '') }}",
        "{{ 'a' | regex_search('(a)\\\\1a{20000}') }}",
    ];
    let admitted = admitted_of(&rows, &none, None).await;
    assert!(
        admitted.is_empty(),
        "admitted past the bounded size: {admitted:?}"
    );
}

/// The fallback pays for every program it builds before building it, so many delegates from
/// large word classes run out of the budget (static d2be1af6).
#[tokio::test]
async fn many_fallback_delegates_are_paid_for() {
    let none = ValidationContext::default();
    let reason = "{{ 'a' | regex_search('(?=a)\\\\w' * 10000) }}";
    assert_template_error(reason, &validate(reason, &none).await, Some(WORK_LIMIT));
}

/// Fallback patterns whose delegated programs fit the bound are admitted, and so is a word
/// class, which the bound leaves room for. Small programs pay for their size, not for the
/// bound, so a few or a few dozen small delegates are admitted.
#[tokio::test]
async fn a_pattern_within_the_bound_is_admitted() {
    let none = ValidationContext::default();
    assert_admitted_rows(
        &[
            "{{ 'a' | regex_search('(?=a)a{20}') }}",
            "{{ 'a' | regex_search('(a)\\\\1?a{20}') }}",
            "{{ 'a b' | regex_search('\\\\b\\\\w+\\\\b') }}",
            "{{ 'a b' | regex_search('(?<=a)\\\\s\\\\w') }}",
            "{{ 'a' | regex_search('(?=[ab])[ab]' * 3) }}",
            "{{ 'a' | regex_search('(?=a)[ab]' * 30) }}",
        ],
        &none,
    )
    .await;
}

/// A definition with many templated fields shares one budget across them, and a small pattern
/// in each field still fits its share: small programs pay for their size, not for the bound.
#[tokio::test]
async fn a_small_pattern_fits_each_share_of_a_many_field_definition() {
    // The control without a pattern shows the many-field definition is itself valid. A rule
    // holds at most one block effect, so each field is the value of its own set_variable.
    for template in ["{{ 'a' | upper }}", "{{ 'a' | regex_search('a') }}"] {
        let effects: Vec<Value> = (0..SHARED_FIELDS)
            .map(|index| {
                json!({
                    "type": "set_variable",
                    "variable": format!("fixture_share_{index}"),
                    "value": template,
                })
            })
            .collect();
        let definition = json!({"event": "before_tool", "effects": effects});
        let report = validate_rule(
            &definition,
            "fixture-containment",
            &ValidationContext::default(),
        )
        .await;
        assert!(report.valid(), "{template}: {:?}", report.issues);
    }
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

/// Measures, on each engine path, the largest counted repetition that compiles within the
/// bound: its compile time over a two-byte subject, and its search time over the longest
/// subject the budget admits, for docs/port/record.md (security conditions on the regex
/// charge).
#[tokio::test]
#[ignore = "measurement for docs/port/record.md; run explicitly"]
async fn worst_admitted_search_time() {
    let repeated = |prefix: &'static str, class: &'static str, suffix: &'static str| {
        move |count: usize| format!("{prefix}{class}*a{class}{{{count}}}{suffix}")
    };
    type PatternOf = Box<dyn Fn(usize) -> String>;
    let engines: [(&str, PatternOf); 5] = [
        ("linear", Box::new(repeated("", "[ab]", ""))),
        ("fallback", Box::new(repeated("(?=[ab])", "[ab]", ""))),
        (
            "fallback word class",
            Box::new(repeated("(?=\\w)", "\\w", "")),
        ),
        ("exact form", Box::new(repeated("", "[ab]", "\\b"))),
        // Each lookahead splits the fallback into another delegate program.
        (
            "many delegates",
            Box::new(|count| "(?=[ab])[ab]".repeat(count)),
        ),
    ];
    for (engine, pattern_of) in engines {
        let admitted = |pattern: String, pairs: usize| async move {
            let subject = "ab".repeat(pairs);
            let context = variables(&[("s", json!(subject)), ("p", json!(pattern))]);
            let started = std::time::Instant::now();
            let report = validate("{{ s | regex_search(p) }}", &context).await;
            report.issues.is_empty().then(|| started.elapsed())
        };
        // The largest admitted count over one pair, then the most pairs it admits: both
        // admissions shrink as their argument grows, so each is a bisection.
        let (mut count, mut over) = (0usize, 100_000usize);
        while count + 1 < over {
            let mid = (count + over) / 2;
            if admitted(pattern_of(mid), 1).await.is_some() {
                count = mid;
            } else {
                over = mid;
            }
        }
        let pattern = pattern_of(count);
        let compile = admitted(pattern.clone(), 1).await;
        println!("{engine}: {pattern} compiles and searches 2 bytes in {compile:?}");
        let (mut pairs, mut over) = (1usize, 64 * 1024usize);
        while pairs + 1 < over {
            let mid = (pairs + over) / 2;
            if admitted(pattern.clone(), mid).await.is_some() {
                pairs = mid;
            } else {
                over = mid;
            }
        }
        let search = admitted(pattern.clone(), pairs).await;
        println!(
            "{engine}: {pattern} over {} bytes took {search:?}",
            pairs * 2
        );
    }
}
