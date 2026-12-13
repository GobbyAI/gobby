use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};

struct ArgumentScope;

impl Scope for ArgumentScope {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

async fn check(helper: &str, arguments: &str, expected: Option<bool>) {
    let source = format!("{helper}({arguments})");
    let condition = Condition::prepare(&source, &is_helper).expect("registered helper prepares");
    let actual = condition.evaluate(&mut ArgumentScope).await;
    let matched = match (&actual, expected) {
        (Ok(Value::Bool(value)), Some(expected)) => *value == expected,
        (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
        _ => false,
    };
    assert!(matched, "{source}: expected {expected:?}, got {actual:?}");
}

// Python returns the listed booleans and raises TypeError on the missing or excess arguments.
#[tokio::test]
async fn validation_commands_use_the_default_classifier_for_text() {
    for (arguments, expected) in [
        (r#"'pytest tests/example.py'"#, Some(true)),
        (r#"'echo ready'"#, Some(false)),
        (r#"'uv run pytest tests/example.py'"#, Some(true)),
        (r#"'echo ready && pytest tests/example.py'"#, Some(true)),
        (r#""echo 'pytest tests/example.py'""#, Some(false)),
        (r#"''"#, Some(false)),
        (r#"' \t\n'"#, Some(false)),
        (r#""pytest 'tests/example.py""#, Some(false)),
        (r#"None"#, Some(false)),
        (r#"42"#, Some(false)),
        (r#"b'pytest'"#, Some(false)),
        (r#"['pytest']"#, Some(false)),
        (r#""#, None),
        (r#"'pytest', 'pytest'"#, None),
        (r#"command='pytest tests/example.py'"#, Some(true)),
    ] {
        check("is_validation_command", arguments, expected).await;
    }
}
