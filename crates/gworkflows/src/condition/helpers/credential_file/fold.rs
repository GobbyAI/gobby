//! The literal fold of one inline Python body (`credential_file_policy.py:33-245`):
//! `_FoldBudget`, `_literal_string`, `_literal_sequence`, `_literal_call` and the `ast.walk`
//! loop of `_interpreter_paths`. Nothing is executed; only literal concatenation, path joins,
//! formatting and the home and environment lookups fold.
//!
//! The tree is Ruff's, read in CPython's shapes: adjacent f-string literal text (an
//! `f"{x=}"` debug text included) is one `Constant`, a format spec is its own `JoinedStr`, and
//! a t-string's literal text is folded where the walk reaches it. Every length is counted in
//! characters, as Python counts them.

use std::collections::{HashMap, VecDeque};
use std::sync::LazyLock;

use regex::Regex;

use crate::condition::helpers::read_path_patterns::HostEnvironment;
use crate::normalize::paths::join;
use crate::normalize::python_source::ModuleAst;
use crate::normalize::python_source::ast::visitor::{Visitor, walk_expr, walk_stmt};
use crate::normalize::python_source::ast::{
    self, Expr, InterpolatedElement, InterpolatedStringElement, InterpolatedStringFormatSpec,
    Operator, Stmt,
};

/// `_FOLD_LIMIT`: the most characters one folded value may hold.
pub(super) const FOLD_LIMIT: usize = 65_536;
/// `_FOLD_TOTAL_LIMIT`: the most characters one body's folded values may hold together.
pub(super) const FOLD_TOTAL_LIMIT: usize = 4 * FOLD_LIMIT;

/// Stack kept free before folding a child node, as the evaluator keeps it.
const RED_ZONE: usize = 128 * 1024;
/// Size of each extra stack segment, allocated only when the red zone is reached.
const SEGMENT: usize = 1024 * 1024;

/// `_FoldLimitExceeded`: a fold outgrew a limit. It carries no source or length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoldLimitExceeded;

type Fold<T> = Result<T, FoldLimitExceeded>;

/// `_charge`.
fn charge(length: usize, limit: usize) -> Fold<()> {
    if length > limit {
        Err(FoldLimitExceeded)
    } else {
        Ok(())
    }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `re.sub(r"\{(\d*)\}", ...)` fields of a `str.format` receiver.
static FORMAT_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{(\p{Nd}*)\}").expect("format field pattern compiles"));

static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").expect("decimal digit pattern compiles"));

fn decimal(ch: char) -> bool {
    let mut buffer = [0; 4];
    DECIMAL.is_match(ch.encode_utf8(&mut buffer))
}

/// A decimal digit's value. Unicode encodes each run of decimal digits contiguously from 0 to
/// 9, so a digit's value is its offset into its run of digits, modulo ten.
fn digit_value(ch: char) -> usize {
    let mut offset = 0;
    let mut code = u32::from(ch);
    while let Some(previous) = code.checked_sub(1).and_then(char::from_u32) {
        if !decimal(previous) {
            break;
        }
        offset += 1;
        code -= 1;
    }
    offset % 10
}

/// `int(digits)` for a field index; `None` when it cannot index any argument list.
fn field_index(digits: &str) -> Option<usize> {
    digits.chars().try_fold(0usize, |value, ch| {
        value.checked_mul(10)?.checked_add(digit_value(ch))
    })
}

/// A piece of a `JoinedStr` or `TemplateStr`: merged literal text, or an interpolation.
pub(in crate::condition::helpers) enum Piece<'a> {
    Text(String),
    Value(&'a InterpolatedElement),
}

/// CPython's `values` for interpolated string elements: adjacent literal text, a debug text
/// included, merged into one piece; empty text dropped.
pub(in crate::condition::helpers) fn pieces<'a>(
    elements: impl IntoIterator<Item = &'a InterpolatedStringElement>,
) -> Vec<Piece<'a>> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    for element in elements {
        match element {
            InterpolatedStringElement::Literal(literal) => text.push_str(&literal.value),
            InterpolatedStringElement::Interpolation(interpolation) => {
                if let Some(debug) = &interpolation.debug_text {
                    text.push_str(debug.as_str());
                }
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                pieces.push(Piece::Value(interpolation));
            }
        }
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    pieces
}

