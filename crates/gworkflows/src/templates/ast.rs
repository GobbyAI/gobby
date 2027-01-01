//! Template AST walks: the literal regex inventory, Jinja2's compile-time filter
//! and test name check, and Jinja2's wording for strict-undefined errors.

use std::ops::Range;

use gobby_runtime::pystr;
use minijinja::machinery::ast::{CallArg, Expr, Macro, Stmt};
use minijinja::machinery::{Span, parse};
use minijinja::syntax::SyntaxConfig;

use super::sandbox::{self, py_type_name};
use super::{CompileError, LiteralPattern, RegexFilter, RenderError, TemplateMode};

pub(super) fn parse_source(source: &str) -> Result<Stmt<'_>, CompileError> {
    parse(source, "<template>", SyntaxConfig::default())
        .map_err(|error| CompileError::Syntax(error.to_string()))
}

fn offsets(span: Span) -> Range<usize> {
    span.start_offset as usize..span.end_offset as usize
}

/// Visit every expression in source order, parents before children.
pub(super) fn walk_stmt<'a>(stmt: &'a Stmt<'a>, visit: &mut impl FnMut(&'a Expr<'a>)) {
    match stmt {
        Stmt::Template(node) => walk_body(&node.children, visit),
        Stmt::EmitExpr(node) => walk_expr(&node.expr, visit),
        Stmt::EmitRaw(_) => {}
        Stmt::ForLoop(node) => {
            walk_expr(&node.target, visit);
            walk_expr(&node.iter, visit);
            if let Some(filter) = &node.filter_expr {
                walk_expr(filter, visit);
            }
            walk_body(&node.body, visit);
            walk_body(&node.else_body, visit);
        }
        Stmt::IfCond(node) => {
            walk_expr(&node.expr, visit);
            walk_body(&node.true_body, visit);
            walk_body(&node.false_body, visit);
        }
        Stmt::WithBlock(node) => {
            for (target, value) in &node.assignments {
                walk_expr(target, visit);
                walk_expr(value, visit);
            }
            walk_body(&node.body, visit);
        }
        Stmt::Set(node) => {
            walk_expr(&node.target, visit);
            walk_expr(&node.expr, visit);
        }
        Stmt::SetBlock(node) => {
            walk_expr(&node.target, visit);
            if let Some(filter) = &node.filter {
                walk_expr(filter, visit);
            }
            walk_body(&node.body, visit);
        }
        Stmt::AutoEscape(node) => {
            walk_expr(&node.enabled, visit);
            walk_body(&node.body, visit);
        }
        Stmt::FilterBlock(node) => {
            walk_expr(&node.filter, visit);
            walk_body(&node.body, visit);
        }
        Stmt::Block(node) => walk_body(&node.body, visit),
        Stmt::Import(node) => {
            walk_expr(&node.expr, visit);
            walk_expr(&node.name, visit);
        }
        Stmt::FromImport(node) => {
            walk_expr(&node.expr, visit);
            for (name, alias) in &node.names {
                walk_expr(name, visit);
                if let Some(alias) = alias {
                    walk_expr(alias, visit);
                }
            }
        }
        Stmt::Extends(node) => walk_expr(&node.name, visit),
        Stmt::Include(node) => walk_expr(&node.name, visit),
        Stmt::Macro(node) => walk_macro(node, visit),
        Stmt::CallBlock(node) => {
            walk_expr(&node.call.expr, visit);
            walk_args(&node.call.args, visit);
            walk_macro(&node.macro_decl, visit);
        }
        Stmt::Do(node) => {
            walk_expr(&node.call.expr, visit);
            walk_args(&node.call.args, visit);
        }
    }
}

fn walk_body<'a>(stmts: &'a [Stmt<'a>], visit: &mut impl FnMut(&'a Expr<'a>)) {
    for stmt in stmts {
        walk_stmt(stmt, visit);
    }
}

