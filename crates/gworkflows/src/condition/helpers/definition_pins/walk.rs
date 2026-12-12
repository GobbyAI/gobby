//! CPython's `ast.walk` over Ruff's tree: breadth first, each node's children in CPython's
//! `_fields` order, with CPython's intermediate nodes (`arguments`, `arg`, `keyword`,
//! `comprehension`, an `elif` as a nested `If`) at their own depth. `definition_pins` keeps the
//! last binding the walk reaches, so the order decides which binding a name resolves to.
//! Leaf nodes without children (contexts, operators) are left out: they change no order.

use std::collections::VecDeque;

use crate::condition::helpers::credential_file::fold::{
    Piece, fstring_pieces, pieces, tstring_pieces,
};
use crate::normalize::python_source::ast::{
    Alias, Comprehension, ElifElseClause, ExceptHandler, Expr, InterpolatedElement,
    InterpolatedStringFormatSpec, Keyword, MatchCase, Parameter, Parameters, Pattern, Stmt,
    TypeParam, TypeParams, WithItem,
};

/// One node of CPython's tree.
pub(super) enum Node<'a> {
    Stmt(&'a Stmt),
    Expr(&'a Expr),
    /// A string `Constant` inside the `JoinedStr` or `TemplateStr` `owner`.
    Text(String, &'a Expr),
    /// A `FormattedValue` or `Interpolation` inside `owner`.
    Interpolation(&'a InterpolatedElement, &'a Expr),
    /// A format spec `JoinedStr` inside `owner`.
    Spec(&'a InterpolatedStringFormatSpec, &'a Expr),
    Keyword(&'a Keyword),
    Arguments(&'a Parameters),
    Arg(&'a Parameter),
    Alias(&'a Alias),
    Comprehension(&'a Comprehension),
    Handler(&'a ExceptHandler),
    WithItem(&'a WithItem),
    MatchCase(&'a MatchCase),
    Pattern(&'a Pattern),
    TypeParam(&'a TypeParam),
    /// The `If` CPython builds for an `elif` and the clauses after it.
    Elif(&'a [ElifElseClause]),
}

/// The nodes `ast.walk` yields from `roots`, in its order.
pub(super) fn walk<'a>(roots: impl IntoIterator<Item = Node<'a>>) -> Vec<Node<'a>> {
    let mut order = Vec::new();
    let mut queue: VecDeque<Node<'a>> = roots.into_iter().collect();
    while let Some(node) = queue.pop_front() {
        let mut next = Vec::new();
        children(&node, &mut next);
        queue.extend(next);
        order.push(node);
    }
    order
}

/// `ast.iter_child_nodes(node)`, appended to `into`.
pub(super) fn children<'a>(node: &Node<'a>, into: &mut Vec<Node<'a>>) {
    match *node {
        Node::Stmt(stmt) => stmt_children(stmt, into),
        Node::Expr(expr) => expr_children(expr, into),
        Node::Text(..) | Node::Alias(_) => {}
        Node::Interpolation(element, owner) => {
            into.push(Node::Expr(&element.expression));
            if let Some(spec) = &element.format_spec {
                into.push(Node::Spec(spec, owner));
            }
        }
        Node::Spec(spec, owner) => piece_nodes(pieces(spec.elements.iter()), owner, into),
        Node::Keyword(keyword) => into.push(Node::Expr(&keyword.value)),
        Node::Arguments(parameters) => arguments(parameters, into),
        Node::Arg(parameter) => into.extend(parameter.annotation.as_deref().map(Node::Expr)),
        Node::Comprehension(comprehension) => {
            into.push(Node::Expr(&comprehension.target));
            into.push(Node::Expr(&comprehension.iter));
            into.extend(comprehension.ifs.iter().map(Node::Expr));
        }
        Node::Handler(ExceptHandler::ExceptHandler(handler)) => {
            into.extend(handler.type_.as_deref().map(Node::Expr));
            into.extend(handler.body.iter().map(Node::Stmt));
        }
        Node::WithItem(item) => {
            into.push(Node::Expr(&item.context_expr));
            into.extend(item.optional_vars.as_deref().map(Node::Expr));
        }
        Node::MatchCase(case) => {
            into.push(Node::Pattern(&case.pattern));
            into.extend(case.guard.as_deref().map(Node::Expr));
            into.extend(case.body.iter().map(Node::Stmt));
        }
        Node::Pattern(pattern) => pattern_children(pattern, into),
        Node::TypeParam(param) => {
            let (bound, default) = match param {
                TypeParam::TypeVar(var) => (var.bound.as_deref(), var.default.as_deref()),
                TypeParam::TypeVarTuple(var) => (None, var.default.as_deref()),
                TypeParam::ParamSpec(spec) => (None, spec.default.as_deref()),
            };
            into.extend(bound.into_iter().chain(default).map(Node::Expr));
        }
        Node::Elif(clauses) => {
            let Some((clause, rest)) = clauses.split_first() else {
                return;
            };
            into.extend(clause.test.as_ref().map(Node::Expr));
            into.extend(clause.body.iter().map(Node::Stmt));
            orelse(rest, into);
        }
    }
}

/// An `If`'s `orelse`: a nested `If` for an `elif`, else the `else` body.
fn orelse<'a>(clauses: &'a [ElifElseClause], into: &mut Vec<Node<'a>>) {
    match clauses.first() {
        Some(clause) if clause.test.is_some() => into.push(Node::Elif(clauses)),
        Some(clause) => into.extend(clause.body.iter().map(Node::Stmt)),
        None => {}
    }
}

fn type_params<'a>(params: Option<&'a TypeParams>, into: &mut Vec<Node<'a>>) {
    if let Some(params) = params {
        into.extend(params.type_params.iter().map(Node::TypeParam));
    }
}

fn stmt_children<'a>(stmt: &'a Stmt, into: &mut Vec<Node<'a>>) {
    let exprs =
        |into: &mut Vec<Node<'a>>, exprs: &'a [Expr]| into.extend(exprs.iter().map(Node::Expr));
    let body =
        |into: &mut Vec<Node<'a>>, body: &'a [Stmt]| into.extend(body.iter().map(Node::Stmt));
    match stmt {
        Stmt::FunctionDef(def) => {
            into.push(Node::Arguments(&def.parameters));
            body(into, &def.body);
            into.extend(def.decorator_list.iter().map(|d| Node::Expr(&d.expression)));
            into.extend(def.returns.as_deref().map(Node::Expr));
            type_params(def.type_params.as_deref(), into);
        }
        Stmt::ClassDef(class) => {
            if let Some(arguments) = class.arguments.as_deref() {
                exprs(into, &arguments.args);
                into.extend(arguments.keywords.iter().map(Node::Keyword));
            }
            body(into, &class.body);
            into.extend(
                class
                    .decorator_list
                    .iter()
                    .map(|d| Node::Expr(&d.expression)),
            );
            type_params(class.type_params.as_deref(), into);
        }
        Stmt::Return(ret) => into.extend(ret.value.as_deref().map(Node::Expr)),
        Stmt::Delete(delete) => exprs(into, &delete.targets),
        Stmt::TypeAlias(alias) => {
            into.push(Node::Expr(&alias.name));
            type_params(alias.type_params.as_deref(), into);
            into.push(Node::Expr(&alias.value));
        }
        Stmt::Assign(assign) => {
            exprs(into, &assign.targets);
            into.push(Node::Expr(&assign.value));
        }
        Stmt::AugAssign(assign) => {
            into.push(Node::Expr(&assign.target));
            into.push(Node::Expr(&assign.value));
        }
        Stmt::AnnAssign(assign) => {
            into.push(Node::Expr(&assign.target));
            into.push(Node::Expr(&assign.annotation));
            into.extend(assign.value.as_deref().map(Node::Expr));
        }
        Stmt::For(stmt) => {
            into.push(Node::Expr(&stmt.target));
            into.push(Node::Expr(&stmt.iter));
            body(into, &stmt.body);
            body(into, &stmt.orelse);
        }
        Stmt::While(stmt) => {
            into.push(Node::Expr(&stmt.test));
            body(into, &stmt.body);
            body(into, &stmt.orelse);
        }
        Stmt::If(stmt) => {
            into.push(Node::Expr(&stmt.test));
            body(into, &stmt.body);
            orelse(&stmt.elif_else_clauses, into);
        }
        Stmt::With(stmt) => {
            into.extend(stmt.items.iter().map(Node::WithItem));
            body(into, &stmt.body);
        }
        Stmt::Match(stmt) => {
            into.push(Node::Expr(&stmt.subject));
            into.extend(stmt.cases.iter().map(Node::MatchCase));
        }
        Stmt::Raise(raise) => {
            into.extend(raise.exc.as_deref().map(Node::Expr));
            into.extend(raise.cause.as_deref().map(Node::Expr));
        }
        Stmt::Try(stmt) => {
            body(into, &stmt.body);
            into.extend(stmt.handlers.iter().map(Node::Handler));
            body(into, &stmt.orelse);
            body(into, &stmt.finalbody);
        }
        Stmt::Assert(stmt) => {
            into.push(Node::Expr(&stmt.test));
            into.extend(stmt.msg.as_deref().map(Node::Expr));
        }
        Stmt::Import(import) => into.extend(import.names.iter().map(Node::Alias)),
        Stmt::ImportFrom(import) => into.extend(import.names.iter().map(Node::Alias)),
        Stmt::Expr(stmt) => into.push(Node::Expr(&stmt.value)),
        Stmt::Global(_)
        | Stmt::Nonlocal(_)
        | Stmt::Pass(_)
        | Stmt::Break(_)
        | Stmt::Continue(_)
        | Stmt::IpyEscapeCommand(_) => {}
    }
}

fn expr_children<'a>(expr: &'a Expr, into: &mut Vec<Node<'a>>) {
    let exprs =
        |into: &mut Vec<Node<'a>>, exprs: &'a [Expr]| into.extend(exprs.iter().map(Node::Expr));
    let generators = |into: &mut Vec<Node<'a>>, generators: &'a [Comprehension]| {
        into.extend(generators.iter().map(Node::Comprehension));
    };
    match expr {
        Expr::BoolOp(op) => exprs(into, &op.values),
        Expr::Named(named) => {
            into.push(Node::Expr(&named.target));
            into.push(Node::Expr(&named.value));
        }
        Expr::BinOp(op) => {
            into.push(Node::Expr(&op.left));
            into.push(Node::Expr(&op.right));
        }
        Expr::UnaryOp(op) => into.push(Node::Expr(&op.operand)),
        Expr::Lambda(lambda) => {
            into.extend(lambda.parameters.as_deref().map(Node::Arguments));
            into.push(Node::Expr(&lambda.body));
        }
        Expr::If(expr) => {
            into.push(Node::Expr(&expr.test));
            into.push(Node::Expr(&expr.body));
            into.push(Node::Expr(&expr.orelse));
        }
        Expr::Dict(dict) => {
            into.extend(
                dict.items
                    .iter()
                    .filter_map(|item| item.key.as_ref())
                    .map(Node::Expr),
            );
            into.extend(dict.items.iter().map(|item| Node::Expr(&item.value)));
        }
        Expr::Set(set) => exprs(into, &set.elts),
        Expr::ListComp(comp) => {
            into.push(Node::Expr(&comp.elt));
            generators(into, &comp.generators);
        }
        Expr::SetComp(comp) => {
            into.push(Node::Expr(&comp.elt));
            generators(into, &comp.generators);
        }
        Expr::DictComp(comp) => {
            into.extend(comp.key.as_deref().map(Node::Expr));
            into.push(Node::Expr(&comp.value));
            generators(into, &comp.generators);
        }
        Expr::Generator(comp) => {
            into.push(Node::Expr(&comp.elt));
            generators(into, &comp.generators);
        }
        Expr::Await(expr) => into.push(Node::Expr(&expr.value)),
        Expr::Yield(expr) => into.extend(expr.value.as_deref().map(Node::Expr)),
        Expr::YieldFrom(expr) => into.push(Node::Expr(&expr.value)),
        Expr::Compare(compare) => exprs(into, &compare.operands),
        Expr::Call(call) => {
            into.push(Node::Expr(&call.func));
            exprs(into, &call.arguments.args);
            into.extend(call.arguments.keywords.iter().map(Node::Keyword));
        }
        Expr::FString(fstring) => piece_nodes(fstring_pieces(fstring), expr, into),
        Expr::TString(tstring) => piece_nodes(tstring_pieces(tstring), expr, into),
        Expr::Attribute(attribute) => into.push(Node::Expr(&attribute.value)),
        Expr::Subscript(subscript) => {
            into.push(Node::Expr(&subscript.value));
            into.push(Node::Expr(&subscript.slice));
        }
        Expr::Starred(starred) => into.push(Node::Expr(&starred.value)),
        Expr::List(list) => exprs(into, &list.elts),
        Expr::Tuple(tuple) => exprs(into, &tuple.elts),
        Expr::Slice(slice) => {
            into.extend(slice.lower.as_deref().map(Node::Expr));
            into.extend(slice.upper.as_deref().map(Node::Expr));
            into.extend(slice.step.as_deref().map(Node::Expr));
        }
        Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::NumberLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_)
        | Expr::Name(_)
        | Expr::IpyEscapeCommand(_) => {}
    }
}

fn piece_nodes<'a>(pieces: Vec<Piece<'a>>, owner: &'a Expr, into: &mut Vec<Node<'a>>) {
    for piece in pieces {
        into.push(match piece {
            Piece::Text(text) => Node::Text(text, owner),
            Piece::Value(element) => Node::Interpolation(element, owner),
        });
    }
}

/// CPython's `arguments` fields: `posonlyargs`, `args`, `vararg`, `kwonlyargs`, `kw_defaults`,
/// `kwarg`, `defaults`.
fn arguments<'a>(parameters: &'a Parameters, into: &mut Vec<Node<'a>>) {
    let positional = || parameters.posonlyargs.iter().chain(&parameters.args);
    into.extend(positional().map(|param| Node::Arg(&param.parameter)));
    into.extend(parameters.vararg.as_deref().map(Node::Arg));
    into.extend(
        parameters
            .kwonlyargs
            .iter()
            .map(|param| Node::Arg(&param.parameter)),
    );
    into.extend(
        parameters
            .kwonlyargs
            .iter()
            .filter_map(|param| param.default.as_deref())
            .map(Node::Expr),
    );
    into.extend(parameters.kwarg.as_deref().map(Node::Arg));
    into.extend(
        positional()
            .filter_map(|param| param.default.as_deref())
            .map(Node::Expr),
    );
}

fn pattern_children<'a>(pattern: &'a Pattern, into: &mut Vec<Node<'a>>) {
    match pattern {
        Pattern::MatchValue(value) => into.push(Node::Expr(&value.value)),
        Pattern::MatchSingleton(_) | Pattern::MatchStar(_) => {}
        Pattern::MatchSequence(sequence) => {
            into.extend(sequence.patterns.iter().map(Node::Pattern))
        }
        Pattern::MatchMapping(mapping) => {
            into.extend(mapping.keys.iter().map(Node::Expr));
            into.extend(mapping.patterns.iter().map(Node::Pattern));
        }
        Pattern::MatchClass(class) => {
            into.push(Node::Expr(&class.cls));
            into.extend(class.arguments.patterns.iter().map(Node::Pattern));
            into.extend(
                class
                    .arguments
                    .keywords
                    .iter()
                    .map(|keyword| Node::Pattern(&keyword.pattern)),
            );
        }
        Pattern::MatchAs(alias) => into.extend(alias.pattern.as_deref().map(Node::Pattern)),
        Pattern::MatchOr(or) => into.extend(or.patterns.iter().map(Node::Pattern)),
    }
}
