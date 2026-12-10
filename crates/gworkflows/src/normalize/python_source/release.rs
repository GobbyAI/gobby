//! Iterative release of parsed trees.
//!
//! Dropping a deep tree through its own drop glue recurses once per level. Release detaches
//! every expression into a worklist before anything is dropped, so each node drops shallow.
//! Statement and pattern nesting stays bounded by the indentation and bracket limits.

use std::cell::RefCell;

use ruff_python_ast::visitor::transformer::{Transformer, walk_body, walk_expr};
use ruff_python_ast::{Expr, ExprNoneLiteral, Mod, ModExpression, ModModule};

pub(super) trait Release {
    fn release(&mut self);
}

/// Owns a tree and releases it iteratively when dropped.
pub(super) struct Released<T: Release>(pub(super) T);

impl<T: Release> Drop for Released<T> {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub(super) fn discard(mut tree: Mod) {
    tree.release();
}

impl Release for Mod {
    fn release(&mut self) {
        match self {
            Mod::Module(module) => module.release(),
            Mod::Expression(expression) => expression.release(),
        }
    }
}

impl Release for ModModule {
    fn release(&mut self) {
        let detach = Detach::default();
        walk_body(&detach, &mut self.body);
        detach.drain();
    }
}

impl Release for ModExpression {
    fn release(&mut self) {
        let detach = Detach::default();
        detach.visit_expr(&mut self.body);
        detach.drain();
    }
}

#[derive(Default)]
struct Detach {
    detached: RefCell<Vec<Expr>>,
}

impl Transformer for Detach {
    fn visit_expr(&self, expr: &mut Expr) {
        let leaf = Expr::NoneLiteral(ExprNoneLiteral::default());
        self.detached
            .borrow_mut()
            .push(std::mem::replace(expr, leaf));
    }
}

impl Detach {
    fn drain(self) {
        loop {
            let next = self.detached.borrow_mut().pop();
            let Some(mut expr) = next else {
                return;
            };
            // Detach this node's children, then drop the node with only leaves below it.
            walk_expr(&self, &mut expr);
        }
    }
}
