//! Native condition core checks. Expected values come from CPython 3.14.3
//! (RULE-1H evidence/measure-green3-python.md) or from the cited Python lines.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;

use super::value::{Dict, Value, truthy};
use super::{
    Args, Cause, Condition, ConditionError, FunctionSet, HelperError, HelperFuture, ParseCause,
    Scope, normalize, validate,
};

fn cause(result: Result<impl std::fmt::Debug, ConditionError>) -> Option<Cause> {
    match result {
        Err(ConditionError::Deterministic(deterministic)) => Some(deterministic.cause),
        _ => None,
    }
}

#[derive(Default)]
struct TestScope {
    variables: HashMap<&'static str, Value>,
    calls: Vec<Vec<Value>>,
    answers: Vec<Result<Value, HelperError>>,
    /// Helpers never complete.
    pending: bool,
    /// Lowest stack address seen at a variable read; zero until the first read.
    deepest: Cell<usize>,
}

impl Scope for TestScope {
    fn variable(&self, name: &str) -> Option<Value> {
        let here = std::hint::black_box(0_u8);
        let here = std::ptr::from_ref(&here) as usize;
        if self.deepest.get() == 0 || here < self.deepest.get() {
            self.deepest.set(here);
        }
        self.variables.get(name).cloned()
    }

    fn has_function(&self, name: &str) -> bool {
        name == "probe"
    }

    fn call<'a>(&'a mut self, _name: &'a str, args: Args) -> HelperFuture<'a> {
        self.calls.push(args.positional);
        if self.pending {
            return Box::pin(std::future::pending());
        }
        let answer = if self.answers.is_empty() {
            Err(HelperError::Exception)
        } else {
            self.answers.remove(0)
        };
        Box::pin(std::future::ready(answer))
    }
}

fn helpers(name: &str) -> bool {
    name == "probe"
}

/// Evaluate and return the result's JSON form; `Value` has no infallible equality.
fn run(source: &str, scope: &mut TestScope) -> Result<serde_json::Value, ConditionError> {
    let condition = Condition::prepare(source, &helpers)?;
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime")
        .block_on(condition.evaluate(scope))
        .map(|value| value.to_json())
}

fn run_empty(source: &str) -> Result<serde_json::Value, ConditionError> {
    run(source, &mut TestScope::default())
}

