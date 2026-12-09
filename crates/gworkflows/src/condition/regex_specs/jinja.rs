//! Literal patterns of the `regex_search` and `regex_replace` filters in a Jinja template
//! (`regex_validation.py:40-55`). The walk is RULE-1B's `templates/ast.rs` walk at 24205d18e8e,
//! unchanged, so that module replaces this one when the branches meet.

use minijinja::machinery::ast::{CallArg, Expr, Macro, Stmt};
use minijinja::machinery::parse;
use minijinja::syntax::SyntaxConfig;

/// Why a template's filter patterns cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateRefusal {
    /// The template does not parse.
    Syntax,
    /// A pattern literal holds a backslash. minijinja decodes some escapes differently from
    /// Python, so the value compiled here might not be the value Jinja2 renders.
    EscapedLiteral,
}

/// String-literal filter patterns in `find_all` order: parents before children, so an outer
/// filter's pattern precedes the pattern of the filter it wraps.
pub fn literal_patterns(source: &str) -> Result<Vec<String>, TemplateRefusal> {
    let root = parse(source, "<template>", SyntaxConfig::default())
        .map_err(|_| TemplateRefusal::Syntax)?;
    let mut literals = Vec::new();
    let mut escaped = false;
    walk_stmt(&root, &mut |expr| {
        let Expr::Filter(node) = expr else {
            return;
        };
        if !matches!(node.name, "regex_search" | "regex_replace") {
            return;
        }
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
            let span = constant.span();
            let text = source
                .get(span.start_offset as usize..span.end_offset as usize)
                .unwrap_or("\\");
            escaped |= text.contains('\\');
            literals.push(value.to_owned());
        }
    });
    if escaped {
        return Err(TemplateRefusal::EscapedLiteral);
    }
    Ok(literals)
}

/// Visit every expression in source order, parents before children.
fn walk_stmt<'a>(stmt: &'a Stmt<'a>, visit: &mut impl FnMut(&'a Expr<'a>)) {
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

fn walk_expr<'a>(expr: &'a Expr<'a>, visit: &mut impl FnMut(&'a Expr<'a>)) {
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
