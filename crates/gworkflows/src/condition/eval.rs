//! Lazy evaluation of admitted trees (`safe_evaluator.py:181-409`).
//!
//! Each node is one boxed future, so evaluation nests at most as deep as the admitted tree,
//! which preparation bounds; each child poll grows the stack when it runs low (`Fut`). Generator expressions stay lazy: consumers pull items one at a time,
//! and a comprehension's loop variable is set and restored as Python's generator frames do.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use num_bigint::BigInt;

use super::parse::BUILTINS;
use super::value::{
    self, Builtin, CmpOp, Dict, OpaqueKind, Value, ValueError, ValueErrorKind, truthy,
};
use super::{Args, Cause, ConditionError, HelperError, Scope, Vocabulary, deterministic};
use crate::normalize::python_source::ast::{self, Expr};

/// Stack the evaluator keeps free before polling a child node: one node's own frames, unoptimized,
/// fit well inside it.
const RED_ZONE: usize = 128 * 1024;
/// Size of each extra stack segment, allocated only when the red zone is reached.
const SEGMENT: usize = 1024 * 1024;

/// One node's evaluation. Polling it grows the stack first if needed, so nesting up to the
/// evaluation depth limit never depends on the caller's stack size or on frame sizes.
struct Fut<'a, T>(Pin<Box<dyn Future<Output = Result<T, ConditionError>> + Send + 'a>>);

impl<T> Future for Fut<'_, T> {
    type Output = Result<T, ConditionError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let node = &mut self.0;
        stacker::maybe_grow(RED_ZONE, SEGMENT, || node.as_mut().poll(cx))
    }
}

fn node<'a, T>(future: impl Future<Output = Result<T, ConditionError>> + Send + 'a) -> Fut<'a, T> {
    Fut(Box::pin(future))
}

pub(super) async fn evaluate(
    root: &Expr,
    builtins: NamedBuiltins,
    scope: &mut (dyn Scope + Send),
) -> Result<Value, ConditionError> {
    let mut eval = Eval {
        scope,
        builtins,
        locals: HashMap::new(),
    };
    Ok(settle(eval.eval(root).await?))
}

fn value_error(error: ValueError) -> ConditionError {
    let cause = match error.kind {
        ValueErrorKind::Unsupported => Cause::Subset,
        _ => Cause::Value,
    };
    deterministic(cause, error.reason)
}

fn helper_error(error: HelperError) -> ConditionError {
    match error {
        HelperError::Exception => deterministic(Cause::Helper, "helper raised"),
        HelperError::Seam => deterministic(Cause::Seam, "helper seam failed"),
        HelperError::UnavailableReader => {
            deterministic(Cause::UnavailableReader, "helper reader unavailable")
        }
        HelperError::Deadline => ConditionError::Deadline,
        HelperError::Cancelled => ConditionError::Cancelled,
    }
}

fn builtin_named(name: &str) -> Option<Builtin> {
    Some(match name {
        "len" => Builtin::Len,
        "bool" => Builtin::Bool,
        "str" => Builtin::Str,
        "int" => Builtin::Int,
        "list" => Builtin::List,
        "dict" => Builtin::Dict,
        "any" => Builtin::Any,
        "all" => Builtin::All,
        "isinstance" => Builtin::Isinstance,
        _ => return None,
    })
}

/// The builtins a bare name may resolve to, fixed when the condition is prepared. Python
/// resolves a name from its context, then from its allowed functions, and otherwise raises
/// (`safe_evaluator.py:246-263`): every core builtin joins a vocabulary that admits them, and
/// an exact vocabulary contributes only the builtins it lists.
#[derive(Clone, Copy, Debug)]
pub(super) struct NamedBuiltins(u16);

impl NamedBuiltins {
    pub(super) fn of<V: Vocabulary + ?Sized>(functions: &V) -> Self {
        let every = functions.with_builtins();
        let mut mask = 0_u16;
        for (index, name) in BUILTINS.into_iter().enumerate() {
            if every || functions.admits(name) {
                mask |= 1 << index;
            }
        }
        Self(mask)
    }

    fn resolve(self, name: &str) -> Option<Builtin> {
        let index = BUILTINS.iter().position(|builtin| *builtin == name)?;
        if self.0 & (1 << index) == 0 {
            return None;
        }
        builtin_named(name)
    }
}

/// A node's result: a value, or a generator nobody has pulled from yet.
enum Operand<'t> {
    Value(Value),
    Gen(Box<Gen<'t>>),
}

fn truth(operand: &Operand<'_>) -> bool {
    match operand {
        Operand::Value(value) => truthy(value),
        Operand::Gen(_) => true,
    }
}

