//! Uses of an unsafe attribute that Python refuses in a rule template.
//!
//! Jinja2's sandbox answers an unsafe attribute with an undefined value and raises
//! `SecurityError` where that value is used. minijinja answers the same undefined value without
//! recording why, so a rule render would go on, or end as an ordinary failure that keeps the
//! source text. This walk follows such a value through the parsed template and reports the uses
//! that raise in Python, as recorded from its engine. Every other use keeps the render's result:
//! the real attribute never reaches a native template, so this decides only whether the pass
//! stops.
//!
//! Differences from Python:
//! - A use in a branch that is not rendered is refused, and so is a template that fails for
//!   another reason and also holds such a use.
//! - Every name with two underscores at both ends counts as an unsafe attribute, whether or not
//!   the value has it, except a key its mapping holds.
//! - A mutating method or a computed name is refused only when the value or the name is known
//!   before the render. Behind a loop variable, a helper's result or a name bound more than once
//!   it stays undefined, as a missing key does. A condition that is not known beforehand carries
//!   no unsafe value on, and neither does a list, a filter's result or a helper's argument.
//! - A name bound more than once carries an unsafe value if one of its bindings does.
//! - The message names the context's containers `dict` and `list` instead of Python's read-only
//!   classes, and an owner that is not known beforehand `unknown`.

use std::collections::HashMap;

use minijinja::Value;
use minijinja::machinery::ast::{
    BinOpKind, CallArg, CompareOpKind, Expr, Filter, Macro, Stmt, UnaryOpKind,
};
use minijinja::value::ValueKind;

use super::ast::{each_stmt, parse_source, walk_expr, walk_stmt};
use super::sandbox::{py_str, refusal, unsafe_name};

/// Filters that raise when their input is an unsafe value.
const INPUT_FILTERS: &[&str] = &["dictsort", "filesizeformat", "float", "indent", "int"];
/// Filters that raise when an argument is one.
const ARGUMENT_FILTERS: &[&str] = &["indent", "sum", "truncate"];
/// Tests that raise when either side is one.
const TESTS: &[&str] = &[
    "<",
    "<=",
    ">",
    ">=",
    "divisibleby",
    "even",
    "ge",
    "greaterthan",
    "gt",
    "le",
    "lessthan",
    "lt",
    "odd",
];

/// A name the template binds itself.
#[derive(Default)]
struct Bound {
    bindings: usize,
    /// Its value, when it is bound once to a value known before the render.
    value: Option<Value>,
    /// The refusal of the unsafe value it carries.
    unsafe_value: Option<String>,
}

struct Uses<'a> {
    context: &'a Value,
    names: HashMap<&'a str, Bound>,
}

/// Python's text for the first use of an unsafe attribute in `source` that raises
/// `SecurityError` over `context`.
pub(super) fn refused_use(source: &str, context: &Value) -> Option<String> {
    let root = parse_source(source).ok()?;
    let mut uses = Uses {
        context,
        names: HashMap::new(),
    };
    let bindings = bindings(&root);
    for (target, _) in &bindings {
        walk_expr(target, &mut |expr| {
            if let Expr::Var(name) = expr {
                uses.names.entry(name.id).or_default().bindings += 1;
            }
        });
    }
    // A binding can read a name that is bound later in this list, so repeat until nothing is new.
    while bindings
        .iter()
        .fold(false, |changed, (target, value)| match (target, value) {
            (Expr::Var(name), Some(value)) => uses.bind(name.id, value) || changed,
            _ => changed,
        })
    {}
    let mut refused = None;
    walk_stmt(&root, &mut |expr| {
        if refused.is_none() {
            refused = uses.refused_at(expr);
        }
    });
    refused
}

/// Every target the template binds, with the expression it is bound to if there is one: `set`,
/// `with`, loop targets, and macro parameters with their defaults and the arguments of calls.
fn bindings<'a>(root: &'a Stmt<'a>) -> Vec<(&'a Expr<'a>, Option<&'a Expr<'a>>)> {
    let mut bindings = Vec::new();
    let mut macros: HashMap<&str, &Macro<'_>> = HashMap::new();
    each_stmt(root, &mut |stmt| match stmt {
        Stmt::Set(node) => bindings.push((&node.target, Some(&node.expr))),
        Stmt::SetBlock(node) => bindings.push((&node.target, None)),
        Stmt::ForLoop(node) => bindings.push((&node.target, None)),
        Stmt::WithBlock(node) => {
            bindings.extend(
                node.assignments
                    .iter()
                    .map(|(name, value)| (name, Some(value))),
            );
        }
        Stmt::CallBlock(node) => {
            bindings.extend(
                node.macro_decl
                    .args
                    .iter()
                    .map(|parameter| (parameter, None)),
            );
        }
        Stmt::Macro(node) => {
            macros.insert(node.name, node);
            // The defaults belong to the last parameters. One without a default is bound by a
            // call alone.
            let required = node.args.len() - node.defaults.len();
            bindings.extend(
                node.args[required..]
                    .iter()
                    .zip(node.defaults.iter().map(Some)),
            );
        }
        _ => {}
    });
    walk_stmt(root, &mut |expr| {
        let Expr::Call(call) = expr else { return };
        let Expr::Var(name) = &call.expr else { return };
        let Some(called) = macros.get(name.id) else {
            return;
        };
        for (position, argument) in call.args.iter().enumerate() {
            let bound = match argument {
                CallArg::Pos(value) => called.args.get(position).map(|name| (name, value)),
                CallArg::Kwarg(keyword, value) => called
                    .args
                    .iter()
                    .find(|name| matches!(name, Expr::Var(name) if name.id == *keyword))
                    .map(|name| (name, value)),
                CallArg::PosSplat(_) | CallArg::KwargSplat(_) => None,
            };
            bindings.extend(bound.map(|(name, value)| (name, Some(value))));
        }
    });
    bindings
}

