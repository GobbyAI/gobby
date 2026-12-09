use gobby_workflows::condition::value::{self as native, truthy};
use gobby_workflows::condition::{
    self, Args, Cause, Condition, ConditionError, HelperError, HelperFuture, ParseCause, Scope,
};
use gobby_workflows::normalize::python_source::{
    DepthLimit, ExpressionAst, PythonSourceError, parse_expression,
};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseFailure {
    Syntax,
    Depth,
    Resource,
    Opaque,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeterministicCause {
    Parse(ParseFailure),
    Subset,
    Binding,
    Helper,
    Seam,
    UnavailableReader,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionFailure {
    Deterministic(DeterministicCause),
    Deadline,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperFailure {
    Exception,
    Seam,
    UnavailableReader,
    Deadline,
    Cancelled,
}

pub type ParseFixture = Option<fn() -> Result<&'static str, ParseFailure>>;
pub type HelperFixture<'a> = &'a mut (dyn FnMut() -> Result<Value, HelperFailure> + Send);

#[derive(Debug, PartialEq)]
pub struct Evaluation {
    pub value: Value,
    pub truth: bool,
}

type Evaluate = fn(&str, ParseFixture, HelperFixture<'_>) -> Result<Evaluation, ConditionFailure>;

pub struct ConditionDriver {
    pub evaluate: Evaluate,
    pub validate: fn(&str, ParseFixture) -> Result<(), ConditionFailure>,
    pub normalize: fn(&str) -> Result<String, ConditionFailure>,
}

pub const CONDITION: ConditionDriver = ConditionDriver {
    evaluate: native_evaluate,
    validate: native_validate,
    normalize: native_normalize,
};

/// The helper names the condition corpus calls.
fn is_helper(name: &str) -> bool {
    matches!(name, "has_pending_messages" | "pending_message_count")
}

/// `None` parses for real. `Some` replaces the parser: `Ok(text)` parses `text` instead, and
/// `Err` reports that refusal.
fn parser(fixture: ParseFixture) -> impl Fn(&str) -> Result<ExpressionAst, PythonSourceError> {
    move |source| match fixture {
        None => parse_expression(source),
        Some(fixture) => match fixture() {
            Ok(replacement) => parse_expression(replacement),
            Err(ParseFailure::Syntax) => Err(PythonSourceError::Syntax { reason: "fixture" }),
            Err(ParseFailure::Depth) => Err(PythonSourceError::Depth {
                limit: DepthLimit::Brackets,
            }),
            Err(ParseFailure::Resource) => Err(PythonSourceError::Resource),
            Err(ParseFailure::Opaque) => Err(PythonSourceError::OpaqueParserFailure),
        },
    }
}

// The red causes predate the native split of deterministic refusals. Value errors and the
// evaluation depth bound refuse the same way a subset violation does, so they map to Subset.
fn failure(error: ConditionError) -> ConditionFailure {
    let deterministic = match error {
        ConditionError::Deadline => return ConditionFailure::Deadline,
        ConditionError::Cancelled => return ConditionFailure::Cancelled,
        ConditionError::Deterministic(deterministic) => deterministic,
    };
    ConditionFailure::Deterministic(match deterministic.cause {
        Cause::Parse(ParseCause::Syntax | ParseCause::Unsupported) => {
            DeterministicCause::Parse(ParseFailure::Syntax)
        }
        Cause::Parse(ParseCause::Depth) => DeterministicCause::Parse(ParseFailure::Depth),
        Cause::Parse(ParseCause::Resource) => DeterministicCause::Parse(ParseFailure::Resource),
        Cause::Parse(ParseCause::Opaque) => DeterministicCause::Parse(ParseFailure::Opaque),
        Cause::Subset | Cause::Value | Cause::EvaluationDepth => DeterministicCause::Subset,
        Cause::Binding => DeterministicCause::Binding,
        Cause::Helper => DeterministicCause::Helper,
        Cause::Seam => DeterministicCause::Seam,
        Cause::UnavailableReader => DeterministicCause::UnavailableReader,
    })
}

struct FixtureScope<'h, 'a> {
    helper: &'h mut HelperFixture<'a>,
}

impl Scope for FixtureScope<'_, '_> {
    fn variable(&self, _name: &str) -> Option<native::Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'c>(&'c mut self, _name: &'c str, _args: Args) -> HelperFuture<'c> {
        let result = (self.helper)()
            .map(|value| native::Value::from_json(&value).expect("helper JSON is shallow"))
            .map_err(|failure| match failure {
                HelperFailure::Exception => HelperError::Exception,
                HelperFailure::Seam => HelperError::Seam,
                HelperFailure::UnavailableReader => HelperError::UnavailableReader,
                HelperFailure::Deadline => HelperError::Deadline,
                HelperFailure::Cancelled => HelperError::Cancelled,
            });
        Box::pin(std::future::ready(result))
    }
}

fn native_evaluate(
    source: &str,
    fixture: ParseFixture,
    mut helper: HelperFixture<'_>,
) -> Result<Evaluation, ConditionFailure> {
    let condition =
        Condition::prepare_with_parser(source, &is_helper, &parser(fixture)).map_err(failure)?;
    let mut scope = FixtureScope {
        helper: &mut helper,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    let value = runtime
        .block_on(condition.evaluate(&mut scope))
        .map_err(failure)?;
    Ok(Evaluation {
        truth: truthy(&value),
        value: value.to_json(),
    })
}

fn native_validate(source: &str, fixture: ParseFixture) -> Result<(), ConditionFailure> {
    condition::validate_with_parser(source, &is_helper, &parser(fixture)).map_err(failure)
}

fn native_normalize(source: &str) -> Result<String, ConditionFailure> {
    condition::normalize(source).map_err(failure)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Block,
    Observe,
}

pub enum MatchScope<'a> {
    Rule(&'a [Effect]),
    Effect(Effect),
}

// RULE-1B disposition fixture derived from engine/evaluation.py:619–628,
// 657–666, 717–726 and engine/templating.py:383–395. The evaluator supplies
// the truth value or typed failure. This fixture supplies only the effect scope.
pub fn condition_matches(
    source: &str,
    parser: ParseFixture,
    helper: HelperFixture<'_>,
    scope: MatchScope<'_>,
) -> Result<bool, ConditionFailure> {
    match (CONDITION.evaluate)(source, parser, helper) {
        Ok(evaluation) => Ok(evaluation.truth),
        Err(ConditionFailure::Deterministic(_)) => Ok(match scope {
            MatchScope::Rule(effects) => effects.contains(&Effect::Block),
            MatchScope::Effect(effect) => effect == Effect::Block,
        }),
        Err(failure) => Err(failure),
    }
}