/// A generator in a position that never iterates it is an opaque object, as in Python.
fn settle(operand: Operand<'_>) -> Value {
    match operand {
        Operand::Value(value) => value,
        Operand::Gen(_) => Value::Opaque(OpaqueKind::generator()),
    }
}

/// A generator stored where a later step could iterate it is refused (documented under D84).
fn escape(operand: Operand<'_>) -> Result<Value, ConditionError> {
    match operand {
        Operand::Value(value) => Ok(value),
        Operand::Gen(_) => Err(deterministic(
            Cause::Value,
            "generator stored outside a consuming call",
        )),
    }
}

fn int_literal(int: &ast::Int) -> Result<Value, ConditionError> {
    if let Some(small) = int.as_u64() {
        return Ok(Value::Int(BigInt::from(small)));
    }
    // Ruff keeps a radix literal's whole token and a decimal literal's digits
    // (ruff_python_parser parser/mod.rs:448-454).
    let text: String = int.to_string().chars().filter(|&c| c != '_').collect();
    let lower = text.to_ascii_lowercase();
    let (digits, radix) = match lower.get(..2) {
        Some("0x") => (&lower[2..], 16),
        Some("0o") => (&lower[2..], 8),
        Some("0b") => (&lower[2..], 2),
        _ => (lower.as_str(), 10),
    };
    BigInt::parse_bytes(digits.as_bytes(), radix)
        .map(Value::Int)
        .ok_or_else(|| deterministic(Cause::Value, "integer literal out of range"))
}

struct Eval<'s, 't> {
    scope: &'s mut (dyn Scope + Send + 's),
    builtins: NamedBuiltins,
    /// Comprehension bindings, which shadow scope variables while their loop runs.
    locals: HashMap<&'t str, Value>,
}

impl<'s, 't> Eval<'s, 't> {
    fn restore(&mut self, name: &'t str, saved: Option<Value>) {
        match saved {
            Some(value) => self.locals.insert(name, value),
            None => self.locals.remove(name),
        };
    }

    fn name(&self, name: &str) -> Result<Value, ConditionError> {
        match name {
            "True" | "true" => return Ok(Value::Bool(true)),
            "False" | "false" => return Ok(Value::Bool(false)),
            "None" | "none" => return Ok(Value::None),
            _ => {}
        }
        if let Some(value) = self.locals.get(name) {
            return Ok(value.clone());
        }
        if let Some(value) = self.scope.variable(name) {
            return Ok(value);
        }
        if let Some(builtin) = self.builtins.resolve(name) {
            return Ok(Value::Builtin(builtin));
        }
        if self.scope.has_function(name) {
            return Ok(Value::Helper(Arc::from(name)));
        }
        Err(deterministic(Cause::Binding, "unknown variable"))
    }