fn walk_macro<'a>(node: &'a Macro<'a>, visit: &mut impl FnMut(&'a Expr<'a>)) {
    for expr in node.args.iter().chain(&node.defaults) {
        walk_expr(expr, visit);
    }
    walk_body(&node.body, visit);
}

fn walk_args<'a>(args: &'a [CallArg<'a>], visit: &mut impl FnMut(&'a Expr<'a>)) {
    for arg in args {
        match arg {
            CallArg::Pos(expr)
            | CallArg::Kwarg(_, expr)
            | CallArg::PosSplat(expr)
            | CallArg::KwargSplat(expr) => walk_expr(expr, visit),
        }
    }
}

pub(super) fn walk_expr<'a>(expr: &'a Expr<'a>, visit: &mut impl FnMut(&'a Expr<'a>)) {
    visit(expr);
    match expr {
        Expr::Var(_) | Expr::Const(_) => {}
        Expr::Slice(node) => {
            walk_expr(&node.expr, visit);
            for part in [&node.start, &node.stop, &node.step].into_iter().flatten() {
                walk_expr(part, visit);
            }
        }
        Expr::UnaryOp(node) => walk_expr(&node.expr, visit),
        Expr::BinOp(node) => {
            walk_expr(&node.left, visit);
            walk_expr(&node.right, visit);
        }
        Expr::Compare(node) => {
            walk_expr(&node.expr, visit);
            for op in &node.ops {
                walk_expr(&op.expr, visit);
            }
        }
        Expr::IfExpr(node) => {
            walk_expr(&node.test_expr, visit);
            walk_expr(&node.true_expr, visit);
            if let Some(other) = &node.false_expr {
                walk_expr(other, visit);
            }
        }
        Expr::Filter(node) => {
            if let Some(input) = &node.expr {
                walk_expr(input, visit);
            }
            walk_args(&node.args, visit);
        }
        Expr::Test(node) => {
            walk_expr(&node.expr, visit);
            walk_args(&node.args, visit);
        }
        Expr::GetAttr(node) => walk_expr(&node.expr, visit),
        Expr::GetItem(node) => {
            walk_expr(&node.expr, visit);
            walk_expr(&node.subscript_expr, visit);
        }
        Expr::Call(node) => {
            walk_expr(&node.expr, visit);
            walk_args(&node.args, visit);
        }
        Expr::List(node) => node.items.iter().for_each(|item| walk_expr(item, visit)),
        Expr::Tuple(node) => node.items.iter().for_each(|item| walk_expr(item, visit)),
        Expr::Map(node) => {
            for (key, value) in node.keys.iter().zip(&node.values) {
                walk_expr(key, visit);
                walk_expr(value, visit);
            }
        }
    }
}

/// Jinja2 refuses an unknown filter or test when it compiles a template.
pub(super) fn check_names(source: &str, mode: TemplateMode) -> Result<(), CompileError> {
    let root = parse_source(source)?;
    let mode_filters = match mode {
        TemplateMode::Rule | TemplateMode::StrictWorkflow => sandbox::RULE_FILTERS,
        TemplateMode::Prompt => sandbox::PROMPT_FILTERS,
    };
    let mut unknown = None;
    walk_stmt(&root, &mut |expr| {
        let found = match expr {
            Expr::Filter(node)
                if !sandbox::JINJA_FILTERS.contains(&node.name)
                    && !mode_filters.contains(&node.name) =>
            {
                Some(format!("No filter named {}.", pystr::repr(node.name)))
            }
            Expr::Test(node) if !sandbox::JINJA_TESTS.contains(&node.name) => {
                Some(format!("No test named {}.", pystr::repr(node.name)))
            }
            _ => None,
        };
        if unknown.is_none() {
            unknown = found;
        }
    });
    unknown.map_or(Ok(()), |detail| Err(CompileError::UnknownName(detail)))
}