/// The pieces of an f-string expression, its plain string parts merged in.
pub(in crate::condition::helpers) fn fstring_pieces(fstring: &ast::ExprFString) -> Vec<Piece<'_>> {
    let mut merged: Vec<Piece<'_>> = Vec::new();
    for part in fstring.value.iter() {
        let next = match part {
            ast::FStringPartRef::Literal(literal) => vec![Piece::Text(literal.value.to_string())],
            ast::FStringPartRef::FString(fstring) => pieces(fstring.elements.iter()),
        };
        for piece in next {
            match (merged.last_mut(), piece) {
                (Some(Piece::Text(text)), Piece::Text(more)) => text.push_str(&more),
                (_, Piece::Text(more)) if more.is_empty() => {}
                (_, piece) => merged.push(piece),
            }
        }
    }
    merged
}

pub(in crate::condition::helpers) fn tstring_pieces(tstring: &ast::ExprTString) -> Vec<Piece<'_>> {
    pieces(tstring.value.elements())
}

/// One body's fold: each node folds once, and each value is charged as it is made.
pub(super) struct Budget<'e> {
    environment: &'e HostEnvironment,
    total: usize,
    folded: HashMap<usize, Option<String>>,
    specs: HashMap<usize, Option<String>>,
}

impl<'e> Budget<'e> {
    pub(super) fn new(environment: &'e HostEnvironment) -> Self {
        Self {
            environment,
            total: 0,
            folded: HashMap::new(),
            specs: HashMap::new(),
        }
    }

    /// `_FoldBudget.keep` without the memo: charge one produced value.
    fn charge_value(&mut self, value: Option<&str>) -> Fold<()> {
        if let Some(value) = value {
            let length = chars(value);
            charge(length, FOLD_LIMIT)?;
            self.total += length;
            charge(self.total, FOLD_TOTAL_LIMIT)?;
        }
        Ok(())
    }

    fn keep(&mut self, key: usize, value: Option<String>) -> Fold<Option<String>> {
        self.charge_value(value.as_deref())?;
        self.folded.insert(key, value.clone());
        Ok(value)
    }

    /// `_home_environment`.
    fn home_environment(&self, name: Option<&str>) -> Option<String> {
        match name {
            Some(name @ ("HOME" | "GOBBY_HOME")) => self.environment.get(name).map(str::to_owned),
            _ => None,
        }
    }

    /// `_literal_string`.
    pub(super) fn fold(&mut self, expr: &Expr) -> Fold<Option<String>> {
        stacker::maybe_grow(RED_ZONE, SEGMENT, || self.fold_node(expr))
    }

    fn fold_node(&mut self, expr: &Expr) -> Fold<Option<String>> {
        let key = std::ptr::from_ref(expr) as usize;
        if let Some(value) = self.folded.get(&key) {
            return Ok(value.clone());
        }
        let value = match expr {
            Expr::StringLiteral(literal) => Some(literal.value.to_str().to_owned()),
            Expr::Attribute(attribute) if attribute.attr.as_str() == "sep" => Some("/".to_owned()),
            Expr::Subscript(subscript)
                if matches!(&*subscript.value, Expr::Attribute(attribute)
                    if attribute.attr.as_str() == "environ") =>
            {
                let name = self.fold(&subscript.slice)?;
                self.home_environment(name.as_deref())
            }
            Expr::BinOp(binary) if binary.op == Operator::Mod => {
                let template = self.fold(&binary.left)?;
                let operands = self.sequence(&binary.right)?;
                match (template, operands) {
                    (Some(mut template), Some(operands)) => {
                        for operand in operands {
                            template = template.replacen("%s", &operand, 1);
                            charge(chars(&template), FOLD_LIMIT)?;
                        }
                        Some(template)
                    }
                    _ => None,
                }
            }
            Expr::BinOp(binary) if matches!(binary.op, Operator::Add | Operator::Div) => {
                let left = self.fold(&binary.left)?;
                let right = self.fold(&binary.right)?;
                match (left, right) {
                    (Some(left), Some(right)) if binary.op == Operator::Add => Some(left + &right),
                    (Some(left), Some(right)) => Some(join(&left, &right)),
                    _ => None,
                }
            }
            Expr::FString(fstring) => self.joined(&fstring_pieces(fstring))?,
            Expr::Call(call) if call.arguments.keywords.is_empty() => self.call(call)?,
            _ => None,
        };
        self.keep(key, value)
    }

