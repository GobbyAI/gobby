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
    Unavailable,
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
pub type HelperFixture<'a> = &'a mut dyn FnMut() -> Result<Value, HelperFailure>;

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

// Green binds each entry to the corresponding native condition export.
pub const CONDITION: ConditionDriver = ConditionDriver {
    evaluate: |_, _, _| Err(ConditionFailure::Unavailable),
    validate: |_, _| Err(ConditionFailure::Unavailable),
    normalize: |_| Err(ConditionFailure::Unavailable),
};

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
