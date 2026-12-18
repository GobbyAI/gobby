//! Replays Python `validate_rule` outcomes for synthetic rules. Field, code and level match
//! exactly; a message is compared only where its text is Gobby's own (ruling D1).

use gobby_workflows::rule_validation::{
    IssueCode, IssueLevel, RuleValidationReport, ValidationContext, validate_rule,
};
use serde_json::{Value, json};

use IssueCode::{Evaluation, Expression, Label, Regex, Schema, Template, Unresolved};
use IssueLevel::{Error, Warning};

/// `(field, code, level, message)`; `None` leaves a message that is not Gobby's own uncompared.
type Expected<'a> = (&'a str, IssueCode, IssueLevel, Option<&'a str>);

fn block(reason: &str) -> Value {
    json!({"type": "block", "reason": reason})
}

fn rule(when: Option<&str>, effect: Value) -> Value {
    let mut body = json!({"event": "before_tool", "effects": [effect]});
    if let Some(when) = when {
        body["when"] = json!(when);
    }
    body
}

async fn run(name: &str, definition: Value) -> RuleValidationReport {
    validate_rule(&definition, name, &ValidationContext::default()).await
}

/// Asserts a report's issues, trace and validity; see `report_matches`.
macro_rules! assert_report {
    ($($argument:expr),+ $(,)?) => {
        report_matches($($argument),+)
    };
}