    /// A `JoinedStr`: every piece folds, then the whole is charged before it is built.
    fn joined(&mut self, pieces: &[Piece<'_>]) -> Fold<Option<String>> {
        let mut values = Vec::with_capacity(pieces.len());
        for piece in pieces {
            values.push(match piece {
                Piece::Text(text) => {
                    self.charge_value(Some(text))?;
                    Some(text.clone())
                }
                Piece::Value(interpolation) => self.fold(&interpolation.expression)?,
            });
        }
        let Some(values) = values.into_iter().collect::<Option<Vec<String>>>() else {
            return Ok(None);
        };
        charge(values.iter().map(|value| chars(value)).sum(), FOLD_LIMIT)?;
        Ok(Some(values.concat()))
    }

    /// A format spec's own `JoinedStr`, folded once where the walk reaches it.
    fn spec(&mut self, spec: &InterpolatedStringFormatSpec) -> Fold<Option<String>> {
        let key = std::ptr::from_ref(spec) as usize;
        if let Some(value) = self.specs.get(&key) {
            return Ok(value.clone());
        }
        let value = self.joined(&pieces(spec.elements.iter()))?;
        self.charge_value(value.as_deref())?;
        self.specs.insert(key, value.clone());
        Ok(value)
    }

    /// `_literal_sequence`.
    fn sequence(&mut self, expr: &Expr) -> Fold<Option<Vec<String>>> {
        let parts: Vec<&Expr> = match expr {
            Expr::List(list) => list.elts.iter().collect(),
            Expr::Tuple(tuple) => tuple.elts.iter().collect(),
            other => vec![other],
        };
        let mut values = Vec::with_capacity(parts.len());
        for part in parts {
            values.push(self.fold(part)?);
        }
        Ok(values.into_iter().collect())
    }

    /// `_literal_call`.
    fn call(&mut self, call: &ast::ExprCall) -> Fold<Option<String>> {
        let receiver_node = match &*call.func {
            Expr::Attribute(attribute) => Some(&*attribute.value),
            _ => None,
        };
        let name = match &*call.func {
            Expr::Attribute(attribute) => attribute.attr.as_str(),
            Expr::Name(name) => name.id.as_str(),
            _ => "",
        };
        let args = &call.arguments.args;
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.fold(arg)?);
        }
        if matches!(name, "home" | "homedir") && values.is_empty() {
            return Ok(Some(self.environment.expanduser("~")));
        }
        if matches!(name, "getenv" | "get") && values.len() == 1 {
            return Ok(self.home_environment(values[0].as_deref()));
        }
        if let (Some(node), "join" | "format") = (receiver_node, name)
            && let Some(receiver) = self.fold(node)?
        {
            if name == "join" && args.len() == 1 {
                let Some(parts) = self.sequence(&args[0])? else {
                    return Ok(None);
                };
                let separators = chars(&receiver).saturating_mul(parts.len().saturating_sub(1));
                let length = separators.saturating_add(parts.iter().map(|part| chars(part)).sum());
                charge(length, FOLD_LIMIT)?;
                return Ok(Some(parts.join(&receiver)));
            }
            if name == "format"
                && let Some(parts) = values.iter().cloned().collect::<Option<Vec<String>>>()
            {
                return format(&receiver, &parts).map(Some);
            }
        }
        if matches!(name, "Path" | "PurePath" | "join" | "joinpath")
            && !values.is_empty()
            && let Some(mut parts) = values.iter().cloned().collect::<Option<Vec<String>>>()
        {
            if name == "joinpath"
                && let Some(node) = receiver_node
            {
                let Some(receiver) = self.fold(node)? else {
                    return Ok(None);
                };
                parts.insert(0, receiver);
            }
            let mut parts = parts.into_iter();
            let first = parts.next().unwrap_or_default();
            return Ok(Some(parts.fold(first, |path, part| join(&path, &part))));
        }
        if matches!(name, "expanduser" | "expandvars") {
            let value = match (values.len(), receiver_node) {
                (1, _) => values[0].clone(),
                (0, Some(node)) => self.fold(node)?,
                _ => None,
            };
            if let Some(value) = value {
                if name == "expanduser" {
                    // One leading `~` becomes one home directory: growth is additive.
                    return Ok(Some(self.environment.expanduser(&value)));
                }
                charge(self.environment.expanded_length(&value), FOLD_LIMIT)?;
                return Ok(Some(self.environment.expandvars(&value)));
            }
        }
        Ok(None)
    }
}

