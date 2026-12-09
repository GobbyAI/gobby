mod rule_1h_support;

use rule_1h_support::{
    CONDITION, ConditionFailure, DeterministicCause, Effect, HelperFailure, MatchScope,
    ParseFailure, ParseFixture, condition_matches,
};
use serde_json::{Value, json};

const READ: &str = "has_pending_messages('11111111-1111-4111-8111-111111111111')";
const SYNTAX_ERROR: &str = "(";

#[test]
fn condition_vectors_replay_equal() {
    // Negative division and remainder: synthetic-rule-1h-condition-negative-floor-div-mod.
    // Cross-kind comparisons: safe_evaluator.py:89–99, 206–217 delegates to Python.
    for (source, expected) in [
        (
            "-7 // 3 == -3 and -7 % 3 == 2 and 7 // -3 == -3 and 7 % -3 == -2",
            json!(true),
        ),
        ("-7 // 3", json!(-3)),
        ("-7 % 3", json!(2)),
        ("7 // -3", json!(-3)),
        ("7 % -3", json!(-2)),
        ("True == 1", json!(true)),
        ("'1' == 1", json!(false)),
        ("[1] == (1,)", json!(false)),
        ("'é🙂'[1]", json!("🙂")),
    ] {
        let result = (CONDITION.evaluate)(source, None, &mut unavailable_reader);
        assert_eq!(
            result.map(|evaluation| evaluation.value),
            Ok(expected),
            "{source}"
        );
    }

    let ordering = (CONDITION.evaluate)("'1' < 1", None, &mut unavailable_reader);
    assert!(
        matches!(ordering, Err(ConditionFailure::Deterministic(_))),
        "{ordering:?}"
    );

    // expression_validation.py:32–33 refuses Slice regardless of string contents.
    let slice = (CONDITION.evaluate)("'é🙂'[:1]", None, &mut unavailable_reader);
    assert_eq!(
        slice,
        Err(ConditionFailure::Deterministic(DeterministicCause::Subset))
    );
}

#[test]
fn boolean_operators_return_operands() {
    // The short-circuit-operand-values corpus twins expect zero helper requests.
    let mut reads = 0;
    let mut reader = || {
        reads += 1;
        Err(HelperFailure::Seam)
    };
    for (source, expected) in [
        (
            "'synthetic' or has_pending_messages('11111111-1111-4111-8111-111111111111')",
            json!("synthetic"),
        ),
        (
            "0 and pending_message_count('11111111-1111-4111-8111-111111111111')",
            json!(0),
        ),
        ("4 and 9", json!(9)),
        ("0 or 7", json!(7)),
    ] {
        let result = (CONDITION.evaluate)(source, None, &mut reader);
        assert_eq!(
            result.map(|evaluation| evaluation.value),
            Ok(expected),
            "{source}"
        );
    }
    assert_eq!(reads, 0);
}

#[test]
fn rejects_nodes_outside_the_subset() {
    // Static rejection follows expression_validation.py:19–49 and the plan's
    // full-tree check. Python execution can short-circuit the corpus lambda.
    let rejected = Err(ConditionFailure::Deterministic(DeterministicCause::Subset));
    for source in [
        "(True or (lambda: False)) is True",
        "True or (1 * 2)",
        "False and 'synthetic'.__class__",
        "False and unknown_helper()",
        "False and [True][0]()",
        "False and 'synthetic'.__len__()",
    ] {
        assert_eq!((CONDITION.validate)(source, None), rejected, "{source}");
        let result = (CONDITION.evaluate)(source, None, &mut unavailable_reader);
        assert_eq!(result.map(|_| ()), rejected, "{source}");
    }

    // strip is an allowed method on strings, but not on an integer receiver
    // (safe_evaluator.py:287–306).
    let result = (CONDITION.evaluate)("(42).strip()", None, &mut unavailable_reader);
    assert_eq!(result.map(|_| ()), rejected);
}

#[test]
fn errors_follow_the_per_rule_rule() {
    // Invalid source and unknown names are deterministic under safe_evaluator.py:171–179,
    // 246–263. Helper and reader causes follow the condition disposition in plan.md:12.
    for (source, fixture, cause) in [
        (
            SYNTAX_ERROR,
            HelperFailure::UnavailableReader,
            DeterministicCause::Parse(ParseFailure::Syntax),
        ),
        (
            "unbound_synthetic_name",
            HelperFailure::UnavailableReader,
            DeterministicCause::Binding,
        ),
        (READ, HelperFailure::Exception, DeterministicCause::Helper),
        (READ, HelperFailure::Seam, DeterministicCause::Seam),
        (
            READ,
            HelperFailure::UnavailableReader,
            DeterministicCause::UnavailableReader,
        ),
    ] {
        let result = (CONDITION.evaluate)(source, None, &mut || Err(fixture));
        assert_eq!(
            result,
            Err(ConditionFailure::Deterministic(cause)),
            "{source}: {fixture:?}"
        );
    }
}

#[test]
fn seam_failure_matches_block_rule() {
    assert_eq!(seam_matches(MatchScope::Rule(&[Effect::Block])), Ok(true));
}

#[test]
fn seam_failure_does_not_match_non_block_rule() {
    assert_eq!(
        seam_matches(MatchScope::Rule(&[Effect::Observe])),
        Ok(false)
    );
}

#[test]
fn seam_failure_matches_mixed_effect_rule() {
    assert_eq!(
        seam_matches(MatchScope::Rule(&[Effect::Observe, Effect::Block])),
        Ok(true)
    );
}