fn report_matches(
    report: &RuleValidationReport,
    issues: &[Expected<'_>],
    trace: Value,
    valid: bool,
) {
    let observed: Vec<_> = report
        .issues
        .iter()
        .map(|issue| (issue.field.as_str(), issue.code, issue.level))
        .collect();
    let wanted: Vec<_> = issues
        .iter()
        .map(|(field, code, level, _)| (*field, *code, *level))
        .collect();
    assert_eq!(observed, wanted);
    for (issue, (_, _, _, message)) in report.issues.iter().zip(issues) {
        if let Some(message) = message {
            assert_eq!(issue.message, *message, "message at {}", issue.field);
        }
    }
    let rendered: Vec<_> = report
        .trace
        .iter()
        .map(|effect| json!([effect.effect_type, effect.fields]))
        .collect();
    assert_eq!(Value::Array(rendered), trace);
    assert_eq!(report.valid(), valid);
}

fn fixture_block() -> Value {
    json!([["block", {"type": "block", "reason": "fixture"}]])
}

#[tokio::test]
async fn a_valid_rule_has_no_issues_and_traces_its_effect() {
    let report = run("fixture-valid", rule(Some("True"), block("fixture"))).await;
    assert_report!(&report, &[], fixture_block(), true);
}

#[tokio::test]
async fn a_name_too_long_for_its_label_is_refused_before_anything_else() {
    let name = "x".repeat(200);
    let report = run(&name, rule(None, block("fixture"))).await;
    let message = format!("rule '{name}' makes a 205-character context label; the limit is 200");
    assert_report!(
        &report,
        &[("name", Label, Error, Some(&message))],
        json!([]),
        false,
    );
}

#[tokio::test]
async fn an_unknown_event_is_a_schema_error_at_event() {
    let definition = json!({"event": "no_such_event", "effects": [block("fixture")]});
    let report = run("fixture-schema", definition).await;
    assert_report!(&report, &[("event", Schema, Error, None)], json!([]), false);
}

#[tokio::test]
async fn an_effect_missing_a_required_field_is_a_schema_error_at_the_effect() {
    let report = run(
        "fixture-schema-effect",
        rule(None, json!({"type": "block"})),
    )
    .await;
    assert_report!(
        &report,
        &[("effects.0", Schema, Error, None)],
        json!([]),
        false,
    );
}

#[tokio::test]
async fn an_extra_effect_field_is_a_schema_error_at_that_field() {
    let effect = json!({"type": "block", "reason": "fixture", "fixture_extra": 1});
    let report = run("fixture-schema-extra", rule(None, effect)).await;
    assert_report!(
        &report,
        &[("effects.0.fixture_extra", Schema, Error, None)],
        json!([]),
        false,
    );
}

#[tokio::test]
async fn a_condition_syntax_error_is_an_expression_error() {
    let report = run("fixture-syntax", rule(Some("("), block("fixture"))).await;
    assert_report!(
        &report,
        &[("when", Expression, Error, None)],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn a_closure_rule_refuses_a_function_outside_its_vocabulary() {
    let definition = json!({
        "event": "task_close",
        "when": "fixture_missing()",
        "effects": [block("fixture")],
    });
    let report = run("fixture-closure", definition).await;
    assert_report!(
        &report,
        &[(
            "when",
            Expression,
            Error,
            Some("Function not allowed: fixture_missing"),
        )],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn an_unknown_condition_function_is_refused() {
    let report = run(
        "fixture-unknown",
        rule(Some("fixture_missing()"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[(
            "when",
            Expression,
            Error,
            Some("Function not allowed: fixture_missing"),
        )],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn a_condition_regex_helper_is_outside_the_dry_vocabulary() {
    let report = run(
        "fixture-regex",
        rule(Some("regex_search('(', 'x')"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[(
            "when",
            Expression,
            Error,
            Some("Function not allowed: regex_search"),
        )],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn a_runtime_variable_is_an_unresolved_warning() {
    let report = run(
        "fixture-runtime",
        rule(Some("fixture_flag"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[(
            "when",
            Unresolved,
            Warning,
            Some("Invalid expression: Runtime variable 'fixture_flag' is unavailable"),
        )],
        fixture_block(),
        true,
    );
}

#[tokio::test]
async fn a_context_variable_resolves_the_condition() {
    let context = ValidationContext {
        variables: json!({"fixture_flag": true}).as_object().cloned().unwrap(),
    };
    let definition = rule(Some("fixture_flag"), block("fixture"));
    let report = validate_rule(&definition, "fixture-context", &context).await;
    assert_report!(&report, &[], fixture_block(), true);
}

/// The text differs from Python's `int()` message (ruling D3); field, code and level match.
#[tokio::test]
async fn a_pure_evaluation_failure_is_an_evaluation_error() {
    let report = run(
        "fixture-pure",
        rule(Some("int('x') == 1"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[("when", Evaluation, Error, None)],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn an_effect_condition_is_checked_at_its_own_field() {
    let effect = json!({"type": "block", "reason": "fixture", "when": "("});
    let report = run("fixture-effect-when", rule(None, effect)).await;
    assert_report!(
        &report,
        &[("effects.0.when", Expression, Error, None)],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn a_recovery_condition_is_checked_at_its_own_field() {
    let effect =
        json!({"type": "block", "reason": "fixture", "recovery_when": "fixture_missing()"});
    let report = run("fixture-recovery", rule(None, effect)).await;
    assert_report!(
        &report,
        &[(
            "effects.0.recovery_when",
            Expression,
            Error,
            Some("Function not allowed: fixture_missing"),
        )],
        fixture_block(),
        false,
    );
}

#[tokio::test]
async fn a_template_calling_an_unknown_function_is_a_template_error() {
    let reason = "{{ fixture_missing() }}";
    let report = run("fixture-template-fn", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("Function not allowed: fixture_missing"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

#[tokio::test]
async fn an_undefined_template_value_is_an_unresolved_warning() {
    let reason = "{{ fixture_value }}";
    let report = run("fixture-template-undef", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[("effects.0.reason", Unresolved, Warning, None)],
        json!([["block", {"type": "block", "reason": reason}]]),
        true,
    );
}

#[tokio::test]
async fn a_template_syntax_error_is_a_template_error() {
    let reason = "{{ ( }}";
    let report = run("fixture-template-syntax", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[("effects.0.reason", Template, Error, None)],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

#[tokio::test]
async fn a_template_renders_into_the_trace() {
    let report = run("fixture-template-ok", rule(None, block("{{ 1 + 2 }}"))).await;
    assert_report!(
        &report,
        &[],
        json!([["block", {"type": "block", "reason": "3"}]]),
        true,
    );
}

#[tokio::test]
async fn a_template_macro_is_a_local_name() {
    let reason = "{% macro m() %}x{% endmacro %}{{ m() }}";
    let report = run("fixture-template-macro", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[],
        json!([["block", {"type": "block", "reason": "x"}]]),
        true,
    );
}

/// Python crashes here: `prepare()` in rule_validation.py does not catch `re.error`. The port
/// reports the bad pattern as a regex error (coordinator ruling d79ea751).
#[tokio::test]
async fn an_invalid_template_regex_is_a_regex_error() {
    let reason = r#"{{ "a" | regex_search("(") }}"#;
    let report = run("fixture-template-regex", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[("effects.0.reason", Regex, Error, None)],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Python renders "b" for this pattern; the native fallback engine accepts lookaround, so the
/// result is the same (ruling D2, re-ruled to parity).
#[tokio::test]
async fn a_lookaround_template_regex_renders_as_python_does() {
    let reason = r#"{{ "ab" | regex_search("(?<=a)b") }}"#;
    let report = run("fixture-lookaround", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[],
        json!([["block", {"type": "block", "reason": "b"}]]),
        true,
    );
}

#[tokio::test]
async fn a_helper_in_a_template_is_an_unresolved_warning() {
    let reason = "{{ tool_call_failed() }}";
    let report = run("fixture-helper", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Unresolved,
            Warning,
            Some("Helper 'tool_call_failed' requires runtime context"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        true,
    );
}

#[tokio::test]
async fn a_helper_in_a_condition_is_an_unresolved_warning() {
    let report = run(
        "fixture-helper",
        rule(Some("tool_call_failed()"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[(
            "when",
            Unresolved,
            Warning,
            Some("Invalid expression: Helper 'tool_call_failed' requires runtime context"),
        )],
        fixture_block(),
        true,
    );
}

#[tokio::test]
async fn a_set_variable_expression_is_evaluated() {
    let effect = json!({"type": "set_variable", "variable": "fixture_seen", "value": "1 + 2"});
    let report = run("fixture-set", rule(None, effect)).await;
    assert_report!(
        &report,
        &[],
        json!([["set_variable", {"type": "set_variable", "variable": "fixture_seen", "value": 3}]]),
        true,
    );
}

#[tokio::test]
async fn a_set_variable_literal_is_kept_as_text() {
    let effect = json!({"type": "set_variable", "variable": "fixture_seen", "value": "plain text"});
    let report = run("fixture-set-literal", rule(None, effect)).await;
    assert_report!(
        &report,
        &[],
        json!([["set_variable", {"type": "set_variable", "variable": "fixture_seen", "value": "plain text"}]]),
        true,
    );
}

#[tokio::test]
async fn an_unresolved_set_variable_value_is_a_warning_and_traces_null() {
    let effect =
        json!({"type": "set_variable", "variable": "fixture_seen", "value": "fixture_other + 1"});
    let report = run("fixture-set-unresolved", rule(None, effect)).await;
    assert_report!(
        &report,
        &[(
            "effects.0.value",
            Unresolved,
            Warning,
            Some("Invalid expression: Runtime variable 'fixture_other' is unavailable"),
        )],
        json!([["set_variable", {"type": "set_variable", "variable": "fixture_seen", "value": null}]]),
        true,
    );
}

#[tokio::test]
async fn a_json_string_definition_is_parsed() {
    let text = r#"{"event": "before_tool", "effects": [{"type": "block", "reason": "x"}]}"#;
    let report = run("fixture-json", Value::String(text.to_owned())).await;
    assert_report!(
        &report,
        &[],
        json!([["block", {"type": "block", "reason": "x"}]]),
        true,
    );
}

#[tokio::test]
async fn malformed_json_text_is_a_schema_error_at_definition() {
    let report = run("fixture-bad-json", Value::String("{not json".to_owned())).await;
    assert_report!(
        &report,
        &[("definition", Schema, Error, None)],
        json!([]),
        false,
    );
}

/// Jinja's StrictUndefined raises its undefined error on a method call, so Python warns.
#[tokio::test]
async fn a_method_call_on_an_undefined_template_value_is_an_unresolved_warning() {
    let reason = "{{ fixture_missing.get('k') }}";
    let report = run("fixture-undefined-method", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[("effects.0.reason", Unresolved, Warning, None)],
        json!([["block", {"type": "block", "reason": reason}]]),
        true,
    );
}

/// An undefined argument to a template helper is a warning in Python. The message is not
/// compared: Python names the helper, the native validator the undefined value (ruled
/// difference).
#[tokio::test]
async fn an_undefined_template_helper_argument_is_an_unresolved_warning() {
    let reason = "{{ schema_lease_key(fixture_missing) }}";
    let report = run("fixture-undefined-argument", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[("effects.0.reason", Unresolved, Warning, None)],
        json!([["block", {"type": "block", "reason": reason}]]),
        true,
    );
}

/// Python binds `variables` only when the caller supplies them.
#[tokio::test]
async fn variables_without_a_context_are_an_unresolved_warning() {
    let report = run(
        "fixture-no-variables",
        rule(Some("variables.get('fixture_flag')"), block("fixture")),
    )
    .await;
    assert_report!(
        &report,
        &[(
            "when",
            Unresolved,
            Warning,
            Some("Invalid expression: Runtime variable 'variables' is unavailable"),
        )],
        fixture_block(),
        true,
    );
}

/// A dry render that runs out of its work budget is refused. Python renders without a bound
/// (named difference, security ruling).
#[tokio::test]
async fn a_template_past_the_work_budget_is_refused() {
    let reason = "{% for i in range(10000) %}{% for j in range(10000) %}{% endfor %}{% endfor %}";
    let report = run("fixture-work-budget", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// A dry render that writes past the definition body limit is refused. Python renders without
/// a bound (named difference, security ruling).
#[tokio::test]
async fn a_template_past_the_output_limit_is_refused() {
    let reason = "{{ 'x' * 3000000 }}";
    let report = run("fixture-output-limit", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template output limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Python folds whitespace outside quotes before it looks for an expression marker, so a
/// multiline sum is still evaluated.
#[tokio::test]
async fn a_multiline_set_variable_expression_is_evaluated() {
    let effect = json!({"type": "set_variable", "variable": "fixture_seen", "value": "1\n+\n2"});
    let report = run("fixture-set-multiline", rule(None, effect)).await;
    assert_report!(
        &report,
        &[],
        json!([["set_variable", {"type": "set_variable", "variable": "fixture_seen", "value": 3}]]),
        true,
    );
}

/// A bad regex in a field does not hide that field's admission error, which Python also reports.
#[tokio::test]
async fn a_template_regex_error_keeps_the_admission_error() {
    let reason = r#"{{ fixture_unknown() }} {{ 'a' | regex_search('(') }}"#;
    let report = run("fixture-regex-admission", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[
            ("effects.0.reason", Regex, Error, None),
            (
                "effects.0.reason",
                Template,
                Error,
                Some("Function not allowed: fixture_unknown"),
            ),
        ],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Python renders the part before a bad regex, so an undefined value there still warns.
#[tokio::test]
async fn a_template_regex_error_keeps_an_earlier_unresolved_warning() {
    let reason = r#"{{ fixture_missing }} {{ 'a' | regex_search('(') }}"#;
    let report = run("fixture-regex-unresolved", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[
            ("effects.0.reason", Regex, Error, None),
            ("effects.0.reason", Unresolved, Warning, None),
        ],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// One output allowance covers a whole validation: each field fits alone, both together do not
/// (security ruling; Python renders without a bound).
#[tokio::test]
async fn the_output_limit_is_shared_across_a_rule() {
    let text = "{{ 'x' * 1500000 }}";
    let inject = json!({"type": "inject_context", "template": text});
    let definition = json!({"event": "before_tool", "effects": [inject, block(text)]});
    let report = run("fixture-shared-output", definition).await;
    assert_report!(
        &report,
        &[(
            "effects.1.reason",
            Template,
            Error,
            Some("template output limit exceeded"),
        )],
        json!([
            ["inject_context", {"type": "inject_context", "template": "x".repeat(1_500_000)}],
            ["block", {"type": "block", "reason": text}],
        ]),
        false,
    );
}

/// A native filter pays the render's fuel before it allocates or matches, so a large
/// intermediate that never reaches the output is still refused (security ruling; Python
/// renders without a bound).
#[tokio::test]
async fn a_native_regex_filter_pays_the_work_budget() {
    let reason = "{{ ('x' * 200000) | regex_replace('x', 'yyyyyyyyyy') | length }}";
    let report = run("fixture-regex-budget", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Each matcher call pays for the remaining subject it may scan, so a pattern that rescans the
/// rest of the subject on every call is refused while its output stays small (security ruling;
/// Python renders "0").
#[tokio::test]
async fn a_rescanning_regex_pays_for_each_call() {
    let reason = "{{ ('x' * 20000) | regex_replace('x*y|x', '') | length }}";
    let report = run("fixture-regex-rescan", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Choosing the form of a pattern with a word test reads the whole subject on every call, so
/// matches at the end of a long subject still pay for all of it (security ruling; Python
/// renders "101001").
#[tokio::test]
async fn a_word_test_pays_for_the_whole_subject_per_call() {
    let reason =
        "{{ (('é' * 100000) ~ ('a ' * 1000)) | regex_replace('\\\\ba\\\\b', '') | length }}";
    let report = run("fixture-regex-word", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// Each backtrack of the fallback engine may delegate a scan of the rest of the subject, so one
/// search pays the step limit times the subject (coordinator ruling; Python renders "").
#[tokio::test]
async fn a_fallback_search_pays_for_delegated_rescans() {
    let reason = "{{ ('x' * 5000) | regex_search('(?=x)x*y') }}";
    let report = run("fixture-regex-delegate", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// A call that may run the fallback engine pays that engine's step limit (security ruling;
/// Python renders "0").
#[tokio::test]
async fn a_fallback_regex_pays_its_step_limit_per_call() {
    let reason = "{{ ('x' * 20) | regex_replace('(?=x)x', '') | length }}";
    let report = run("fixture-regex-fallback", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// `tojson` pays for its indented text before building it (security ruling; Python renders
/// without a bound).
#[tokio::test]
async fn a_native_json_filter_pays_the_work_budget() {
    let reason = "{{ range(100) | list | tojson(100000) | length }}";
    let report = run("fixture-json-budget", rule(None, block(reason))).await;
    assert_report!(
        &report,
        &[(
            "effects.0.reason",
            Template,
            Error,
            Some("template work limit exceeded"),
        )],
        json!([["block", {"type": "block", "reason": reason}]]),
        false,
    );
}

/// A runtime render has no fuel, so the same filters still render in full there.
#[test]
fn a_runtime_render_does_not_pay_the_validation_budget() {
    let templates = gobby_workflows::templates::Templates::new();
    let rendered = templates.render(
        gobby_workflows::templates::TemplateMode::StrictWorkflow,
        "{{ range(100) | list | tojson(100000) | length }}",
        &serde_json::Map::new(),
    );
    assert_eq!(rendered.ok().as_deref(), Some("10000392"));
}

/// Naming the owner of a missing attribute needs its base evaluated. A bounded render
/// evaluates only a name and its lookups, so for any other base the message stays generic
/// (named difference: Python names the owner type).
#[tokio::test]
async fn an_undefined_attribute_of_a_computed_value_keeps_a_generic_message() {
    let reason = "{{ ('a' ~ 'b').fixture_missing }}";
    let report = run("fixture-computed-base", rule(None, block(reason))).await;
    let located: Vec<_> = report
        .issues
        .iter()
        .map(|issue| (issue.field.as_str(), issue.code, issue.level))
        .collect();
    assert_eq!(located, [("effects.0.reason", Unresolved, Warning)]);
    assert_ne!(
        report.issues[0].message,
        "'str object' has no attribute 'fixture_missing'"
    );
    assert!(report.valid());
}
