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

async fn assert_answers(helper: &str, cases: &[(&str, Option<bool>)]) {
    for &(arguments, expected) in cases {
        let source = format!("{helper}({arguments})");
        let condition =
            Condition::prepare(&source, &is_helper).expect("registered helper prepares");
        let actual = condition.evaluate(&mut ArgumentScope).await;
        let matches = match (&actual, expected) {
            (Ok(Value::Bool(value)), Some(expected)) => *value == expected,
            (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
            _ => false,
        };
        assert!(matches, "{source}: expected {expected:?}, got {actual:?}");
    }
}

#[tokio::test]
async fn provider_launch_guard_admits_shell_tools_and_reads_command_or_cmd() {
    assert_answers(
        "blocks_direct_provider_launch",
        &[
            ("'Bash', {'command': 'codex'}", Some(true)),
            (
                "tool_name='shell', tool_input={'cmd': 'claude'}",
                Some(true),
            ),
            (
                "'exec_command', {'command': '  ', 'cmd': 'codex'}",
                Some(true),
            ),
            ("'Bash', {'command': 4, 'cmd': 'codex'}", Some(true)),
            (
                "'Bash', {'command': 'codex', 'cmd': 'printf sample'}",
                Some(true),
            ),
            (
                "'Bash', {'command': 'printf sample', 'cmd': 'codex'}",
                Some(false),
            ),
            ("'Bash', {'command': 'codex --version'}", Some(false)),
            ("'Bash', {'command': 'printf codex'}", Some(false)),
            (r#"'Bash', {'command': 'printf "'}"#, Some(true)),
            ("'Read', {'command': 'codex'}", Some(false)),
            ("None, {'command': 'codex'}", Some(false)),
            ("'Bash', 'codex'", Some(false)),
            ("'Bash', {}", Some(false)),
            ("'Bash', {'command': ' ', 'cmd': 42}", Some(false)),
            ("'Bash'", None),
            ("'Bash', tool_name='Bash', tool_input={}", None),
        ],
    )
    .await;
}

#[tokio::test]
async fn environment_guard_recognizes_setters_and_preserves_data() {
    assert_answers(
        "command_sets_environment",
        &[
            ("'export SAMPLE=1', 'SAMPLE'", Some(true)),
            (
                "command='SAMPLE=1 printf sample', variable='SAMPLE'",
                Some(true),
            ),
            ("'export SAMPLED=1', 'SAMPLE'", Some(false)),
            (r#"'printf "%s" "SAMPLE=1"', 'SAMPLE'"#, Some(false)),
            (r#"'printf "%s" "${SAMPLE:=1}"', 'SAMPLE'"#, Some(true)),
            (r#""printf '%s' '${SAMPLE:=1}'", 'SAMPLE'"#, Some(false)),
            (r#"'printf "%s" "$SAMPLE"', 'SAMPLE'"#, Some(false)),
            ("'export SAMPLE', 'SAMPLE'", Some(true)),
            ("'unset SAMPLE', 'SAMPLE'", Some(false)),
            (r#"'export SAMPLE=1 "', 'SAMPLE'"#, Some(true)),
            (r#"'printf "', 'SAMPLE'"#, Some(false)),
            ("None, 'SAMPLE'", Some(false)),
            ("'  ', 'SAMPLE'", Some(false)),
            ("None, 42", Some(false)),
            ("'  ', 42", Some(false)),
            ("'export SAMPLE=1', 42", None),
            ("'export SAMPLE=1'", None),
        ],
    )
    .await;
}