pub(super) fn check_untrusted_output(source: &str, fields: &[&str]) -> Result<(), RenderError> {
    if fields.is_empty() {
        return Ok(());
    }
    let root = parse_source(source).map_err(|error| RenderError::Template(error.to_string()))?;
    let Stmt::Template(template) = root else {
        return Err(RenderError::Template(
            "Expected a prompt template".to_owned(),
        ));
    };
    for statement in &template.children {
        // Only top-level emission leaves the protected output outside any capture
        // or transformation. The filter must be the last operation on the value.
        if let Stmt::EmitExpr(output) = statement
            && let Expr::Filter(filter) = &output.expr
            && filter.name == "untrusted"
            && filter.expr.is_some()
            && filter.args.is_empty()
        {
            continue;
        }
        let mut unguarded = None;
        walk_stmt(statement, &mut |expression| {
            if unguarded.is_none()
                && let Expr::Var(variable) = expression
                && fields.contains(&variable.id)
            {
                unguarded = Some(variable.id);
            }
        });
        if let Some(field) = unguarded {
            return Err(RenderError::Security(format!(
                "Prompt field {field:?} must be emitted through the outermost untrusted filter"
            )));
        }
    }
    Ok(())
}

/// The bare names a template calls, and the names its macros define.
pub(super) struct CallNames {
    pub calls: Vec<String>,
    pub macros: Vec<String>,
}

fn push_callee(expr: &Expr<'_>, calls: &mut Vec<String>) {
    if let Expr::Var(var) = expr {
        calls.push(var.id.to_owned());
    }
}

/// Every call whose callee is a bare name, as Jinja2's `find_all(nodes.Call)` with a `Name`
/// node: call expressions, `{% do %}` and `{% call %}` targets. Macro names are collected
/// beside them, since Python admits a call to a macro the template defines.
pub(super) fn call_names(source: &str) -> Result<CallNames, CompileError> {
    let root = parse_source(source)?;
    let mut calls = Vec::new();
    let mut macros = Vec::new();
    walk_stmt(&root, &mut |expr| {
        if let Expr::Call(call) = expr {
            push_callee(&call.expr, &mut calls);
        }
    });
    each_stmt(&root, &mut |stmt| match stmt {
        Stmt::Macro(node) => macros.push(node.name.to_owned()),
        Stmt::CallBlock(node) => push_callee(&node.call.expr, &mut calls),
        Stmt::Do(node) => push_callee(&node.call.expr, &mut calls),
        _ => {}
    });
    Ok(CallNames { calls, macros })
}

/// Visit every statement, parents before children, in no particular order otherwise.
pub(super) fn each_stmt<'a>(root: &'a Stmt<'a>, visit: &mut impl FnMut(&'a Stmt<'a>)) {
    let mut stack = vec![root];
    while let Some(stmt) = stack.pop() {
        visit(stmt);
        let bodies: [&[Stmt<'_>]; 2] = match stmt {
            Stmt::Template(node) => [&node.children, &[]],
            Stmt::ForLoop(node) => [&node.body, &node.else_body],
            Stmt::IfCond(node) => [&node.true_body, &node.false_body],
            Stmt::WithBlock(node) => [&node.body, &[]],
            Stmt::SetBlock(node) => [&node.body, &[]],
            Stmt::AutoEscape(node) => [&node.body, &[]],
            Stmt::FilterBlock(node) => [&node.body, &[]],
            Stmt::Block(node) => [&node.body, &[]],
            Stmt::Macro(node) => [&node.body, &[]],
            Stmt::CallBlock(node) => [&node.macro_decl.body, &[]],
            _ => [&[], &[]],
        };
        stack.extend(bodies.into_iter().flatten());
    }
}

