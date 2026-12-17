//! The native condition language: normalization, admission and lazy evaluation.
//!
//! Admission checks the whole tree against the Python subset before anything runs. Evaluation
//! walks only admitted trees and reads host state through [`Scope`]. No error carries
//! expression text.

mod eval;
pub mod helpers;
mod parse;
pub mod regex_specs;
pub mod rule_queries;
pub mod value;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::normalize::python_source::{ExpressionAst, PythonSourceError, parse_expression};

pub use parse::normalize;
use value::Value;

/// Deepest admitted expression nesting, counted in parent-to-child edges. CPython 3.14.3
/// raises `RecursionError` near 499 for the same shapes; past this bound evaluation refuses.
pub const EVALUATION_DEPTH_LIMIT: u32 = 400;

/// Positional and keyword arguments passed to a host helper, in source order.
#[derive(Clone, Default)]
pub struct Args {
    pub positional: Vec<Value>,
    pub keywords: Vec<(Arc<str>, Value)>,
}

/// Counts only: keyword names come from the expression text.
impl std::fmt::Debug for Args {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Args")
            .field("positional", &self.positional.len())
            .field("keywords", &self.keywords.len())
            .finish()
    }
}

/// How a host helper failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperError {
    Exception,
    Seam,
    UnavailableReader,
    Deadline,
    Cancelled,
}

/// The future a host helper returns.
pub type HelperFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, HelperError>> + Send + 'a>>;

/// Host state an evaluation reads: variables and helper functions.
pub trait Scope: Send {
    fn variable(&self, name: &str) -> Option<Value>;
    fn has_function(&self, name: &str) -> bool;
    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a>;

    /// Opt in only when the caller's result contract includes a missing dictionary key.
    fn missing_subscript_key(&mut self, _key: &Value) {}
}

/// Why a condition failed. Only `Deadline` and `Cancelled` are not deterministic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionError {
    Deterministic(Deterministic),
    Deadline,
    Cancelled,
}

/// A deterministic refusal: the same source and inputs fail the same way every time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deterministic {
    pub cause: Cause,
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    Parse(ParseCause),
    Subset,
    Binding,
    Value,
    Helper,
    Seam,
    UnavailableReader,
    EvaluationDepth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseCause {
    Syntax,
    Unsupported,
    Opaque,
    Depth,
    Resource,
}

pub(crate) fn deterministic(cause: Cause, reason: &'static str) -> ConditionError {
    ConditionError::Deterministic(Deterministic { cause, reason })
}

/// The parser `prepare_with_parser` and `validate_with_parser` call on normalized text.
pub type Parser<'a> = &'a dyn Fn(&str) -> Result<ExpressionAst, PythonSourceError>;

/// An admitted condition, ready to evaluate any number of times. Only [`Condition::prepare`]
/// builds one, so evaluation never sees a tree admission has not checked.
pub struct Condition(Prepared);

enum Prepared {
    /// The tree, and the builtins its bare names may resolve to under its vocabulary.
    Ready(ExpressionAst, eval::NamedBuiltins),
    /// Admitted, but nested past [`EVALUATION_DEPTH_LIMIT`]; every evaluation refuses.
    TooDeep,
    /// Admitted, but a string literal holds a lone-surrogate escape, which Python keeps and a
    /// Rust string cannot; every evaluation refuses rather than compare a different value.
    Surrogate,
}

impl std::fmt::Debug for Condition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.0 {
            Prepared::Ready(..) => "Condition::Ready",
            Prepared::TooDeep => "Condition::TooDeep",
            Prepared::Surrogate => "Condition::Surrogate",
        })
    }
}

/// The function names a condition may call. A plain predicate names the host helpers, and the
/// core builtins are admitted beside them; a [`FunctionSet`] can instead admit only the names
/// it lists, as Python does for a helper contract that registers its own builtins.
pub trait Vocabulary {
    /// Whether a call to `name` is admitted.
    fn admits(&self, name: &str) -> bool;

    /// Whether the core builtins are admitted beside the names this vocabulary lists.
    fn with_builtins(&self) -> bool {
        true
    }
}

impl<F: Fn(&str) -> bool + ?Sized> Vocabulary for F {
    fn admits(&self, name: &str) -> bool {
        self(name)
    }
}

/// A named vocabulary that says whether the core builtins join it.
#[derive(Debug, Clone, Copy)]
pub struct FunctionSet {
    names: fn(&str) -> bool,
    builtins: bool,
}

impl FunctionSet {
    /// `names` beside the core builtins.
    pub const fn with_builtins(names: fn(&str) -> bool) -> Self {
        Self {
            names,
            builtins: true,
        }
    }

    /// Exactly `names`; a builtin is admitted only when `names` lists it.
    pub const fn exact(names: fn(&str) -> bool) -> Self {
        Self {
            names,
            builtins: false,
        }
    }
}

impl Vocabulary for FunctionSet {
    fn admits(&self, name: &str) -> bool {
        (self.names)(name)
    }

    fn with_builtins(&self) -> bool {
        self.builtins
    }
}

/// Admission: normalize, parse and check every branch against the subset without running it.
/// `functions` names the callable functions; see [`Vocabulary`] for the core builtins.
pub fn validate<V: Vocabulary + ?Sized>(source: &str, functions: &V) -> Result<(), ConditionError> {
    validate_with_parser(source, functions, &parse_expression)
}

#[doc(hidden)]
pub fn validate_with_parser<V: Vocabulary + ?Sized>(
    source: &str,
    functions: &V,
    parser: Parser<'_>,
) -> Result<(), ConditionError> {
    let (tree, _) = parse::parse(source, parser)?;
    parse::admit(tree.expression(), functions).map(drop)
}

impl Condition {
    pub fn prepare<V: Vocabulary + ?Sized>(
        source: &str,
        functions: &V,
    ) -> Result<Self, ConditionError> {
        Self::prepare_with_parser(source, functions, &parse_expression)
    }

    #[doc(hidden)]
    pub fn prepare_with_parser<V: Vocabulary + ?Sized>(
        source: &str,
        functions: &V,
        parser: Parser<'_>,
    ) -> Result<Self, ConditionError> {
        let (tree, surrogate) = parse::parse(source, parser)?;
        if parse::admit(tree.expression(), functions)? > EVALUATION_DEPTH_LIMIT {
            return Ok(Self(Prepared::TooDeep));
        }
        if surrogate {
            return Ok(Self(Prepared::Surrogate));
        }
        let builtins = eval::NamedBuiltins::of(functions);
        Ok(Self(Prepared::Ready(tree, builtins)))
    }

    /// Evaluate against `scope`. Helper reads happen only on branches Python would take.
    pub async fn evaluate(&self, scope: &mut (dyn Scope + Send)) -> Result<Value, ConditionError> {
        match &self.0 {
            Prepared::Ready(tree, builtins) => {
                eval::evaluate(tree.expression(), *builtins, scope).await
            }
            Prepared::TooDeep => Err(deterministic(
                Cause::EvaluationDepth,
                "expression nests past the evaluation depth limit",
            )),
            Prepared::Surrogate => Err(deterministic(
                Cause::Value,
                "string literal holds a lone surrogate",
            )),
        }
    }
}

#[cfg(test)]
impl Condition {
    fn parse_for_tests(source: &str) -> ExpressionAst {
        parse::parse(source, &parse_expression).expect("parse").0
    }
}

#[cfg(test)]
#[path = "condition/tests.rs"]
mod tests;
