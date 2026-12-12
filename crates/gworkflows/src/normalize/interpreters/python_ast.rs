//! A CPython-shaped view over the ruff tree, for `ast.walk` and `ast.iter_child_nodes`.
//!
//! The classifier reports mutation targets in the order CPython's breadth-first walk meets
//! them, so every walk here follows CPython's node shapes and `_fields` order. Ruff's tree
//! differs: `elif` clauses are flat, call arguments sit in one node, decorators come before
//! the body, dict items pair each key with its value, and async forms are flags. Leaves the
//! classifier never inspects (constants inside f-strings, operators, contexts) are left out;
//! a leaf changes no other node's place in the walk.

use ruff_python_ast::{
    Alias, Comprehension, ElifElseClause, ExceptHandler, ExceptHandlerExceptHandler, Expr,
    ExprAttribute, ExprCall, InterpolatedElement, InterpolatedStringElement,
    InterpolatedStringFormatSpec, Keyword, MatchCase, Parameter, Parameters, Pattern, Stmt,
    TypeParam, TypeParams, WithItem,
};

/// One CPython AST node.
#[derive(Clone, Copy)]
pub(super) enum Node<'a> {
    Module(&'a [Stmt]),
    Stmt(&'a Stmt),
    /// An `elif` clause, which CPython nests as an `If` in its predecessor's `orelse`.
    Elif {
        test: &'a Expr,
        body: &'a [Stmt],
        rest: &'a [ElifElseClause],
    },
    Expr(&'a Expr),
    /// `ast.arguments`; a lambda without parameters still has an empty one.
    Arguments(Option<&'a Parameters>),
    Arg(&'a Parameter),
    Keyword(&'a Keyword),
    Alias(&'a Alias),
    WithItem(&'a WithItem),
    Comprehension(&'a Comprehension),
    ExceptHandler(&'a ExceptHandlerExceptHandler),
    MatchCase(&'a MatchCase),
    Pattern(&'a Pattern),
    TypeParam(&'a TypeParam),
    /// `ast.FormattedValue` or `ast.Interpolation`.
    Interpolation(&'a InterpolatedElement),
    /// The `ast.JoinedStr` holding a format spec.
    FormatSpec(&'a InterpolatedStringFormatSpec),
}

/// One node of a breadth-first walk.
pub(super) struct Walked<'a> {
    pub(super) node: Node<'a>,
    parent: Option<usize>,
    /// The node is its parent's first child: a call's `func` or an attribute's `value`.
    first: bool,
}

/// `ast.walk(root)` with each node's parent: breadth-first, children in `_fields` order.
pub(super) fn walk(root: Node<'_>) -> Vec<Walked<'_>> {
    let mut walked = vec![Walked {
        node: root,
        parent: None,
        first: false,
    }];
    let mut index = 0;
    while let Some(entry) = walked.get(index) {
        let children = entry.node.children();
        walked.extend(
            children
                .into_iter()
                .enumerate()
                .map(|(position, node)| Walked {
                    node,
                    parent: Some(index),
                    first: position == 0,
                }),
        );
        index += 1;
    }
    walked
}

/// The call whose `func` is the node at `index`.
pub(super) fn callee_of<'a>(walked: &[Walked<'a>], index: usize) -> Option<&'a ExprCall> {
    let entry = walked.get(index)?;
    match walked.get(entry.parent?)?.node {
        Node::Expr(Expr::Call(call)) if entry.first => Some(call),
        _ => None,
    }
}

/// The attribute whose `value` is the node at `index`, with that attribute's index.
pub(super) fn receiver_of<'a>(
    walked: &[Walked<'a>],
    index: usize,
) -> Option<(&'a ExprAttribute, usize)> {
    let parent = walked.get(index)?.parent?;
    match walked.get(parent)?.node {
        Node::Expr(Expr::Attribute(attribute)) => Some((attribute, parent)),
        _ => None,
    }
}

/// `_python_attribute_name`: the dotted name of an attribute chain rooted at a name.
pub(super) fn attribute_name(node: &ExprAttribute) -> Option<String> {
    let mut parts = vec![node.attr.as_str()];
    let mut value = &*node.value;
    while let Expr::Attribute(attribute) = value {
        parts.push(attribute.attr.as_str());
        value = &attribute.value;
    }
    let Expr::Name(name) = value else {
        return None;
    };
    parts.push(name.id.as_str());
    parts.reverse();
    Some(parts.join("."))
}

/// A `str` constant's value; bytes, f-strings and other constants are not string literals.
pub(super) fn literal_string(node: &Expr) -> Option<&str> {
    match node {
        Expr::StringLiteral(literal) => Some(literal.value.to_str()),
        _ => None,
    }
}

impl<'a> Node<'a> {
    /// `ast.iter_child_nodes(node)`, less leaves the classifier never inspects.
    pub(super) fn children(self) -> Vec<Node<'a>> {
        let mut children = Children(Vec::new());
        match self {
            Self::Module(body) => children.stmts(body),
            Self::Stmt(stmt) => children.stmt(stmt),
            Self::Elif { test, body, rest } => {
                children.expr(test);
                children.stmts(body);
                children.orelse(rest);
            }
            Self::Expr(expr) => children.expr_children(expr),
            Self::Arguments(parameters) => {
                if let Some(parameters) = parameters {
                    children.arguments(parameters);
                }
            }
            Self::Arg(parameter) => children.optional(parameter.annotation.as_deref()),
            Self::Keyword(keyword) => children.expr(&keyword.value),
            Self::Alias(_) => {}
            Self::WithItem(item) => {
                children.expr(&item.context_expr);
                children.optional(item.optional_vars.as_deref());
            }
            Self::Comprehension(comprehension) => {
                children.expr(&comprehension.target);
                children.expr(&comprehension.iter);
                children.exprs(&comprehension.ifs);
            }
            Self::ExceptHandler(handler) => {
                children.optional(handler.type_.as_deref());
                children.stmts(&handler.body);
            }
            Self::MatchCase(case) => {
                children.0.push(Node::Pattern(&case.pattern));
                children.optional(case.guard.as_deref());
                children.stmts(&case.body);
            }
            Self::Pattern(pattern) => children.pattern(pattern),
            Self::TypeParam(type_param) => children.type_param(type_param),
            Self::Interpolation(element) => {
                children.expr(&element.expression);
                if let Some(spec) = element.format_spec.as_deref() {
                    children.0.push(Node::FormatSpec(spec));
                }
            }
            Self::FormatSpec(spec) => children.interpolations(spec.elements.iter()),
        }
        children.0
    }
}

struct Children<'a>(Vec<Node<'a>>);

impl<'a> Children<'a> {
    fn expr(&mut self, expr: &'a Expr) {
        self.0.push(Node::Expr(expr));
    }

    fn optional(&mut self, expr: Option<&'a Expr>) {
        if let Some(expr) = expr {
            self.expr(expr);
        }
    }

    fn exprs(&mut self, exprs: &'a [Expr]) {
        self.0.extend(exprs.iter().map(Node::Expr));
    }

    fn stmts(&mut self, body: &'a [Stmt]) {
        self.0.extend(body.iter().map(Node::Stmt));
    }

    fn comprehensions(&mut self, generators: &'a [Comprehension]) {
        self.0.extend(generators.iter().map(Node::Comprehension));
    }

    fn patterns(&mut self, patterns: &'a [Pattern]) {
        self.0.extend(patterns.iter().map(Node::Pattern));
    }

    fn decorators(&mut self, decorators: &'a [ruff_python_ast::Decorator]) {
        self.0.extend(
            decorators
                .iter()
                .map(|decorator| Node::Expr(&decorator.expression)),
        );
    }

    /// CPython's `orelse` for an `if`: a nested `If` per `elif`, a plain `else` inlined.
    fn orelse(&mut self, clauses: &'a [ElifElseClause]) {
        let Some((clause, rest)) = clauses.split_first() else {
            return;
        };
        match &clause.test {
            Some(test) => self.0.push(Node::Elif {
                test,
                body: &clause.body,
                rest,
            }),
            None => self.stmts(&clause.body),
        }
    }

    fn type_params(&mut self, type_params: Option<&'a TypeParams>) {
        if let Some(type_params) = type_params {
            self.0
                .extend(type_params.type_params.iter().map(Node::TypeParam));
        }
    }

    fn interpolations(&mut self, elements: impl Iterator<Item = &'a InterpolatedStringElement>) {
        self.0.extend(elements.filter_map(|element| match element {
            InterpolatedStringElement::Interpolation(element) => Some(Node::Interpolation(element)),
            InterpolatedStringElement::Literal(_) => None,
        }));
    }

    fn stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                self.0.push(Node::Arguments(Some(&function.parameters)));
                self.stmts(&function.body);
                self.decorators(&function.decorator_list);
                self.optional(function.returns.as_deref());
                self.type_params(function.type_params.as_deref());
            }
            Stmt::ClassDef(class) => {
                if let Some(arguments) = class.arguments.as_deref() {
                    self.exprs(&arguments.args);
                    self.0.extend(arguments.keywords.iter().map(Node::Keyword));
                }
                self.stmts(&class.body);
                self.decorators(&class.decorator_list);
                self.type_params(class.type_params.as_deref());
            }
            Stmt::Return(statement) => self.optional(statement.value.as_deref()),
            Stmt::Delete(statement) => self.exprs(&statement.targets),
            Stmt::TypeAlias(statement) => {
                self.expr(&statement.name);
                self.type_params(statement.type_params.as_deref());
                self.expr(&statement.value);
            }
            Stmt::Assign(statement) => {
                self.exprs(&statement.targets);
                self.expr(&statement.value);
            }
            Stmt::AugAssign(statement) => {
                self.expr(&statement.target);
                self.expr(&statement.value);
            }
            Stmt::AnnAssign(statement) => {
                self.expr(&statement.target);
                self.expr(&statement.annotation);
                self.optional(statement.value.as_deref());
            }
            Stmt::For(statement) => {
                self.expr(&statement.target);
                self.expr(&statement.iter);
                self.stmts(&statement.body);
                self.stmts(&statement.orelse);
            }
            Stmt::While(statement) => {
                self.expr(&statement.test);
                self.stmts(&statement.body);
                self.stmts(&statement.orelse);
            }
            Stmt::If(statement) => {
                self.expr(&statement.test);
                self.stmts(&statement.body);
                self.orelse(&statement.elif_else_clauses);
            }
            Stmt::With(statement) => {
                self.0.extend(statement.items.iter().map(Node::WithItem));
                self.stmts(&statement.body);
            }
            Stmt::Match(statement) => {
                self.expr(&statement.subject);
                self.0.extend(statement.cases.iter().map(Node::MatchCase));
            }
            Stmt::Raise(statement) => {
                self.optional(statement.exc.as_deref());
                self.optional(statement.cause.as_deref());
            }
            Stmt::Try(statement) => {
                self.stmts(&statement.body);
                self.0.extend(statement.handlers.iter().map(|handler| {
                    let ExceptHandler::ExceptHandler(handler) = handler;
                    Node::ExceptHandler(handler)
                }));
                self.stmts(&statement.orelse);
                self.stmts(&statement.finalbody);
            }
            Stmt::Assert(statement) => {
                self.expr(&statement.test);
                self.optional(statement.msg.as_deref());
            }
            Stmt::Import(statement) => self.0.extend(statement.names.iter().map(Node::Alias)),
            Stmt::ImportFrom(statement) => {
                self.0.extend(statement.names.iter().map(Node::Alias));
            }
            Stmt::Expr(statement) => self.expr(&statement.value),
            Stmt::Global(_)
            | Stmt::Nonlocal(_)
            | Stmt::Pass(_)
            | Stmt::Break(_)
            | Stmt::Continue(_)
            | Stmt::IpyEscapeCommand(_) => {}
        }
    }

    /// `ast.arguments` fields: posonlyargs, args, vararg, kwonlyargs, kw_defaults, kwarg,
    /// defaults.
    fn arguments(&mut self, parameters: &'a Parameters) {
        let positional = || parameters.posonlyargs.iter().chain(&parameters.args);
        self.0
            .extend(positional().map(|parameter| Node::Arg(&parameter.parameter)));
        if let Some(vararg) = parameters.vararg.as_deref() {
            self.0.push(Node::Arg(vararg));
        }
        self.0.extend(
            parameters
                .kwonlyargs
                .iter()
                .map(|parameter| Node::Arg(&parameter.parameter)),
        );
        self.0.extend(
            parameters
                .kwonlyargs
                .iter()
                .filter_map(|parameter| parameter.default.as_deref().map(Node::Expr)),
        );
        if let Some(kwarg) = parameters.kwarg.as_deref() {
            self.0.push(Node::Arg(kwarg));
        }
        self.0.extend(
            positional().filter_map(|parameter| parameter.default.as_deref().map(Node::Expr)),
        );
    }

    fn expr_children(&mut self, expr: &'a Expr) {
        match expr {
            Expr::BoolOp(node) => self.exprs(&node.values),
            Expr::Named(node) => {
                self.expr(&node.target);
                self.expr(&node.value);
            }
            Expr::BinOp(node) => {
                self.expr(&node.left);
                self.expr(&node.right);
            }
            Expr::UnaryOp(node) => self.expr(&node.operand),
            Expr::Lambda(node) => {
                self.0.push(Node::Arguments(node.parameters.as_deref()));
                self.expr(&node.body);
            }
            Expr::If(node) => {
                self.expr(&node.test);
                self.expr(&node.body);
                self.expr(&node.orelse);
            }
            Expr::Dict(node) => {
                self.0.extend(
                    node.items
                        .iter()
                        .filter_map(|item| item.key.as_ref().map(Node::Expr)),
                );
                self.0
                    .extend(node.items.iter().map(|item| Node::Expr(&item.value)));
            }
            Expr::Set(node) => self.exprs(&node.elts),
            Expr::ListComp(node) => {
                self.expr(&node.elt);
                self.comprehensions(&node.generators);
            }
            Expr::SetComp(node) => {
                self.expr(&node.elt);
                self.comprehensions(&node.generators);
            }
            Expr::Generator(node) => {
                self.expr(&node.elt);
                self.comprehensions(&node.generators);
            }
            Expr::DictComp(node) => {
                self.optional(node.key.as_deref());
                self.expr(&node.value);
                self.comprehensions(&node.generators);
            }
            Expr::Await(node) => self.expr(&node.value),
            Expr::Yield(node) => self.optional(node.value.as_deref()),
            Expr::YieldFrom(node) => self.expr(&node.value),
            Expr::Compare(node) => self.exprs(&node.operands),
            Expr::Call(node) => {
                self.expr(&node.func);
                self.exprs(&node.arguments.args);
                self.0
                    .extend(node.arguments.keywords.iter().map(Node::Keyword));
            }
            Expr::FString(node) => self.interpolations(node.value.elements()),
            Expr::TString(node) => self.interpolations(node.value.elements()),
            Expr::Attribute(node) => self.expr(&node.value),
            Expr::Subscript(node) => {
                self.expr(&node.value);
                self.expr(&node.slice);
            }
            Expr::Starred(node) => self.expr(&node.value),
            Expr::List(node) => self.exprs(&node.elts),
            Expr::Tuple(node) => self.exprs(&node.elts),
            Expr::Slice(node) => {
                self.optional(node.lower.as_deref());
                self.optional(node.upper.as_deref());
                self.optional(node.step.as_deref());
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

    fn pattern(&mut self, pattern: &'a Pattern) {
        match pattern {
            Pattern::MatchValue(node) => self.expr(&node.value),
            Pattern::MatchSingleton(_) | Pattern::MatchStar(_) => {}
            Pattern::MatchSequence(node) => self.patterns(&node.patterns),
            Pattern::MatchMapping(node) => {
                self.exprs(&node.keys);
                self.patterns(&node.patterns);
            }
            Pattern::MatchClass(node) => {
                self.expr(&node.cls);
                self.patterns(&node.arguments.patterns);
                self.0.extend(
                    node.arguments
                        .keywords
                        .iter()
                        .map(|keyword| Node::Pattern(&keyword.pattern)),
                );
            }
            Pattern::MatchAs(node) => {
                if let Some(pattern) = node.pattern.as_deref() {
                    self.0.push(Node::Pattern(pattern));
                }
            }
            Pattern::MatchOr(node) => self.patterns(&node.patterns),
        }
    }

    fn type_param(&mut self, type_param: &'a TypeParam) {
        match type_param {
            TypeParam::TypeVar(node) => {
                self.optional(node.bound.as_deref());
                self.optional(node.default.as_deref());
            }
            TypeParam::ParamSpec(node) => self.optional(node.default.as_deref()),
            TypeParam::TypeVarTuple(node) => self.optional(node.default.as_deref()),
        }
    }
}