/// String-literal patterns of the workflow regex filters, ordered by position.
pub(super) fn literal_patterns(source: &str) -> Result<Vec<LiteralPattern>, CompileError> {
    let root = parse_source(source)?;
    let mut literals = Vec::new();
    walk_stmt(&root, &mut |expr| {
        let Expr::Filter(node) = expr else {
            return;
        };
        let filter = match node.name {
            "regex_search" => RegexFilter::Search,
            "regex_replace" => RegexFilter::Replace,
            _ => return,
        };
        let pattern = match node.args.first() {
            Some(CallArg::Pos(expr)) => Some(expr),
            _ => node.args.iter().find_map(|arg| match arg {
                CallArg::Kwarg("pattern", expr) => Some(expr),
                _ => None,
            }),
        };
        if let Some(Expr::Const(constant)) = pattern
            && let Some(value) = constant.value.as_str()
        {
            literals.push(LiteralPattern {
                filter,
                pattern: value.to_owned(),
                literal_span: offsets(constant.span()),
            });
        }
    });
    check_literals(&root, source)?;
    literals.sort_by_key(|literal| literal.literal_span.start);
    Ok(literals)
}

/// Refuse a string literal whose value differs from Python's decoding of its text.
///
/// minijinja decodes some escapes differently from Python (`\/`, `\a`, `\v`, `\U`, a
/// backslash before a newline or a non-ASCII character) and joins adjacent literals
/// into one constant whose span covers both. Refusing every such literal makes the
/// value a compile check reads the value that renders.
fn check_literals(root: &Stmt<'_>, source: &str) -> Result<(), CompileError> {
    let mut refused = None;
    walk_stmt(root, &mut |expr| {
        let Expr::Const(constant) = expr else {
            return;
        };
        let Some(value) = constant.value.as_str() else {
            return;
        };
        let literal_span = offsets(constant.span());
        let quoted = source.get(literal_span.clone()).unwrap_or_default();
        let detail = match python_literal(quoted) {
            Ok(python) if python == value => return,
            Ok(_) => "decodes differently in Python".to_owned(),
            Err(detail) => detail,
        };
        if refused.is_none() {
            refused = Some(CompileError::Literal {
                literal_span,
                detail,
            });
        }
    });
    refused.map_or(Ok(()), Err)
}

/// Python's value for one quoted string literal; adjacent literals do not qualify.
fn python_literal(quoted: &str) -> Result<String, String> {
    let mut chars = quoted.chars();
    match (chars.next(), chars.next_back()) {
        (Some(open @ ('\'' | '"')), Some(close)) if open == close => {
            python_unescape(chars.as_str())
        }
        _ => Err("is not one quoted literal".to_owned()),
    }
}

/// Python's decoding must agree with the value minijinja renders (see `check_literals`).
pub(super) fn check_source_literals(source: &str) -> Result<(), CompileError> {
    check_literals(&parse_source(source)?, source)
}

// Jinja2 decodes a string literal with Python's `unicode-escape` codec after
// normalizing newlines and backslash-escaping non-ASCII characters.
fn python_unescape(body: &str) -> Result<String, String> {
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut output = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    let hex = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>, width: usize| {
        let digits: String = (0..width).filter_map(|_| chars.next()).collect();
        if digits.len() != width || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "truncated \\{width}-digit escape in string literal"
            ));
        }
        u32::from_str_radix(&digits, 16)
            .ok()
            .and_then(char::from_u32)
            .ok_or_else(|| "escape out of range in string literal".to_owned())
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            output.push(c);
            continue;
        }
        match chars.next() {
            None => return Err("string literal ends with a backslash".into()),
            Some('\n') => {}
            Some(c @ ('\\' | '\'' | '"')) => output.push(c),
            Some('a') => output.push('\x07'),
            Some('b') => output.push('\x08'),
            Some('f') => output.push('\x0c'),
            Some('n') => output.push('\n'),
            Some('r') => output.push('\r'),
            Some('t') => output.push('\t'),
            Some('v') => output.push('\x0b'),
            Some(first @ '0'..='7') => {
                let mut value = first.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|c| c.to_digit(8)) {
                        Some(digit) => {
                            value = value * 8 + digit;
                            chars.next();
                        }
                        None => break,
                    }
                }
                output.push(char::from_u32(value).unwrap_or('\0'));
            }
            Some('x') => output.push(hex(&mut chars, 2)?),
            Some('u') => output.push(hex(&mut chars, 4)?),
            Some('U') => output.push(hex(&mut chars, 8)?),
            Some('N') => return Err("named Unicode escapes are not supported".into()),
            // backslashreplace turned the character into an escape, so the
            // backslash escapes the backslash and the escape stays as text.
            Some(other) if !other.is_ascii() => {
                let code = u32::from(other);
                output.push('\\');
                output.push_str(&match code {
                    0..=0xff => format!("x{code:02x}"),
                    0x100..=0xffff => format!("u{code:04x}"),
                    _ => format!("U{code:08x}"),
                });
            }
            Some(other) => {
                output.push('\\');
                output.push(other);
            }
        }
    }
    Ok(output)
}