#[test]
fn seam_failure_obeys_effect_level_block_type() {
    assert_eq!(seam_matches(MatchScope::Effect(Effect::Observe)), Ok(false));
    assert_eq!(seam_matches(MatchScope::Effect(Effect::Block)), Ok(true));
}

#[test]
fn deadline_and_cancel_propagate() {
    // engine/templating.py:383–386 propagates deadline and query cancellation.
    for (fixture, expected) in [
        (HelperFailure::Deadline, ConditionFailure::Deadline),
        (HelperFailure::Cancelled, ConditionFailure::Cancelled),
    ] {
        for effect in [Effect::Block, Effect::Observe] {
            let result = condition_matches(
                READ,
                None,
                &mut || Err(fixture),
                MatchScope::Rule(&[effect]),
            );
            assert_eq!(result, Err(expected));
        }
    }
}

#[test]
fn evaluator_parser_errors_are_deterministic() {
    // The syntax-error corpus cases fix the block/observe outcomes. Plan.md:40
    // applies the same disposition to every reported native parser failure.
    let fixtures: [(ParseFixture, ParseFailure); 4] = [
        (None, ParseFailure::Syntax),
        (Some(|| Err(ParseFailure::Depth)), ParseFailure::Depth),
        (Some(|| Err(ParseFailure::Resource)), ParseFailure::Resource),
        (Some(|| Err(ParseFailure::Opaque)), ParseFailure::Opaque),
    ];
    let mut calls = 0;
    let mut reader = || {
        calls += 1;
        Ok(json!(true))
    };
    for (parser, cause) in fixtures {
        let source = if parser.is_some() { READ } else { SYNTAX_ERROR };
        assert_eq!(
            (CONDITION.evaluate)(source, parser, &mut reader),
            Err(ConditionFailure::Deterministic(DeterministicCause::Parse(
                cause
            ))),
        );
        for (effect, expected) in [(Effect::Block, true), (Effect::Observe, false)] {
            let result =
                condition_matches(source, parser, &mut reader, MatchScope::Rule(&[effect]));
            assert_eq!(result, Ok(expected), "{cause:?}");
        }
    }
    assert_eq!(calls, 0);
}

#[test]
fn evaluator_dual_parser_acceptance_uses_ruff_tree() {
    // Seam-driven. These inputs exercise the two dispositions without claiming
    // a real parser discrepancy. Green 3 measures both directions and records
    // observed differences under D84 and D18 (plan.md:40–41).
    let accepted: ParseFixture = Some(|| Ok("False"));
    let rejected: ParseFixture = Some(|| Err(ParseFailure::Syntax));
    let result = (CONDITION.evaluate)(SYNTAX_ERROR, accepted, &mut unavailable_reader);
    assert_eq!(result.map(|evaluation| evaluation.value), Ok(json!(false)));
    assert_eq!((CONDITION.validate)(SYNTAX_ERROR, accepted), Ok(()));
    assert_eq!(
        condition_matches(
            SYNTAX_ERROR,
            accepted,
            &mut unavailable_reader,
            MatchScope::Rule(&[Effect::Block])
        ),
        Ok(false),
    );
    assert_eq!(
        (CONDITION.evaluate)("False", rejected, &mut unavailable_reader),
        Err(ConditionFailure::Deterministic(DeterministicCause::Parse(
            ParseFailure::Syntax
        ))),
    );
}

#[test]
fn token_error_normalization_keeps_legacy_whitespace() {
    // safe_evaluator.py:134–144 falls back to split/join on TokenError.
    assert_eq!(
        (CONDITION.normalize)(" \t( 'a  b' \n "),
        Ok("( 'a b'".to_owned())
    );
    assert_eq!(
        (CONDITION.normalize)(" \t( 'a  b' ) \n "),
        Ok("( 'a  b' )".to_owned())
    );
}

#[test]
fn validate_syntax_refuses_parse_depth_and_resource() {
    // Plan.md:35,41 specifies typed refusal for parser errors and the N2 bounds.
    let fixtures: [(ParseFixture, ParseFailure); 4] = [
        (None, ParseFailure::Syntax),
        (Some(|| Err(ParseFailure::Depth)), ParseFailure::Depth),
        (Some(|| Err(ParseFailure::Resource)), ParseFailure::Resource),
        (Some(|| Err(ParseFailure::Opaque)), ParseFailure::Opaque),
    ];
    for (parser, cause) in fixtures {
        let source = if parser.is_some() {
            "True"
        } else {
            SYNTAX_ERROR
        };
        assert_eq!(
            (CONDITION.validate)(source, parser),
            Err(ConditionFailure::Deterministic(DeterministicCause::Parse(
                cause
            ))),
        );
    }

    let deep = format!("{}True{}", "(".repeat(201), ")".repeat(201));
    assert_eq!(
        (CONDITION.validate)(&deep, None),
        Err(ConditionFailure::Deterministic(DeterministicCause::Parse(
            ParseFailure::Depth
        ))),
    );
    assert_eq!((CONDITION.validate)("(True)", None), Ok(()));
}

fn unavailable_reader() -> Result<Value, HelperFailure> {
    Err(HelperFailure::UnavailableReader)
}

fn seam_matches(scope: MatchScope<'_>) -> Result<bool, ConditionFailure> {
    let mut reads = 0;
    let result = condition_matches(
        READ,
        None,
        &mut || {
            reads += 1;
            Err(HelperFailure::Seam)
        },
        scope,
    );
    assert_eq!(reads, usize::from(result.is_ok()), "{result:?}");
    result
}