#[test]
fn normalize_matches_python_rows() {
    let mut mismatches = Vec::new();
    for (source, expected) in [
        (" \t( 'a  b' \n ", "( 'a b'"),
        (" \t( 'a  b' ) \n ", "( 'a  b' )"),
        ("'a  b", "'a b"),
        ("[ 'a  b'", "[ 'a b'"),
        ("f\"a  b {1}\"", "f\"a b {1}\""),
        ("f\"{'a  b'}\"", "f\"{'a  b'}\""),
        ("True\u{1c}or False", "True or False"),
        ("\u{0c}'a  b'", "'a  b'"),
        ("\r'a  b'", "'a  b'"),
        ("\u{2028}'a  b'", "'a  b'"),
        ("0777 'a  b'", "0777 'a  b'"),
        ("1abc 'a  b'", "1abc 'a  b'"),
        ("$ 'a  b'", "$ 'a  b'"),
        ("? 'a  b'", "? 'a  b'"),
        ("!  'a  b'", "! 'a  b'"),
        ("1 \\ 2  'a  b'", "1 \\ 2 'a b'"),
        ("b'a  b'", "b'a  b'"),
        ("rb'a  b'", "rb'a  b'"),
        ("t\"a  b\"", "t\"a b\""),
        ("'a'  'b'", "'a' 'b'"),
        ("'''a  b\nc  d'''", "'''a  b\nc  d'''"),
        ("1 # 'a  b'", "1 # 'a b'"),
        ("\"\\N{bad}  x\"", "\"\\N{bad}  x\""),
        ("'x  y' + f\"a  b", "'x y' + f\"a b"),
        ("'x  y' + t\"a  b", "'x y' + t\"a b"),
        ("(]  'a  b'", "(] 'a  b'"),
        (")  'a  b'", ") 'a  b'"),
    ] {
        let actual = normalize(source);
        if actual.as_deref() != Ok(expected) {
            mismatches.push(format!("{source:?}: {actual:?} != {expected:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[test]
fn normalize_indentation_errors_escape() {
    // CPython measures a tab to the next multiple of 8 and again as 1; Ruff's lexer uses 2.
    let refused: Vec<_> = [
        "True\n    or False\n  or True",
        "True\n\tor False\n        or True",
        "True\n        or False\n\tor True",
    ]
    .into_iter()
    .filter(|source| cause(normalize(source)) != Some(Cause::Parse(ParseCause::Syntax)))
    .collect();
    assert!(refused.is_empty(), "not refused: {refused:?}");
    // A deeper line is an INDENT token to Python's tokenizer, never an error.
    assert_eq!(
        normalize("True\n    or False").as_deref(),
        Ok("True or False")
    );
}

#[test]
fn parser_rejections_refuse_admission() {
    // ast.parse(mode="eval") raises SyntaxError for each (measure-green3-python.md).
    for source in ["x := 1", "1__0", "0777", "\"\\N{bad}\"", "print 1"] {
        assert!(
            matches!(cause(validate(source, &helpers)), Some(Cause::Parse(_))),
            "{source}"
        );
    }
    assert_eq!(validate("1_000 == 1000", &helpers), Ok(()));

    // CPython's 4,300-digit limit: 4,301 decimal digits fail to parse, 4,300 parse.
    assert_eq!(
        cause(validate(&"1".repeat(4301), &helpers)),
        Some(Cause::Parse(ParseCause::Syntax))
    );
    assert_eq!(validate(&"1".repeat(4300), &helpers), Ok(()));
    assert_eq!(
        validate(&format!("0x{}", "f".repeat(4301)), &helpers),
        Ok(())
    );

    // CPython accepts a lone-surrogate escape; a Rust string cannot hold one, and Ruff would
    // cook it to U+FFFD, so evaluation refuses (D84). Raw and escaped backslashes are text.
    assert_eq!(validate("'\\ud800'", &helpers), Ok(()));
    assert_eq!(cause(run_empty("'\\ud800'")), Some(Cause::Value));
    assert_eq!(cause(run_empty("'a' + '\\U0000DFFF'")), Some(Cause::Value));
    assert_eq!(
        run_empty("r'\\ud800' == '\\\\ud800' and b'\\ud800' == b'\\\\ud800'"),
        Ok(json!(true))
    );
    assert_eq!(run_empty("'\\ufffd' == '\u{fffd}'"), Ok(json!(true)));
}

#[test]
fn subset_refusals_cover_every_branch() {
    for source in [
        "~1",
        "1 * 2",
        "{1}",
        "{k: 1 for k in []}",
        "f'{1}'",
        "[*[1]]",
        "probe(**{})",
        "{**{}}",
        "[x for (x, y) in []]",
        "'a'.__len__",
        "'a'.format()",
        "unknown()",
        "(lambda: 1)",
        "(x := 1)",
        "[1][0:1]",
    ] {
        assert_eq!(
            cause(validate(source, &helpers)),
            Some(Cause::Subset),
            "{source}"
        );
    }
    // Refused by the subset walk or, if Ruff flags it first, by the parser.
    assert!(cause(validate("[x async for x in []]", &helpers)).is_some());
}

#[test]
fn wide_integer_literals_convert_exactly() {
    // 0xFFFF_FFFF_FFFF_FFFF_F == 2**68 - 1 in CPython.
    assert_eq!(
        run_empty("0xFFFF_FFFF_FFFF_FFFF_F == 295147905179352825855"),
        Ok(json!(true))
    );
    assert_eq!(
        run_empty(
            "0b1_0000000000000000000000000000000000000000000000000000000000000000 == 18446744073709551616"
        ),
        Ok(json!(true))
    );
    assert_eq!(
        run_empty("10000000000000000000000000 - 1 == 9999999999999999999999999"),
        Ok(json!(true))
    );
}

/// Run `work` on a thread with `stack` bytes. Above the evaluator's red zone, far below the
/// 2 MiB tokio worker stack: any phase that grows per tree level without a guard overflows here.
fn on_stack<T: Send + 'static>(stack: usize, work: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(work)
        .expect("spawn")
        .join()
        .expect("join")
}

const SMALL_STACK: usize = 256 * 1024;

/// The whole pipeline (normalize, parse, admit, evaluate, drop) at the cap and one past it.
fn chain_results(
    shape: fn(usize) -> String,
) -> (
    Result<(), ConditionError>,
    Result<serde_json::Value, ConditionError>,
    Option<Cause>,
) {
    on_stack(SMALL_STACK, move || {
        (
            validate(&shape(401), &helpers),
            run_empty(&shape(400)),
            cause(run_empty(&shape(401))),
        )
    })
}

#[test]
fn depth_bound_negation_chain() {
    assert_eq!(
        chain_results(|n| format!("{}1", "-".repeat(n))),
        (Ok(()), Ok(json!(1)), Some(Cause::EvaluationDepth)),
    );
}

#[test]
fn depth_bound_not_chain() {
    assert_eq!(
        chain_results(|n| format!("{}1", "not ".repeat(n))),
        (Ok(()), Ok(json!(true)), Some(Cause::EvaluationDepth)),
    );
}

#[test]
fn depth_bound_sum_chain() {
    assert_eq!(
        chain_results(|n| format!("1{}", "+1".repeat(n))),
        (Ok(()), Ok(json!(401)), Some(Cause::EvaluationDepth)),
    );
}

/// The heaviest frames per tree level: nested any() over generators. Each wrapper adds two tree
/// levels (call, generator) and one bracket, so 200 wrappers around `x` sit at depth 400 and at
/// the parser's 200-bracket limit; `-x` puts the same shape one past.
fn generators(core: &str) -> String {
    let mut source = core.to_owned();
    for _ in 0..200 {
        source = format!("any({source} for x in 'a')");
    }
    source
}

#[test]
fn depth_bound_nested_generators() {
    on_stack(SMALL_STACK, || {
        let at_bound = generators("x");
        let depth =
            super::parse::admit(Condition::parse_for_tests(&at_bound).expression(), &helpers);
        assert_eq!(depth, Ok(super::EVALUATION_DEPTH_LIMIT));
        assert_eq!(run_empty(&at_bound), Ok(json!(true)));
        assert_eq!(
            cause(run_empty(&generators("-x"))),
            Some(Cause::EvaluationDepth)
        );
    });
}

#[test]
fn depth_bound_attribute_chain() {
    // The scope value nests 400 levels too; cloning and dropping it is Value's own recursion,
    // outside the evaluator's guard, so this shape keeps the 1 MiB stack.
    on_stack(1024 * 1024, || {
        let mut nested = Value::Int(1.into());
        for _ in 0..400 {
            let mut dict = Dict::new();
            dict.insert(Value::Str(Arc::from("b")), nested)
                .expect("insert");
            nested = Value::Dict(dict);
        }
        let mut scope = TestScope::default();
        scope.variables.insert("a", nested);
        let chain = |n: usize| format!("a{}", ".b".repeat(n));
        assert_eq!(run(&chain(400), &mut scope), Ok(json!(1)));
        assert_eq!(
            cause(run(&chain(401), &mut scope)),
            Some(Cause::EvaluationDepth)
        );
    });
}

#[test]
fn cancelled_evaluation_drops_at_the_cap() {
    use std::future::Future;
    use std::task::{Context, Waker};
    on_stack(SMALL_STACK, || {
        let source = format!("{}probe()", "-".repeat(399));
        let condition = Condition::prepare(&source, &helpers).expect("prepare");
        let mut scope = TestScope {
            pending: true,
            ..TestScope::default()
        };
        let mut evaluation = Box::pin(condition.evaluate(&mut scope));
        let poll = evaluation
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        assert!(poll.is_pending());
        drop(evaluation);
    });
}

/// Measured, not assumed: evaluation stack per tree level, on a stack big enough that the guard
/// never switches segments. A positive slope is what the guard exists for.
#[test]
fn evaluation_stack_grows_per_level() {
    let per_level = on_stack(8 * 1024 * 1024, || {
        let deepest = |n: usize| {
            let mut scope = TestScope::default();
            scope.variables.insert("x", Value::Int(1.into()));
            let entry = std::hint::black_box(0_u8);
            let entry = std::ptr::from_ref(&entry) as usize;
            run(&format!("{}x", "-".repeat(n)), &mut scope).expect("evaluates");
            entry - scope.deepest.get()
        };
        (deepest(100) - deepest(50)) / 50
    });
    eprintln!("evaluation stack per tree level: {per_level} bytes");
    assert!(per_level > 0);
}

#[test]
fn generators_are_lazy_and_restore_bindings() {
    // _eval_comprehension evaluates the first iterable on the first pull, so an unpulled
    // generator never reads it.
    assert_eq!(run_empty("bool(x for x in missing)"), Ok(json!(true)));

    let mut scope = TestScope {
        answers: vec![Ok(Value::Bool(false)), Ok(Value::Bool(true))],
        ..TestScope::default()
    };
    assert_eq!(
        run("any(probe(x) for x in [1, 2, 3])", &mut scope),
        Ok(json!(true))
    );
    let calls: Vec<Vec<serde_json::Value>> = scope
        .calls
        .iter()
        .map(|args| args.iter().map(Value::to_json).collect())
        .collect();
    assert_eq!(calls, vec![vec![json!(1)], vec![json!(2)]]);

    let mut scope = TestScope::default();
    scope.variables.insert("x", Value::Int(5.into()));
    assert_eq!(
        run("[x for x in [1, 2]] == [1, 2] and x == 5", &mut scope),
        Ok(json!(true))
    );
    assert_eq!(
        run("2 in (x for x in [1, 2, 3]) and x == 5", &mut scope),
        Ok(json!(true))
    );
    assert_eq!(
        run(
            "all(x > 0 for x in [1, 2]) and list(y for y in 'ab') == ['a', 'b']",
            &mut scope
        ),
        Ok(json!(true))
    );
    assert_eq!(cause(run_empty("len(x for x in [])")), Some(Cause::Value));
    assert_eq!(cause(run_empty("[(x for x in [1])]")), Some(Cause::Value));
    assert_eq!(cause(run_empty("...")), Some(Cause::Value));
}

#[tokio::test]
async fn evaluation_future_is_send_and_condition_is_shared() {
    fn send<T: Send>(value: T) -> T {
        value
    }
    fn shared<T: Send + Sync>() {}
    shared::<Condition>();
    let condition = Condition::prepare("True", &helpers).expect("prepare");
    let mut scope = TestScope::default();
    assert!(matches!(
        send(condition.evaluate(&mut scope)).await,
        Ok(Value::Bool(true))
    ));
}

#[test]
fn errors_carry_no_expression_text() {
    let sentinel = "synthetic-sentinel-7f3a";
    for source in [
        format!("'{sentinel}' < 1"),
        format!("{sentinel}_name"),
        format!("'{sentinel}'.nope()"),
        format!("({sentinel}"),
    ] {
        let error = run_empty(&source).expect_err("refused");
        assert!(!format!("{error:?}").contains(sentinel), "{source}");
    }
    let condition = Condition::prepare("'synthetic-sentinel-7f3a'", &helpers).expect("prepare");
    assert!(!format!("{condition:?}").contains(sentinel));
    let args = Args {
        positional: Vec::new(),
        keywords: vec![(
            Arc::from(sentinel),
            Value::Opaque(super::value::OpaqueKind::generator()),
        )],
    };
    assert_eq!(format!("{args:?}"), "Args { positional: 0, keywords: 1 }");
    assert!(truthy(
        &Value::Opaque(super::value::OpaqueKind::generator())
    ));
}

fn run_in(
    source: &str,
    functions: &FunctionSet,
    scope: &mut TestScope,
) -> Result<serde_json::Value, ConditionError> {
    let condition = Condition::prepare(source, functions)?;
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime")
        .block_on(condition.evaluate(scope))
        .map(|value| value.to_json())
}

fn listed(name: &str) -> bool {
    matches!(name, "len" | "str" | "isinstance" | "dict")
}

/// `safe_evaluator.py:246-263`: a bare name resolves from the context, then from the allowed
/// functions, and otherwise raises `Unknown variable`, lazily, only on a branch Python takes.
/// Rows were measured with `SafeExpressionEvaluator` over the pipeline helper set and over
/// the rule builtins.
#[test]
fn bare_builtin_names_follow_the_vocabulary() {
    let exact = FunctionSet::exact(listed);
    let empty = || TestScope::default();
    for source in ["list", "bool", "str(list)", "False or list", "[] or any"] {
        assert_eq!(
            cause(run_in(source, &exact, &mut empty())),
            Some(Cause::Binding),
            "{source}"
        );
    }
    assert_eq!(
        run_in("True or list", &exact, &mut empty()),
        Ok(json!(true))
    );
    assert_eq!(
        run_in("False and list", &exact, &mut empty()),
        Ok(json!(false))
    );
    assert_eq!(
        run_in("list if False else 1", &exact, &mut empty()),
        Ok(json!(1))
    );
    // A listed builtin resolves by name.
    assert_eq!(
        run_in("isinstance({}, dict)", &exact, &mut empty()),
        Ok(json!(true))
    );
    assert_eq!(
        run_in("str(len) == str(len)", &exact, &mut empty()),
        Ok(json!(true))
    );
    // A context variable shadows a builtin name, listed or not.
    let mut shadowed = TestScope::default();
    shadowed
        .variables
        .insert("list", Value::Str(Arc::from("a")));
    shadowed
        .variables
        .insert("dict", Value::Str(Arc::from("b")));
    assert_eq!(
        run_in("list + dict", &exact, &mut shadowed),
        Ok(json!("ab"))
    );

    // Beside the core builtins every builtin name resolves, as before.
    let rule = FunctionSet::with_builtins(helpers);
    for source in [
        "isinstance([], list)",
        "isinstance({}, dict)",
        "str(isinstance) == str(isinstance)",
        "bool(any) and bool(all) and bool(int)",
    ] {
        assert_eq!(
            run_in(source, &rule, &mut empty()),
            Ok(json!(true)),
            "{source}"
        );
        assert_eq!(run(source, &mut empty()), Ok(json!(true)), "{source}");
    }
    assert_eq!(run_in("list", &rule, &mut shadowed), Ok(json!("a")));
    assert_eq!(
        cause(run_in("missing", &rule, &mut empty())),
        Some(Cause::Binding)
    );
}

/// A host that offers every helper and answers each call `True`.
struct EveryHelper(usize);

impl Scope for EveryHelper {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, _name: &str) -> bool {
        true
    }

    fn call<'a>(&'a mut self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        self.0 += 1;
        Box::pin(std::future::ready(Ok(Value::Bool(true))))
    }
}

#[test]
fn a_registered_helper_dispatches_to_the_host_once() {
    let condition =
        Condition::prepare("has_pending_messages()", &super::helpers::is_helper).expect("prepares");
    let mut scope = EveryHelper(0);
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime")
        .block_on(condition.evaluate(&mut scope))
        .map(|value| value.to_json());
    assert_eq!((result, scope.0), (Ok(json!(true)), 1));
}