/// Which sub-expressions [`undefined_message`] may evaluate to name an undefined value's owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Evaluate {
    /// Any base expression.
    Any,
    /// Only a name followed by attribute or constant-subscript lookups, which costs a lookup
    /// per step. A bounded render uses this: evaluation starts a fresh VM with its own fuel, so
    /// an arbitrary base would run outside the render's budget. A message that would need any
    /// other base is not produced, and the caller's generic undefined message stands.
    PathsOnly,
}

/// Jinja2's message for the undefined value an error at `range` produced.
/// `evaluate` renders a sub-expression of `source` in the same context.
pub(super) fn undefined_message(
    source: &str,
    range: Range<usize>,
    bases: Evaluate,
    evaluate: impl Fn(&str) -> Option<minijinja::Value>,
) -> Option<String> {
    let root = parse_source(source).ok()?;
    let mut found = None;
    walk_stmt(&root, &mut |expr| {
        if found.is_none() && expr_span(expr).is_some_and(|span| offsets(span) == range) {
            found = Some(expr);
        }
    });
    describe(source, found?, bases, &evaluate)
}

/// Whether `expr` is a name followed only by attribute or constant-subscript lookups.
fn is_path(expr: &Expr<'_>) -> bool {
    match expr {
        Expr::Var(_) => true,
        Expr::GetAttr(node) => is_path(&node.expr),
        Expr::GetItem(node) => matches!(node.subscript_expr, Expr::Const(_)) && is_path(&node.expr),
        _ => false,
    }
}

fn describe(
    source: &str,
    expr: &Expr<'_>,
    bases: Evaluate,
    evaluate: &impl Fn(&str) -> Option<minijinja::Value>,
) -> Option<String> {
    let (base, key) = match expr {
        Expr::Var(node) => return Some(format!("{} is undefined", pystr::repr(node.id))),
        Expr::GetAttr(node) => (&node.expr, Ok(node.name.to_owned())),
        Expr::GetItem(node) => match &node.subscript_expr {
            Expr::Const(constant) => match constant.value.as_str() {
                Some(name) => (&node.expr, Ok(name.to_owned())),
                None => (&node.expr, Err(constant.value.to_string())),
            },
            _ => return None,
        },
        _ => return None,
    };
    if bases == Evaluate::PathsOnly && !is_path(base) {
        return None;
    }
    let value = evaluate(&source[offsets(expr_span(base)?)]);
    let Some(value) = value.filter(|value| !value.is_undefined()) else {
        return describe(source, base, bases, evaluate);
    };
    let owner = if value.is_none() {
        "None".to_owned()
    } else {
        format!("{} object", py_type_name(&value))
    };
    Some(match key {
        Ok(name) => format!(
            "{} has no attribute {}",
            pystr::repr(&owner),
            pystr::repr(&name)
        ),
        Err(index) => format!("{} has no element {index}", pystr::repr(&owner)),
    })
}

fn expr_span(expr: &Expr<'_>) -> Option<Span> {
    Some(match expr {
        Expr::Var(node) => node.span(),
        Expr::Const(node) => node.span(),
        Expr::GetAttr(node) => node.span(),
        Expr::GetItem(node) => node.span(),
        Expr::Filter(node) => node.span(),
        Expr::Call(node) => node.span(),
        _ => return None,
    })
}
