//! Containment of the authored-input validation render (#26879).
//!
//! The bounded validation render (`Templates::render_bounded`) refuses, before it starts, the
//! forms whose size no budget can follow ([`refused_form`]), and pays before it allocates for
//! the built-ins minijinja charges only after they return ([`register`]). Runtime renders carry
//! no fuel and use none of this.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};

use minijinja::machinery::ast::{BinOpKind, CallArg, Expr, Stmt, UnaryOpKind};
use minijinja::value::{Kwargs, Rest, StringInput};
use minijinja::{Environment, Error, ErrorKind, State, Value};

use super::ast::{parse_source, walk_stmt};
use super::filters::{self, PatternSource};
use super::sandbox;
use crate::matching::patterns::{self, CompiledPattern};

/// minijinja charges one fuel per 64 bytes of data (`UNITS_PER_FUEL` over `BYTE_COST`,
/// minijinja 3.1.0 `vm/fuel.rs:36-42`); the pre-checks here use the same rate.
const BYTES_PER_FUEL: usize = 64;

/// The most bytes one compiled regex program, and its lazy DFA, may take in a validation
/// render. The regex crate's default is 10 MiB; a template loop could compile one distinct
/// pattern per pass, and search work grows with the program, so the validation render holds
/// every engine to 256 KiB: room for a few Unicode classes (one `\w` takes about 50 KB), far
/// below a counted repeat of one (security 8036db5c and 0688dccd, with the measured worst
/// admitted compile and search in `docs/port/record.md`).
const PATTERN_SIZE_LIMIT: usize = 256 * 1024;

/// Fuel paid per subject byte before a search (security 8036db5c and 0688dccd). At 256 KiB the
/// worst admitted search took 176 ms with k = 4, so k is raised by that ratio to 8, which
/// admits about 12 KB of subject in one validation (measurements in `docs/port/record.md`).
const SEARCH_FUEL_PER_BYTE: u64 = 8;

/// Bytes allowed for one `str.format` field beyond its argument's text: the longest
/// fixed-point text of an `f64` (309 digits, sign and point) with room for the exponent and
/// precision forms, so a number formatted `{:f}` or `{:%}` is never undercounted.
const FORMAT_FIELD_SLACK: usize = 330;

/// How much `!r` or `!a` can grow a field's text: an escaped byte becomes at most `\xNN`.
const REPR_GROWTH: usize = 4;

/// The fixed start of every refusal of a form the validation render does not admit.
const REFUSAL_PREFIX: &str = "template form not admitted in validation: ";

const REPETITION: &str = "sequence repetition";
const CONTAINER_ITEM: &str = "non-literal container item";
const CONSTRUCTOR: &str = "non-literal constructor argument";
const ADDITION: &str = "non-literal addition";
const FILL: &str = "fill value";
const NAMESPACE_SET: &str = "namespace container assignment";
const MAPPED_DEFAULT: &str = "mapped default";
const NESTED_FIELD: &str = "nested format field";

// --- Forms refused before the render ----------------------------------------------------------

/// The first form in `source` the validation render refuses, or `None`. A source that does
/// not parse is left to the render, which reports its syntax error.
///
/// Every expression position is walked ([`walk_stmt`]). Refused: a container literal with a
/// non-literal item; `dict()` or `namespace()` with a non-literal argument; `+` unless one side
/// is a number literal or both sides are literal-valued; `*` unless it is between literals (a
/// string literal and a number literal, or two number literals); `batch` or `slice` with a
/// fill value; `map` with a default; and a namespace attribute set to a container expression.
/// With these refused, every remaining N-fold repeat of a value is bounded by the template text
/// or goes through a concatenation minijinja pays for before it builds.
pub(super) fn refused_form(source: &str) -> Option<&'static str> {
    let root = parse_source(source).ok()?;
    let mut refused = None;
    walk_stmt(&root, &mut |expr| {
        if refused.is_none() {
            refused = expression_form(expr);
        }
    });
    refused.or_else(|| namespace_form(&root))
}