/// `str.format` over `{}` and `{N}` fields, charged as each field is replaced.
fn format(receiver: &str, parts: &[String]) -> Fold<String> {
    let mut length = chars(receiver);
    let mut out = String::new();
    let mut last = 0;
    // Python's counter advances on every field, numbered or not.
    for (index, captures) in FORMAT_FIELD.captures_iter(receiver).enumerate() {
        let whole = captures.get(0).expect("group 0 always matches");
        let digits = &captures[1];
        let slot = if digits.is_empty() {
            Some(index)
        } else {
            field_index(digits)
        };
        let value = match slot.and_then(|slot| parts.get(slot)) {
            Some(value) => value.as_str(),
            None => whole.as_str(),
        };
        length = length + chars(value) - chars(whole.as_str());
        charge(length, FOLD_LIMIT)?;
        out.push_str(&receiver[last..whole.start()]);
        out.push_str(value);
        last = whole.end();
    }
    out.push_str(&receiver[last..]);
    Ok(out)
}

/// A node of `ast.walk`: a statement, an expression, a merged literal `Constant`, an
/// interpolation or a format spec.
enum Node<'a> {
    Stmt(&'a Stmt),
    Expr(&'a Expr),
    /// Literal text; `charged` when its parent's fold already charged it.
    Text(String, bool),
    Interpolation(&'a InterpolatedElement),
    Spec(&'a InterpolatedStringFormatSpec),
}

/// Collects a node's direct children without descending further.
struct Children<'a>(Vec<Node<'a>>);

impl<'a> Visitor<'a> for Children<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        self.0.push(Node::Stmt(stmt));
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.0.push(Node::Expr(expr));
    }
}

fn piece_nodes<'a>(pieces: Vec<Piece<'a>>, charged: bool, into: &mut VecDeque<Node<'a>>) {
    for piece in pieces {
        into.push_back(match piece {
            Piece::Text(text) => Node::Text(text, charged),
            Piece::Value(interpolation) => Node::Interpolation(interpolation),
        });
    }
}

/// The `ast.walk` loop of `_interpreter_paths`: every truthy folded value, breadth first.
pub(super) fn literal_paths(module: &ModuleAst, budget: &mut Budget<'_>) -> Fold<Vec<String>> {
    let mut paths = Vec::new();
    let mut queue: VecDeque<Node<'_>> = module.body().iter().map(Node::Stmt).collect();
    while let Some(node) = queue.pop_front() {
        let value = match node {
            Node::Stmt(stmt) => {
                let mut children = Children(Vec::new());
                walk_stmt(&mut children, stmt);
                queue.extend(children.0);
                None
            }
            Node::Expr(expr) => {
                let value = budget.fold(expr)?;
                match expr {
                    Expr::FString(fstring) => {
                        piece_nodes(fstring_pieces(fstring), true, &mut queue)
                    }
                    Expr::TString(tstring) => {
                        piece_nodes(tstring_pieces(tstring), false, &mut queue);
                    }
                    Expr::Dict(dict) => {
                        queue.extend(
                            dict.items
                                .iter()
                                .filter_map(|item| item.key.as_ref().map(Node::Expr)),
                        );
                        queue.extend(dict.items.iter().map(|item| Node::Expr(&item.value)));
                    }
                    other => {
                        let mut children = Children(Vec::new());
                        walk_expr(&mut children, other);
                        queue.extend(children.0);
                    }
                }
                value
            }
            Node::Text(text, charged) => {
                if !charged {
                    budget.charge_value(Some(&text))?;
                }
                Some(text)
            }
            Node::Interpolation(interpolation) => {
                queue.push_back(Node::Expr(&interpolation.expression));
                if let Some(spec) = &interpolation.format_spec {
                    queue.push_back(Node::Spec(spec));
                }
                None
            }
            Node::Spec(spec) => {
                let value = budget.spec(spec)?;
                piece_nodes(pieces(spec.elements.iter()), true, &mut queue);
                value
            }
        };
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            paths.push(value);
        }
    }
    Ok(paths)
}