impl<'a> Uses<'a> {
    /// Record what `value` gives `name`; whether that is new.
    fn bind(&mut self, name: &'a str, value: &Expr<'_>) -> bool {
        let (known, unsafe_value) = (self.value(value), self.unsafe_value(value));
        let bound = self.names.entry(name).or_default();
        let mut changed = false;
        if bound.bindings == 1 && bound.value.is_none() && known.is_some() {
            bound.value = known;
            changed = true;
        }
        if bound.unsafe_value.is_none() && unsafe_value.is_some() {
            bound.unsafe_value = unsafe_value;
            changed = true;
        }
        changed
    }

    /// The value of a name, a path, a constant or a concatenation, if it is known.
    fn value(&self, expr: &Expr<'_>) -> Option<Value> {
        let value = match expr {
            Expr::Var(node) => match self.names.get(node.id) {
                Some(bound) => bound.value.clone()?,
                None => self.context.get_attr(node.id).ok()?,
            },
            Expr::Const(node) => node.value.clone(),
            Expr::GetAttr(node) => self.value(&node.expr)?.get_attr(node.name).ok()?,
            Expr::GetItem(node) => self
                .value(&node.expr)?
                .get_item(&self.value(&node.subscript_expr)?)
                .ok()?,
            Expr::BinOp(node) if matches!(node.op, BinOpKind::Concat) => Value::from(format!(
                "{}{}",
                py_str(&self.value(&node.left)?),
                py_str(&self.value(&node.right)?)
            )),
            _ => return None,
        };
        (value.kind() != ValueKind::Invalid).then_some(value)
    }

    fn truth(&self, expr: &Expr<'_>) -> Option<bool> {
        if self.unsafe_value(expr).is_some() {
            return Some(false);
        }
        self.value(expr).map(|value| value.is_true())
    }

    /// The refusal of the unsafe value `expr` yields, if it yields one.
    fn unsafe_value(&self, expr: &Expr<'_>) -> Option<String> {
        let (base, name, item) = match expr {
            Expr::Var(node) => return self.names.get(node.id)?.unsafe_value.clone(),
            Expr::BinOp(node) => {
                // Read once: a chain nests on its left side, so a second read doubles per link.
                let left = self.unsafe_value(&node.left);
                let truth = left.is_none() && self.value(&node.left)?.is_true();
                return match (&node.op, truth) {
                    (BinOpKind::ScAnd, false) => left,
                    (BinOpKind::ScAnd, true) | (BinOpKind::ScOr, false) => {
                        self.unsafe_value(&node.right)
                    }
                    _ => None,
                };
            }
            Expr::IfExpr(node) => {
                return if self.truth(&node.test_expr)? {
                    self.unsafe_value(&node.true_expr)
                } else {
                    self.unsafe_value(node.false_expr.as_ref()?)
                };
            }
            Expr::GetAttr(node) => (&node.expr, Some(Value::from(node.name)), false),
            Expr::GetItem(node) => (&node.expr, self.value(&node.subscript_expr), true),
            Expr::Filter(node) if node.name == "attr" => (
                node.expr.as_ref()?,
                argument(&node.args, 0, "name").and_then(|name| self.value(name)),
                false,
            ),
            _ => return None,
        };
        // Python raises for the innermost access first.
        self.unsafe_value(base).or_else(|| {
            let name = name.as_ref()?.as_str()?;
            let owner = self.value(base);
            unsafe_name(owner.as_ref(), name, item).then(|| refusal(owner.as_ref(), name))
        })
    }

