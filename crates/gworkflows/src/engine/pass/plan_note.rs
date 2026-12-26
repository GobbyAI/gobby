//! The note of an admitted plan write: the resolved targets that a blocking rule let through
//! only because its plan write check, or its workspace check, said yes. Every doubt leaves no
//! note, and the reader then asks a person.

use std::path::PathBuf;

use gobby_sessions::approval_policy::AdmittedWrite;

use super::{PassError, PassMode, PassScope, Run, is_block};
use crate::condition::helpers::{self, PLAN_WRITE_CHECK, PlanWriteCheck, WRITE_PATHS_WITHIN};
use crate::condition::value::{Value, py_eq, truthy};
use crate::condition::{Args, HelperError, HelperFuture, Scope};
use crate::engine::compiled::CompiledRule;
use crate::engine::selection::effect_matches_event;
use crate::seams::NodeCheckoutBackend;

/// What one pass learned about the call's plan write.
#[derive(Default)]
pub(in crate::engine) struct PlanNote {
    admitted: Option<Vec<PathBuf>>,
    /// A plan write check said no in a blocking rule for this event, applied or not.
    refused: bool,
    spoiled: bool,
}

impl PlanNote {
    /// A condition, expression or template of the pass failed.
    pub(super) fn spoil(&mut self) {
        self.spoiled = true;
    }

    fn admit(&mut self, targets: Vec<PathBuf>) {
        if self.admitted.as_ref().is_some_and(|seen| *seen != targets) {
            self.spoil();
        }
        self.admitted = Some(targets);
    }

    pub(super) fn into_write(self) -> Option<AdmittedWrite> {
        let targets = self.admitted.filter(|_| !self.spoiled)?;
        Some(AdmittedWrite {
            targets,
            is_plan: !self.refused,
        })
    }
}

/// One helper call of a condition and its answer.
struct Call {
    name: String,
    args: Args,
    answer: Result<Value, HelperError>,
}

impl Call {
    fn is(&self, name: &str, args: &Args) -> bool {
        let same = |a: &Value, b: &Value| py_eq(a, b).unwrap_or(false);
        self.name == name
            && self.args.positional.len() == args.positional.len()
            && self.args.keywords.len() == args.keywords.len()
            && self
                .args
                .positional
                .iter()
                .zip(&args.positional)
                .all(|(a, b)| same(a, b))
            && self
                .args
                .keywords
                .iter()
                .zip(&args.keywords)
                .all(|((a_name, a), (b_name, b))| a_name == b_name && same(a, b))
    }
}

/// The first evaluation of a condition, kept so that the second one repeats no read.
struct Recorded<'r, 's, 'q, 't, 'i, 'c, B: NodeCheckoutBackend> {
    scope: PassScope<'s, 'q, 't, 'i, 'c, B>,
    calls: &'r mut Vec<Call>,
    /// Each plan write check that ran.
    checks: &'r mut Vec<PlanWriteCheck>,
}

impl<B: NodeCheckoutBackend + Send> Scope for Recorded<'_, '_, '_, '_, '_, '_, B> {
    fn variable(&self, name: &str) -> Option<Value> {
        self.scope.variable(name)
    }

    fn has_function(&self, name: &str) -> bool {
        self.scope.has_function(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        let kept = args.clone();
        let calls = &mut *self.calls;
        let answer: HelperFuture<'a> = match self.scope.input.path_host {
            Some(host) if name == PLAN_WRITE_CHECK => {
                let checked = helpers::check_plan_write(self.scope.reads, host, &args);
                let answer = checked.map(|check| {
                    let allowed = check.allowed;
                    self.checks.push(check);
                    Value::Bool(allowed)
                });
                Box::pin(async move { answer })
            }
            _ => self.scope.call(name, args),
        };
        Box::pin(async move {
            let answer = answer.await;
            calls.push(Call {
                name: name.to_owned(),
                args: kept,
                answer: answer.clone(),
            });
            answer
        })
    }
}

/// The second evaluation: both path checks say no, and every other helper keeps its answer.
struct Refusing<'r, 's, 'q, 't, 'i, 'c, B: NodeCheckoutBackend> {
    scope: PassScope<'s, 'q, 't, 'i, 'c, B>,
    calls: &'r [Call],
}

impl<B: NodeCheckoutBackend + Send> Scope for Refusing<'_, '_, '_, '_, '_, '_, B> {
    fn variable(&self, name: &str) -> Option<Value> {
        self.scope.variable(name)
    }

    fn has_function(&self, name: &str) -> bool {
        self.scope.has_function(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        if matches!(name, PLAN_WRITE_CHECK | WRITE_PATHS_WITHIN) {
            return Box::pin(async { Ok(Value::Bool(false)) });
        }
        if let Some(call) = self.calls.iter().find(|call| call.is(name, &args)) {
            let answer = call.answer.clone();
            return Box::pin(async move { answer });
        }
        // The first evaluation skipped this helper by short circuit.
        self.scope.call(name, args)
    }
}

/// The targets every check of the condition resolved alike.
fn agreed(mut checks: Vec<PlanWriteCheck>) -> Option<Vec<PathBuf>> {
    let last = checks.pop()?.targets?;
    checks
        .iter()
        .all(|check| check.targets.as_ref() == Some(&last))
        .then_some(last)
}

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// The rule's own condition. A full pass also notes the targets when the rule would block
    /// this event had both path checks said no.
    pub(super) async fn rule_condition(&mut self, rule: &CompiledRule) -> Result<bool, PassError> {
        let fail_closed = rule.effects.iter().any(is_block);
        let guards = self.mode == PassMode::Full
            && rule
                .body
                .when
                .as_deref()
                .is_some_and(|when| when.contains(PLAN_WRITE_CHECK))
            && rule.effects.iter().any(|effect| {
                is_block(effect)
                    && effect.when.is_none()
                    && effect_matches_event(effect, self.input.data)
            });
        let condition = match &rule.when {
            Some(Ok(condition)) if guards => condition,
            when => return self.condition(when.as_ref(), fail_closed).await,
        };
        let (mut calls, mut checks) = (Vec::new(), Vec::new());
        let value = condition
            .evaluate(&mut Recorded {
                scope: self.scope(),
                calls: &mut calls,
                checks: &mut checks,
            })
            .await;
        let passed = matches!(&value, Ok(value) if !truthy(value));
        let holds = self.judged(value, fail_closed)?;
        self.plan.refused |= checks.iter().any(|check| !check.allowed);
        if passed && let Some(targets) = agreed(checks) {
            let refused = condition
                .evaluate(&mut Refusing {
                    scope: self.scope(),
                    calls: &calls,
                })
                .await;
            if refused.is_ok_and(|value| truthy(&value)) {
                self.plan.admit(targets);
            }
        }
        Ok(holds)
    }
}