    fn eval<'a>(&'a mut self, expr: &'t Expr) -> Fut<'a, Operand<'t>> {
        node(async move {
            let value = match expr {
                Expr::BoolOp(node) => {
                    let or = node.op == ast::BoolOp::Or;
                    let mut result = Operand::Value(Value::Bool(!or));
                    for operand in &node.values {
                        result = self.eval(operand).await?;
                        if truth(&result) == or {
                            break;
                        }
                    }
                    return Ok(result);
                }
                Expr::Compare(node) => self.compare(node).await?,
                Expr::UnaryOp(node) => {
                    let operand = self.eval(&node.operand).await?;
                    match node.op {
                        ast::UnaryOp::Not => Value::Bool(!truth(&operand)),
                        ast::UnaryOp::USub => value::neg(&settle(operand)).map_err(value_error)?,
                        ast::UnaryOp::UAdd => value::pos(&settle(operand)).map_err(value_error)?,
                        ast::UnaryOp::Invert => return Err(unadmitted()),
                    }
                }
                Expr::BinOp(node) => {
                    let left = settle(self.eval(&node.left).await?);
                    let right = settle(self.eval(&node.right).await?);
                    match node.op {
                        ast::Operator::Add => value::add(&left, &right),
                        ast::Operator::Sub => value::sub(&left, &right),
                        ast::Operator::FloorDiv => value::floordiv(&left, &right),
                        ast::Operator::Mod => value::modulo(&left, &right),
                        _ => return Err(unadmitted()),
                    }
                    .map_err(value_error)?
                }
                Expr::Name(node) => self.name(node.id.as_str())?,
                Expr::StringLiteral(node) => Value::Str(Arc::from(node.value.to_str())),
                Expr::BytesLiteral(node) => {
                    Value::Bytes(node.value.bytes().collect::<Vec<u8>>().into())
                }
                Expr::NumberLiteral(node) => match &node.value {
                    ast::Number::Int(int) => int_literal(int)?,
                    ast::Number::Float(float) => Value::Float(*float),
                    ast::Number::Complex { real, imag } => Value::Complex {
                        re: *real,
                        im: *imag,
                    },
                },
                Expr::BooleanLiteral(node) => Value::Bool(node.value),
                Expr::NoneLiteral(_) => Value::None,
                Expr::EllipsisLiteral(_) => {
                    return Err(deterministic(Cause::Value, "Ellipsis has no native value"));
                }
                Expr::Call(node) => self.call(node).await?,
                Expr::Attribute(node) => {
                    let object = settle(self.eval(&node.value).await?);
                    value::attribute(&object, node.attr.as_str()).map_err(value_error)?
                }
                Expr::Subscript(node) => {
                    let object = settle(self.eval(&node.value).await?);
                    let key = settle(self.eval(&node.slice).await?);
                    value::subscript(&object, &key).map_err(|error| {
                        if error.kind == value::ValueErrorKind::KeyError {
                            self.scope.missing_subscript_key(&key);
                        }
                        value_error(error)
                    })?
                }
                Expr::List(node) => Value::List(self.elements(&node.elts).await?),
                Expr::Tuple(node) => Value::Tuple(self.elements(&node.elts).await?),
                Expr::Dict(node) => {
                    let mut dict = Dict::new();
                    for item in &node.items {
                        let Some(key) = &item.key else {
                            return Err(unadmitted());
                        };
                        let key = escape(self.eval(key).await?)?;
                        let value = escape(self.eval(&item.value).await?)?;
                        dict.insert(key, value).map_err(value_error)?;
                    }
                    Value::Dict(dict)
                }
                Expr::If(node) => {
                    let branch = if truth(&self.eval(&node.test).await?) {
                        &node.body
                    } else {
                        &node.orelse
                    };
                    return self.eval(branch).await;
                }
                Expr::Generator(node) => {
                    return Ok(Operand::Gen(Box::new(Gen::new(
                        &node.elt,
                        &node.generators,
                    ))));
                }
                Expr::ListComp(node) => {
                    let mut generator = Gen::new(&node.elt, &node.generators);
                    Value::List(self.collect(&mut generator).await?)
                }
                _ => return Err(unadmitted()),
            };
            Ok(Operand::Value(value))
        })
    }

    async fn elements(&mut self, elements: &'t [Expr]) -> Result<Vec<Value>, ConditionError> {
        let mut values = Vec::with_capacity(elements.len());
        for element in elements {
            values.push(escape(self.eval(element).await?)?);
        }
        Ok(values)
    }

    /// Pull every item, then leave the generator closed.
    async fn collect(&mut self, generator: &mut Gen<'t>) -> Result<Vec<Value>, ConditionError> {
        let mut items = Vec::new();
        while let Some(item) = generator.next(self).await? {
            items.push(item);
        }
        Ok(items)
    }

    /// `any` and `all`: stop at the first item that decides the answer.
    async fn any_all(&mut self, operand: Operand<'t>, any: bool) -> Result<Value, ConditionError> {
        match operand {
            Operand::Value(value) => {
                let items = value.into_iter_values().map_err(value_error)?;
                Ok(Value::Bool(
                    items.iter().any(|item| truthy(item) == any) == any,
                ))
            }
            Operand::Gen(mut generator) => {
                let decided = loop {
                    match generator.next(self).await {
                        Ok(Some(item)) if truthy(&item) == any => break Ok(any),
                        Ok(Some(_)) => {}
                        Ok(None) => break Ok(!any),
                        Err(error) => break Err(error),
                    }
                };
                generator.close(self);
                decided.map(Value::Bool)
            }
        }
    }

    /// `item in generator`: pull until an item is identical or equal. A matched generator stays
    /// suspended, with its binding set, until the comparison chain ends.
    async fn generator_contains(
        &mut self,
        item: &Value,
        generator: &mut Gen<'t>,
    ) -> Result<bool, ConditionError> {
        while let Some(candidate) = generator.next(self).await? {
            if value::is_identical(&candidate, item)
                || value::py_eq(&candidate, item).map_err(value_error)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn compare(&mut self, node: &'t ast::ExprCompare) -> Result<Value, ConditionError> {
        let mut held: Vec<Gen<'t>> = Vec::new();
        let result = self.compare_chain(node, &mut held).await;
        for mut generator in held.into_iter().rev() {
            generator.close(self);
        }
        result
    }

    async fn compare_chain(
        &mut self,
        node: &'t ast::ExprCompare,
        held: &mut Vec<Gen<'t>>,
    ) -> Result<Value, ConditionError> {
        // Ruff stores the left operand first, then one operand per operator.
        let Some((first, comparators)) = node.operands.split_first() else {
            return Err(unadmitted());
        };
        let mut left = settle(self.eval(first).await?);
        for (op, comparator) in node.ops.iter().zip(comparators) {
            let right = self.eval(comparator).await?;
            let (holds, right) = match (op, right) {
                (ast::CmpOp::In | ast::CmpOp::NotIn, Operand::Gen(mut generator)) => {
                    let found = self.generator_contains(&left, &mut generator).await;
                    held.push(*generator);
                    let found = found?;
                    (
                        found == (*op == ast::CmpOp::In),
                        Value::Opaque(OpaqueKind::generator()),
                    )
                }
                (op, right) => {
                    let right = settle(right);
                    (compare_values(*op, &left, &right)?, right)
                }
            };
            if !holds {
                return Ok(Value::Bool(false));
            }
            left = right;
        }
        Ok(Value::Bool(true))
    }

    async fn call(&mut self, node: &'t ast::ExprCall) -> Result<Value, ConditionError> {
        let arguments = &node.arguments;
        match &*node.func {
            Expr::Name(name) => {
                let name = name.id.as_str();
                if let Some(builtin) = builtin_named(name) {
                    return self.call_builtin(builtin, arguments).await;
                }
                if !self.scope.has_function(name) {
                    return Err(deterministic(Cause::Subset, "function not allowed"));
                }
                let args = Args {
                    positional: self.elements(&arguments.args).await?,
                    keywords: self.collect_keywords(arguments).await?,
                };
                if let Some(result) = super::helpers::arguments::call_argument_helper(name, &args) {
                    return result.map_err(helper_error);
                }
                self.scope.call(name, args).await.map_err(helper_error)
            }
            Expr::Attribute(method) => {
                // Python evaluates the receiver and positional arguments, and drops keywords
                // without evaluating them (safe_evaluator.py:296-304).
                let object = settle(self.eval(&method.value).await?);
                let mut args = Vec::with_capacity(arguments.args.len());
                for arg in &arguments.args {
                    args.push(settle(self.eval(arg).await?));
                }
                value::call_method(&object, method.attr.as_str(), args).map_err(value_error)
            }
            _ => Err(unadmitted()),
        }
    }

    async fn collect_keywords(
        &mut self,
        arguments: &'t ast::Arguments,
    ) -> Result<Vec<(Arc<str>, Value)>, ConditionError> {
        let mut keywords: Vec<(Arc<str>, Value)> = Vec::with_capacity(arguments.keywords.len());
        for keyword in &arguments.keywords {
            let Some(name) = &keyword.arg else {
                return Err(unadmitted());
            };
            let value = escape(self.eval(&keyword.value).await?)?;
            let name = name.as_str();
            // Python's keyword dict keeps the first position and the last value.
            if let Some((_, previous)) = keywords.iter_mut().find(|(key, _)| key.as_ref() == name) {
                *previous = value;
            } else {
                keywords.push((Arc::from(name), value));
            }
        }
        Ok(keywords)
    }

    async fn call_builtin(
        &mut self,
        builtin: Builtin,
        arguments: &'t ast::Arguments,
    ) -> Result<Value, ConditionError> {
        let mut positional = Vec::with_capacity(arguments.args.len());
        for arg in &arguments.args {
            positional.push(self.eval(arg).await?);
        }
        let keywords = self.collect_keywords(arguments).await?;
        let consumes = match builtin {
            Builtin::Any | Builtin::All => {
                if positional.len() != 1 || !keywords.is_empty() {
                    return Err(deterministic(Cause::Value, "builtin takes one argument"));
                }
                let operand = positional.pop().ok_or_else(unadmitted)?;
                return self.any_all(operand, builtin == Builtin::Any).await;
            }
            Builtin::List => positional.len() == 1 && keywords.is_empty(),
            Builtin::Dict => positional.len() == 1,
            _ => false,
        };
        let mut args = Vec::with_capacity(positional.len());
        for operand in positional {
            args.push(match operand {
                Operand::Gen(mut generator) if consumes => {
                    Value::List(self.collect(&mut generator).await?)
                }
                operand => settle(operand),
            });
        }
        value::call_builtin(builtin, args, keywords).map_err(value_error)
    }
}

fn compare_values(op: ast::CmpOp, left: &Value, right: &Value) -> Result<bool, ConditionError> {
    let ordered = |op| value::compare(op, left, right);
    match op {
        ast::CmpOp::Eq => value::py_eq(left, right),
        ast::CmpOp::NotEq => value::py_eq(left, right).map(|equal| !equal),
        ast::CmpOp::Lt => ordered(CmpOp::Lt),
        ast::CmpOp::LtE => ordered(CmpOp::Le),
        ast::CmpOp::Gt => ordered(CmpOp::Gt),
        ast::CmpOp::GtE => ordered(CmpOp::Ge),
        ast::CmpOp::Is => Ok(value::is_identical(left, right)),
        ast::CmpOp::IsNot => Ok(!value::is_identical(left, right)),
        ast::CmpOp::In => value::contains(left, right),
        ast::CmpOp::NotIn => value::contains(left, right).map(|found| !found),
    }
    .map_err(value_error)
}

fn unadmitted() -> ConditionError {
    deterministic(Cause::Subset, "node outside the admitted subset")
}

/// A lazy comprehension over `generators`, yielding `elt` (`_eval_comprehension`).
struct Gen<'t> {
    elt: &'t Expr,
    generators: &'t [ast::Comprehension],
    levels: Vec<Level<'t>>,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Advance,
    Done,
}