/// The refusal text for `form`.
pub(super) fn refusal_text(form: &str) -> String {
    format!("{REFUSAL_PREFIX}{form}")
}

/// The error a refused form raises inside the render.
fn refusal(form: &str) -> Error {
    Error::new(ErrorKind::InvalidOperation, refusal_text(form))
}

/// The fixed refusal text a render error carries, when it is one of this module's refusals.
pub(super) fn refusal_of(error: &Error) -> Option<&str> {
    error.detail().filter(|detail| {
        error.kind() == ErrorKind::InvalidOperation && detail.starts_with(REFUSAL_PREFIX)
    })
}

fn expression_form(expr: &Expr<'_>) -> Option<&'static str> {
    match expr {
        Expr::List(node) => (!node.items.iter().all(is_literal)).then_some(CONTAINER_ITEM),
        Expr::Tuple(node) => (!node.items.iter().all(is_literal)).then_some(CONTAINER_ITEM),
        Expr::Map(node) => {
            (!node.keys.iter().chain(&node.values).all(is_literal)).then_some(CONTAINER_ITEM)
        }
        Expr::Call(node) if is_constructor(&node.expr) => {
            (!node.args.iter().all(is_literal_argument)).then_some(CONSTRUCTOR)
        }
        Expr::BinOp(node) if matches!(node.op, BinOpKind::Add) => {
            let admitted = is_number(&node.left)
                || is_number(&node.right)
                || (is_literal_valued(&node.left) && is_literal_valued(&node.right));
            (!admitted).then_some(ADDITION)
        }
        Expr::BinOp(node) if matches!(node.op, BinOpKind::Mul) => {
            let (left, right) = (&node.left, &node.right);
            let admitted = (is_string(left) && is_number(right))
                || (is_number(left) && (is_string(right) || is_number(right)));
            (!admitted).then_some(REPETITION)
        }
        Expr::Filter(node) if matches!(node.name, "batch" | "slice") => {
            let positional = node
                .args
                .iter()
                .filter(|arg| matches!(arg, CallArg::Pos(_)))
                .count();
            let filled = positional >= 2
                || node.args.iter().any(|arg| match arg {
                    CallArg::Kwarg(name, _) => *name == "fill_with",
                    CallArg::PosSplat(_) | CallArg::KwargSplat(_) => true,
                    CallArg::Pos(_) => false,
                });
            filled.then_some(FILL)
        }
        Expr::Filter(node) if node.name == "map" => {
            let defaulted = node.args.iter().any(|arg| match arg {
                CallArg::Kwarg(name, _) => *name == "default",
                CallArg::PosSplat(_) | CallArg::KwargSplat(_) => true,
                CallArg::Pos(_) => false,
            }) || matches!(
                node.args.first(),
                Some(CallArg::Pos(Expr::Const(name)))
                    if matches!(name.value.as_str(), Some("default" | "d"))
            );
            defaulted.then_some(MAPPED_DEFAULT)
        }
        _ => None,
    }
}

/// `{% set ns.attr = <container literal or constructor> %}` anywhere in the template.
fn namespace_form(stmt: &Stmt<'_>) -> Option<&'static str> {
    let body = |stmts: &[Stmt<'_>]| stmts.iter().find_map(namespace_form);
    match stmt {
        Stmt::Set(node) => {
            let container = matches!(node.expr, Expr::List(_) | Expr::Tuple(_) | Expr::Map(_))
                || matches!(&node.expr, Expr::Call(call) if is_constructor(&call.expr));
            (matches!(node.target, Expr::GetAttr(_)) && container).then_some(NAMESPACE_SET)
        }
        Stmt::Template(node) => body(&node.children),
        Stmt::ForLoop(node) => body(&node.body).or_else(|| body(&node.else_body)),
        Stmt::IfCond(node) => body(&node.true_body).or_else(|| body(&node.false_body)),
        Stmt::WithBlock(node) => body(&node.body),
        Stmt::SetBlock(node) => body(&node.body),
        Stmt::AutoEscape(node) => body(&node.body),
        Stmt::FilterBlock(node) => body(&node.body),
        Stmt::Block(node) => body(&node.body),
        Stmt::Macro(node) => body(&node.body),
        Stmt::CallBlock(node) => body(&node.macro_decl.body),
        Stmt::EmitExpr(_)
        | Stmt::EmitRaw(_)
        | Stmt::Import(_)
        | Stmt::FromImport(_)
        | Stmt::Extends(_)
        | Stmt::Include(_)
        | Stmt::Do(_) => None,
    }
}

fn is_constructor(callee: &Expr<'_>) -> bool {
    matches!(callee, Expr::Var(var) if matches!(var.id, "dict" | "namespace"))
}

fn is_literal_argument(arg: &CallArg<'_>) -> bool {
    match arg {
        CallArg::Pos(expr) | CallArg::Kwarg(_, expr) => is_literal(expr),
        CallArg::PosSplat(_) | CallArg::KwargSplat(_) => false,
    }
}

fn is_number(expr: &Expr<'_>) -> bool {
    match expr {
        Expr::Const(node) => node.value.is_number(),
        Expr::UnaryOp(node) => matches!(node.op, UnaryOpKind::Neg) && is_number(&node.expr),
        _ => false,
    }
}

fn is_string(expr: &Expr<'_>) -> bool {
    matches!(expr, Expr::Const(node) if node.value.as_str().is_some())
}

/// A constant, a negated number, or a container literal of literals.
fn is_literal(expr: &Expr<'_>) -> bool {
    match expr {
        Expr::Const(_) => true,
        Expr::UnaryOp(_) => is_number(expr),
        Expr::List(node) => node.items.iter().all(is_literal),
        Expr::Tuple(node) => node.items.iter().all(is_literal),
        Expr::Map(node) => node.keys.iter().chain(&node.values).all(is_literal),
        _ => false,
    }
}

/// A literal, an inline `if` choosing between literal-valued branches, or the sum of two
/// literal-valued operands: an expression whose size the template text fixes.
fn is_literal_valued(expr: &Expr<'_>) -> bool {
    match expr {
        Expr::IfExpr(node) => {
            is_literal_valued(&node.true_expr)
                && node.false_expr.as_ref().is_none_or(is_literal_valued)
        }
        Expr::BinOp(node) if matches!(node.op, BinOpKind::Add) => {
            is_literal_valued(&node.left) && is_literal_valued(&node.right)
        }
        _ => is_literal(expr),
    }
}

// --- Pre-checked built-ins ---------------------------------------------------------------------

/// Registers the bounded built-ins on the validation render's environment: `join`, `sum`,
/// `str.join` and `str.format` pay before they build, and the regex filters compile within
/// [`PATTERN_SIZE_LIMIT`] and pay for the compile and the search before running them.
pub(super) fn register(env: &mut Environment<'static>) {
    let search = Arc::new(BoundedPatterns::default());
    let replace = Arc::clone(&search);
    env.add_filter(
        "regex_search",
        move |state: &State, value: Value, args: Rest<Value>, kwargs: Kwargs| {
            filters::regex_search_with(&*search, state, value, args, kwargs)
        },
    );
    env.add_filter(
        "regex_replace",
        move |state: &State, value: Value, args: Rest<Value>, kwargs: Kwargs| {
            filters::regex_replace_with(&*replace, state, value, args, kwargs)
        },
    );
    env.add_filter("join", join);
    env.add_filter("sum", sum);
    env.set_unknown_method_callback(method);
}

/// Refuses as out of fuel when the render's remaining budget cannot pay for `bytes`; a render
/// without a budget (a runtime render) always passes. Like minijinja's own pre-checks
/// (`FuelTracker::ensure`, `vm/fuel.rs:96-110`), it consumes nothing: the engine charges the
/// result once it exists.
fn ensure(state: &State, bytes: usize) -> Result<(), Error> {
    if let Some((_, remaining)) = state.fuel_levels() {
        let fuel = u64::try_from(bytes.div_ceil(BYTES_PER_FUEL)).unwrap_or(u64::MAX);
        if fuel >= remaining {
            return Err(Error::from(ErrorKind::OutOfFuel));
        }
    }
    Ok(())
}

/// The bytes the render may still pay for, or `None` without a budget.
fn budget(state: &State) -> Option<usize> {
    state.fuel_levels().map(|(_, remaining)| {
        usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .saturating_mul(BYTES_PER_FUEL)
    })
}

/// Counts written bytes and stops the write once they pass `cap`, so sizing a value never
/// costs more than the budget it is checked against.
struct Count {
    bytes: usize,
    cap: usize,
}

impl fmt::Write for Count {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.bytes = self.bytes.saturating_add(text.len());
        if self.bytes > self.cap {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// The bytes of `value`'s text, or more than `cap` once it passes `cap`.
fn text_len(value: &Value, cap: usize) -> usize {
    if let Some(text) = value.as_str() {
        return text.len();
    }
    let mut count = Count { bytes: 0, cap };
    let _ = write!(count, "{value}");
    count.bytes
}

/// The items of `value`, collected once so a one-shot iterator still reaches the delegate,
/// with the bytes their text and `per_item` more each come to. `None` when the render has no
/// budget or `value` does not iterate (the delegate then reports that as before); out of fuel
/// as soon as the total passes the budget.
fn sized_items(
    state: &State,
    value: &Value,
    per_item: usize,
) -> Result<Option<(Vec<Value>, usize)>, Error> {
    let Some(cap) = budget(state) else {
        return Ok(None);
    };
    let Ok(iter) = value.try_iter() else {
        return Ok(None);
    };
    let mut items = Vec::new();
    let mut bytes = 0usize;
    for item in iter {
        bytes = bytes
            .saturating_add(text_len(&item, cap))
            .saturating_add(per_item);
        ensure(state, bytes)?;
        items.push(item);
    }
    Ok(Some((items, bytes)))
}

/// `|join`: the joined text is every item's text and a joiner between them, paid before
/// minijinja builds it (minijinja checks only a non-empty joiner, `filters.rs:787-793`).
fn join(
    state: &mut State,
    value: &Value,
    joiner: Option<StringInput<'_>>,
    attribute: Option<&str>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    let separator = joiner.as_ref().map_or(0, |joiner| joiner.as_str().len());
    match sized_items(state, value, separator)? {
        Some((items, bytes)) => {
            ensure(state, bytes)?;
            minijinja::filters::join(state, &Value::from(items), joiner, attribute, kwargs)
        }
        None => minijinja::filters::join(state, value, joiner, attribute, kwargs),
    }
}

/// `|sum` with a start that is not a number: each addition copies the text so far
/// (`ops::add` takes no state, minijinja `filters.rs:1178-1190`), so the work is the sum of
/// every intermediate, paid before the first addition. The intermediates are counted over the
/// values the additions see: each item mapped through `attribute`, undefined ones skipped. A
/// numeric start stays numeric: minijinja refuses a non-number added to a number.
fn sum(
    state: &State,
    values: Value,
    attribute: Option<&str>,
    start: Option<Value>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    let first = start
        .clone()
        .or_else(|| kwargs.peek::<Option<Value>>("start").ok().flatten());
    let (Some(first), Some(cap)) = (first, budget(state)) else {
        return minijinja::filters::sum(state, values, attribute, start, kwargs);
    };
    if first.is_number() {
        return minijinja::filters::sum(state, values, attribute, start, kwargs);
    }
    let Ok(iter) = values.try_iter() else {
        return minijinja::filters::sum(state, values, attribute, start, kwargs);
    };
    let path = attribute
        .map(str::to_owned)
        .or_else(|| kwargs.peek::<Option<String>>("attribute").ok().flatten());
    let mut items = Vec::new();
    let mut running = text_len(&first, cap);
    let mut work = 0usize;
    for item in iter {
        let added = path
            .as_deref()
            .map_or_else(|| item.clone(), |path| attribute_of(&item, path));
        if !added.is_undefined() {
            running = running.saturating_add(text_len(&added, cap));
            work = work.saturating_add(running);
            ensure(state, work)?;
        }
        items.push(item);
    }
    // Pay the copy work itself: minijinja charges only the result (`vm/mod.rs:866-871`), so a
    // loop of sums under the per-call check would otherwise copy quadratically for free
    // (security 357d31c1).
    let fuel = u64::try_from(work.div_ceil(BYTES_PER_FUEL)).unwrap_or(u64::MAX);
    state.consume_fuel(fuel)?;
    minijinja::filters::sum(state, Value::from(items), attribute, start, kwargs)
}

/// The value `|sum` adds for `item` under a dotted `path`: minijinja's `get_path_or_default`
/// (crate-private, `value/mod.rs:1993-2013`), with undefined for a missing step.
fn attribute_of(item: &Value, path: &str) -> Value {
    let mut value = item.clone();
    for part in path.split('.') {
        let step = match part.parse::<usize>() {
            Ok(index) => value.get_item_by_index(index),
            Err(_) => value.get_attr(part),
        };
        match step {
            Ok(next) => value = next,
            Err(_) => return Value::UNDEFINED,
        }
    }
    value
}

/// String methods: `str.join` pays for its items and `str.format` for every field before
/// they build; everything else goes to the sandboxed Python methods unchanged.
fn method(state: &mut State, value: &Value, name: &str, args: &[Value]) -> Result<Value, Error> {
    if let Some(text) = value.as_str() {
        match (name, args) {
            ("join", [iterable]) => {
                if let Some((items, bytes)) = sized_items(state, iterable, text.len())? {
                    ensure(state, bytes)?;
                    return sandbox::sandboxed_method(state, value, name, &[Value::from(items)]);
                }
            }
            ("format", _) => ensure(state, format_size(state, text, args)?)?,
            _ => {}
        }
    }
    sandbox::sandboxed_method(state, value, name, args)
}

/// An upper bound on `text.format(*args)`: the literal text, and for every replacement field
/// the longest argument's text (grown by `!r` or `!a`), every number its spec names (width and
/// precision) and [`FORMAT_FIELD_SLACK`]. A replacement field nested in a spec is refused: its
/// width is known only while formatting.
fn format_size(state: &State, text: &str, args: &[Value]) -> Result<usize, Error> {
    let cap = budget(state).unwrap_or(usize::MAX);
    let widest = args.iter().map(|arg| text_len(arg, cap)).max().unwrap_or(0);
    let mut bytes = 0usize;
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        bytes = bytes.saturating_add(at);
        let tail = &rest[at..];
        if tail.starts_with("{{") || tail.starts_with("}}") {
            bytes = bytes.saturating_add(1);
            rest = &tail[2..];
            continue;
        }
        if let Some(after) = tail.strip_prefix('}') {
            bytes = bytes.saturating_add(1);
            rest = after;
            continue;
        }
        let Some(end) = tail.find('}') else {
            // Unclosed: the delegate reports Python's error.
            break;
        };
        let field = &tail[1..end];
        if field.contains('{') {
            return Err(refusal(NESTED_FIELD));
        }
        let growth = if field.contains("!r") || field.contains("!a") {
            REPR_GROWTH
        } else {
            1
        };
        let spec = field.split_once(':').map_or("", |(_, spec)| spec);
        bytes = bytes
            .saturating_add(widest.saturating_mul(growth))
            .saturating_add(spec_numbers(spec))
            .saturating_add(FORMAT_FIELD_SLACK);
        rest = &tail[end + 1..];
    }
    Ok(bytes.saturating_add(rest.len()))
}

/// The sum of every run of digits in a format spec: at least its width plus its precision.
fn spec_numbers(spec: &str) -> usize {
    spec.split(|c: char| !c.is_ascii_digit())
        .filter(|run| !run.is_empty())
        .map(|run| run.parse::<usize>().unwrap_or(usize::MAX))
        .fold(0, usize::saturating_add)
}

/// The validation render's regex patterns: compiled within [`PATTERN_SIZE_LIMIT`], cached
/// for the life of one validation's environment, each distinct pattern paying for its
/// compile once.
#[derive(Default)]
struct BoundedPatterns {
    compiled: Mutex<HashMap<String, Arc<CompiledPattern>>>,
}

impl PatternSource for BoundedPatterns {
    fn compile(&self, state: &State, pattern: &str) -> Result<Arc<CompiledPattern>, Error> {
        let cached = self
            .compiled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(pattern)
            .cloned();
        if let Some(compiled) = cached {
            return Ok(compiled);
        }
        // Every program is paid at the bound before it is built: the linear attempt, and on
        // the fallback path each run check and each delegate (static d2be1af6).
        let mut declined = None;
        let mut pay = |programs: usize| {
            let fuel = PATTERN_SIZE_LIMIT
                .saturating_mul(programs)
                .div_ceil(BYTES_PER_FUEL);
            match state.consume_fuel(u64::try_from(fuel).unwrap_or(u64::MAX)) {
                Ok(()) => true,
                Err(error) => {
                    declined = Some(error);
                    false
                }
            }
        };
        let compiled = patterns::compile_bounded(pattern, PATTERN_SIZE_LIMIT, &mut pay)
            .map(Arc::new)
            .map_err(|error| {
                declined
                    .take()
                    .unwrap_or_else(|| Error::new(ErrorKind::InvalidOperation, error.to_string()))
            })?;
        self.compiled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pattern.to_owned(), Arc::clone(&compiled));
        Ok(compiled)
    }

    fn before_search(&self, state: &State, subject: usize) -> Result<(), Error> {
        let subject = u64::try_from(subject).unwrap_or(u64::MAX);
        state.consume_fuel(subject.saturating_mul(SEARCH_FUEL_PER_BYTE))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use minijinja::{Environment, ErrorKind, State, Value};

    use super::ensure;

    /// The budget of the probe renders, in fuel units.
    const PROBE_FUEL: u64 = 1_000;

    /// A request far beyond what `PROBE_FUEL` units of 64 bytes can pay for.
    const OVER_BUDGET: usize = 1024 * 1024;

    /// A request well inside the probe budget.
    const UNDER_BUDGET: usize = 64;

    /// Renders `{{ 0 | probe }}`, where the probe asks `ensure` for `bytes` and then runs its
    /// delegate, the order every bounded built-in follows, and reports whether the delegate
    /// ran alongside the render's outcome.
    fn probe(fuel: Option<u64>, bytes: usize) -> (bool, Result<String, ErrorKind>) {
        let ran = Arc::new(AtomicBool::new(false));
        let spy = Arc::clone(&ran);
        let mut env = Environment::new();
        env.set_fuel(fuel);
        env.add_filter("probe", move |state: &State, _value: Value| {
            ensure(state, bytes)?;
            spy.store(true, Ordering::SeqCst);
            Ok(Value::from("ran"))
        });
        let outcome = env
            .render_str("{{ 0 | probe }}", ())
            .map_err(|error| error.kind());
        (ran.load(Ordering::SeqCst), outcome)
    }

    #[test]
    fn an_over_budget_request_is_refused_before_the_delegate_runs() {
        let (ran, outcome) = probe(Some(PROBE_FUEL), OVER_BUDGET);
        assert!(!ran, "the delegate ran before the budget was checked");
        assert_eq!(outcome, Err(ErrorKind::OutOfFuel));
    }

    #[test]
    fn a_request_the_budget_covers_runs_the_delegate_once() {
        let (ran, outcome) = probe(Some(PROBE_FUEL), UNDER_BUDGET);
        assert!(ran);
        assert_eq!(outcome, Ok("ran".to_owned()));
    }

    #[test]
    fn a_render_without_a_budget_always_delegates() {
        let (ran, outcome) = probe(None, OVER_BUDGET);
        assert!(ran);
        assert_eq!(outcome, Ok("ran".to_owned()));
    }
}
