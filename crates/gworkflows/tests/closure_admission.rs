//! Static condition admission by trigger event. Python validates every condition with
//! `validate_syntax(value, set(functions))` (`rule_validation.py`), where `functions` is the
//! event's helper contract: closure events (task close, task land) get exactly the ten keys of
//! `build_closure_condition_helpers` (`closure_policy.py`), and a call to any other name is
//! "Function not allowed" (`expression_validation.py`). Ordinary events keep the rule vocabulary.
//! Synthetic conditions only; nothing here evaluates.

use gobby_workflows::condition::Condition;
use gobby_workflows::definitions::RuleTriggerEvent;
use gobby_workflows::engine::compiled::{closure_functions, condition_functions};

const CLOSURE_EVENTS: [RuleTriggerEvent; 2] =
    [RuleTriggerEvent::TaskClose, RuleTriggerEvent::TaskLand];

/// One admitted call per name in Python's closure helper contract.
const CLOSURE_CALLS: [(&str, &str); 10] = [
    ("latest_attestation", "latest_attestation('kind') == {}"),
    ("any", "any([True])"),
    ("all", "all([True])"),
    ("len", "len('a') == 1"),
    ("str", "str(1) == '1'"),
    ("int", "int('1') == 1"),
    ("bool", "bool(1)"),
    ("paths_match", "paths_match(['a'], ['a'])"),
    ("holds_capability", "holds_capability('capability')"),
    ("timestamp", "timestamp('2026-01-01T00:00:00') > 0"),
];

/// Calls outside the closure contract: general builtins Python's closure set does not register,
/// and an undeclared name.
const OUTSIDE_CLOSURE: [(&str, &str); 4] = [
    ("list", "list([1]) == [1]"),
    ("dict", "dict() == {}"),
    ("isinstance", "isinstance(1, int)"),
    ("undeclared_helper", "undeclared_helper()"),
];

fn admit(event: RuleTriggerEvent, source: &str) -> Result<(), String> {
    Condition::prepare(source, &condition_functions(event))
        .map(drop)
        .map_err(|error| format!("{error:?}"))
}

fn refused_as_disallowed(result: &Result<(), String>) -> bool {
    matches!(result, Err(refusal) if refusal.contains("function not allowed"))
}

#[test]
fn closure_vocabulary_is_exactly_the_python_contract() {
    for (name, _) in CLOSURE_CALLS {
        assert!(closure_functions(name), "{name} is a closure helper");
    }
    for (name, _) in OUTSIDE_CLOSURE {
        assert!(!closure_functions(name), "{name} is not a closure helper");
    }
}

#[test]
fn closure_events_admit_every_contract_call() {
    for event in CLOSURE_EVENTS {
        for (name, source) in CLOSURE_CALLS {
            assert_eq!(admit(event, source), Ok(()), "{event:?} admits {name}");
        }
    }
}

#[test]
fn closure_events_refuse_calls_outside_the_contract() {
    for event in CLOSURE_EVENTS {
        for (name, source) in OUTSIDE_CLOSURE {
            let result = admit(event, source);
            assert!(
                refused_as_disallowed(&result),
                "{event:?} refuses {name} as a disallowed function: {result:?}"
            );
        }
    }
}

#[test]
fn ordinary_events_keep_the_rule_vocabulary() {
    for event in [RuleTriggerEvent::BeforeTool, RuleTriggerEvent::SessionStart] {
        for source in [
            "list([1]) == [1]",
            "dict() == {}",
            "isinstance(1, int)",
            "len('a') == 1",
        ] {
            assert_eq!(admit(event, source), Ok(()), "{event:?} admits {source}");
        }
        let result = admit(event, "latest_attestation('kind') == {}");
        assert!(
            refused_as_disallowed(&result),
            "{event:?} refuses latest_attestation as a disallowed function: {result:?}"
        );
    }
}