/// One running `for` clause: its items, its target name and the binding it replaced.
struct Level<'t> {
    source: Source<'t>,
    name: &'t str,
    saved: Option<Value>,
}

enum Source<'t> {
    Items(std::vec::IntoIter<Value>),
    Gen(Box<Gen<'t>>),
}

impl<'t> Gen<'t> {
    fn new(elt: &'t Expr, generators: &'t [ast::Comprehension]) -> Self {
        Self {
            elt,
            generators,
            levels: Vec::new(),
            state: State::Start,
        }
    }

    /// Restore every binding, innermost first, as the generator frames' `finally` blocks do.
    fn close(&mut self, eval: &mut Eval<'_, 't>) {
        while let Some(level) = self.levels.pop() {
            eval.restore(level.name, level.saved);
            if let Source::Gen(mut source) = level.source {
                source.close(eval);
            }
        }
        self.state = State::Done;
    }

    fn next<'a, 's>(&'a mut self, eval: &'a mut Eval<'s, 't>) -> Fut<'a, Option<Value>> {
        node(async move {
            let result = self.step(eval).await;
            if result.is_err() {
                self.close(eval);
            }
            result
        })
    }

    /// Python evaluates a clause's iterable, then saves the target's old binding.
    async fn push(&mut self, eval: &mut Eval<'_, 't>) -> Result<(), ConditionError> {
        let generators = self.generators;
        let clause = &generators[self.levels.len()];
        let Expr::Name(target) = &clause.target else {
            return Err(unadmitted());
        };
        let source = match eval.eval(&clause.iter).await? {
            Operand::Value(value) => {
                Source::Items(value.into_iter_values().map_err(value_error)?.into_iter())
            }
            Operand::Gen(generator) => Source::Gen(generator),
        };
        let name = target.id.as_str();
        let saved = eval.locals.get(name).cloned();
        self.levels.push(Level {
            source,
            name,
            saved,
        });
        Ok(())
    }

    async fn step(&mut self, eval: &mut Eval<'_, 't>) -> Result<Option<Value>, ConditionError> {
        loop {
            match self.state {
                State::Done => return Ok(None),
                State::Start => {
                    self.push(eval).await?;
                    self.state = State::Advance;
                }
                State::Advance => {
                    let Some(level) = self.levels.last_mut() else {
                        self.state = State::Done;
                        return Ok(None);
                    };
                    let name = level.name;
                    let item = match &mut level.source {
                        Source::Items(items) => items.next(),
                        Source::Gen(source) => source.next(eval).await?,
                    };
                    let Some(item) = item else {
                        if let Some(level) = self.levels.pop() {
                            eval.restore(level.name, level.saved);
                        }
                        if self.levels.is_empty() {
                            self.state = State::Done;
                            return Ok(None);
                        }
                        continue;
                    };
                    eval.locals.insert(name, item);
                    let generators = self.generators;
                    let clause = &generators[self.levels.len() - 1];
                    let mut accepted = true;
                    for condition in &clause.ifs {
                        if !truth(&eval.eval(condition).await?) {
                            accepted = false;
                            break;
                        }
                    }
                    if !accepted {
                        continue;
                    }
                    if self.levels.len() == self.generators.len() {
                        return escape(eval.eval(self.elt).await?).map(Some);
                    }
                    self.push(eval).await?;
                }
            }
        }
    }
}