    /// The refusal of an unsafe value at a position of `expr` where Python raises.
    fn refused_at(&self, expr: &Expr<'_>) -> Option<String> {
        let either = |left, right| self.unsafe_value(left).or_else(|| self.unsafe_value(right));
        match expr {
            Expr::GetAttr(node) => self.unsafe_value(&node.expr),
            Expr::GetItem(node) => self.unsafe_value(&node.expr),
            Expr::Slice(node) => self.unsafe_value(&node.expr),
            Expr::UnaryOp(node) if matches!(node.op, UnaryOpKind::Neg) => {
                self.unsafe_value(&node.expr)
            }
            Expr::BinOp(node) => match node.op {
                BinOpKind::Lt
                | BinOpKind::Lte
                | BinOpKind::Gt
                | BinOpKind::Gte
                | BinOpKind::Add
                | BinOpKind::Sub
                | BinOpKind::Mul
                | BinOpKind::Div
                | BinOpKind::FloorDiv
                | BinOpKind::Rem
                | BinOpKind::Pow => either(&node.left, &node.right),
                BinOpKind::Eq
                | BinOpKind::Ne
                | BinOpKind::ScAnd
                | BinOpKind::ScOr
                | BinOpKind::Concat
                | BinOpKind::In => None,
            },
            Expr::Compare(node) => {
                let mut left = &node.expr;
                node.ops.iter().find_map(|op| {
                    let pair = (std::mem::replace(&mut left, &op.expr), &op.expr);
                    match op.op {
                        CompareOpKind::Lt
                        | CompareOpKind::Lte
                        | CompareOpKind::Gt
                        | CompareOpKind::Gte => either(pair.0, pair.1),
                        CompareOpKind::Eq
                        | CompareOpKind::Ne
                        | CompareOpKind::In
                        | CompareOpKind::NotIn => None,
                    }
                })
            }
            Expr::Test(node) if TESTS.contains(&node.name) => self
                .unsafe_value(&node.expr)
                .or_else(|| self.unsafe_argument(&node.args)),
            Expr::Filter(node) => {
                let input = (node.name == "attr" || INPUT_FILTERS.contains(&node.name))
                    .then(|| self.unsafe_value(node.expr.as_ref()?))
                    .flatten();
                input
                    .or_else(|| {
                        ARGUMENT_FILTERS
                            .contains(&node.name)
                            .then(|| self.unsafe_argument(&node.args))
                            .flatten()
                    })
                    .or_else(|| self.unsafe_path(node))
            }
            Expr::Call(node) => self.unsafe_value(&node.expr).or_else(|| {
                node.args.iter().find_map(|argument| match argument {
                    CallArg::KwargSplat(value) => self.unsafe_value(value),
                    _ => None,
                })
            }),
            _ => None,
        }
    }

    fn unsafe_argument(&self, args: &[CallArg<'_>]) -> Option<String> {
        args.iter().find_map(|argument| match argument {
            CallArg::Pos(value)
            | CallArg::Kwarg(_, value)
            | CallArg::PosSplat(value)
            | CallArg::KwargSplat(value) => self.unsafe_value(value),
        })
    }

    /// The refusal of an unsafe step in the attribute path a filter reads from each item. A last
    /// step raises only in the filters that add or order the values they read.
    fn unsafe_path(&self, filter: &Filter<'_>) -> Option<String> {
        let (position, raising_items) = match filter.name {
            "map" => (usize::MAX, None),
            "selectattr" | "rejectattr" => (0, None),
            "sum" => (0, Some(1)),
            "groupby" => (0, Some(2)),
            "min" | "max" => (1, Some(2)),
            "join" | "unique" => (1, None),
            "sort" => (2, None),
            _ => return None,
        };
        let paths = self.value(argument(&filter.args, position, "attribute")?)?;
        let items: Option<Vec<Value>> = filter
            .expr
            .as_ref()
            .and_then(|input| self.value(input))
            .and_then(|input| Some(input.try_iter().ok()?.take(2).collect()));
        if items.as_ref().is_some_and(Vec::is_empty) {
            return None;
        }
        let last_raises = raising_items
            .is_some_and(|needed| items.as_ref().is_none_or(|items| items.len() >= needed));
        // Only `sort` reads several paths, separated by commas.
        paths.as_str()?.split(',').find_map(|path| {
            let mut owner = items.as_ref().and_then(|items| items.first().cloned());
            let mut steps = path.split('.').peekable();
            while let Some(step) = steps.next() {
                if unsafe_name(owner.as_ref(), step, true) {
                    return (steps.peek().is_some() || last_raises)
                        .then(|| refusal(owner.as_ref(), step));
                }
                owner = owner.and_then(|owner| owner.get_attr(step).ok());
            }
            None
        })
    }
}

/// The argument at `position`, or the one passed as `name`.
fn argument<'a>(args: &'a [CallArg<'a>], position: usize, name: &str) -> Option<&'a Expr<'a>> {
    args.iter()
        .enumerate()
        .find_map(|(index, argument)| match argument {
            CallArg::Pos(value) if index == position => Some(value),
            CallArg::Kwarg(keyword, value) if *keyword == name => Some(value),
            _ => None,
        })
}
