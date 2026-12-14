use gobby_workflows::condition::helpers::{assistant_response_matches_any, is_helper};
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};

#[derive(Default)]
struct KeywordScope {
    evaluated: Vec<String>,
}

fn admits(name: &str) -> bool {
    name == "record_pattern" || is_helper(name)
}

impl Scope for KeywordScope {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        admits(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        Box::pin(async move {
            match name {
                "record_pattern" => {
                    let [Value::Str(pattern)] = args.positional.as_slice() else {
                        panic!("expected one pattern");
                    };
                    self.evaluated.push(pattern.to_string());
                    Ok(Value::List(args.positional))
                }
                "assistant_response_matches_any" => assistant_response_matches_any("sample", &args),
                _ => panic!("unexpected helper: {name}"),
            }
        })
    }
}

async fn evaluate(source: &str, scope: &mut KeywordScope) -> Result<Value, ConditionError> {
    Condition::prepare(source, &admits)
        .expect("condition prepares")
        .evaluate(scope)
        .await
}

#[tokio::test]
async fn helper_evaluates_both_keyword_values_and_binds_the_last_one() {
    let mut scope = KeywordScope::default();
    let actual = evaluate(
        "assistant_response_matches_any(patterns=record_pattern('absent'), patterns=record_pattern('sample'))",
        &mut scope,
    )
    .await;

    assert_eq!(scope.evaluated, ["absent", "sample"]);
    assert!(
        matches!(&actual, Ok(Value::Str(found)) if found.as_ref() == "sample"),
        "{actual:?}"
    );
}

#[tokio::test]
async fn helper_rejects_a_positional_and_keyword_value_for_the_same_parameter() {
    let actual = evaluate(
        "assistant_response_matches_any(['sample'], patterns=['sample'])",
        &mut KeywordScope::default(),
    )
    .await;

    assert!(
        matches!(&actual, Err(ConditionError::Deterministic(error)) if error.cause == Cause::Helper),
        "{actual:?}"
    );
}

#[tokio::test]
async fn builtin_uses_the_last_keyword_value() {
    let actual = evaluate(
        "int('10', base=8, base=16) == 16",
        &mut KeywordScope::default(),
    )
    .await;

    assert!(matches!(&actual, Ok(Value::Bool(true))), "{actual:?}");
}

#[tokio::test]
async fn dict_keeps_the_first_position_of_an_overwritten_keyword() {
    let actual = evaluate(
        r#"str(dict(a=1, b=2, a=3)) == "{'a': 3, 'b': 2}""#,
        &mut KeywordScope::default(),
    )
    .await;

    assert!(matches!(&actual, Ok(Value::Bool(true))), "{actual:?}");
}
