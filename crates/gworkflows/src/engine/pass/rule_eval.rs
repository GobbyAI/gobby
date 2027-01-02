//! Rule conditions, run-time expressions and templates, evaluated for the rule in hand. A
//! failure names that rule and its error kind in the log, and nothing else: no reason text,
//! no input and no value.

use serde_json::Value as Json;

use super::{PassError, Run};
use crate::condition::value::{Value, truthy};
use crate::condition::{ConditionError, Deterministic};
use crate::engine::TemplateRefusal;
use crate::engine::compiled::CompiledCondition;
use crate::normalize::rule_tool_input_error;
use crate::seams::NodeCheckoutBackend;
use crate::templates::RenderError;

use super::context::context_map;

const TARGET: &str = "gobby.workflows.rules";

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// Take up a selected rule whose effects match the event; its condition is evaluated next.
    pub(in crate::engine) fn select_rule(&mut self, name: &str) {
        self.rule_name.clear();
        self.rule_name.push_str(name);
        tracing::trace!(target: TARGET, rule = %name, "rule evaluated");
    }

    /// A rule or effect condition. An absent condition holds; a failed one holds only when
    /// `fail_closed`; a deadline or cancellation ends the pass.
    pub(in crate::engine) async fn condition(
        &mut self,
        condition: Option<&CompiledCondition>,
        fail_closed: bool,
    ) -> Result<bool, PassError> {
        let Some(condition) = condition else {
            return Ok(true);
        };
        let condition = match condition {
            Ok(condition) => condition,
            Err(error) => {
                self.condition_failed(error);
                return Ok(fail_closed);
            }
        };
        let value = self.evaluate(condition).await;
        self.judged(value, fail_closed)
    }

    /// What a condition's evaluation decides.
    pub(super) fn judged(
        &mut self,
        value: Result<Value, ConditionError>,
        fail_closed: bool,
    ) -> Result<bool, PassError> {
        match value {
            Ok(value) => Ok(truthy(&value)),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(PassError::DeadlineExceeded)
            }
            Err(error) => {
                self.condition_failed(&error);
                Ok(fail_closed)
            }
        }
    }

    /// Evaluate an expression the pass compiles at run time (`set_variable` values).
    pub(in crate::engine) async fn expression(
        &mut self,
        source: &str,
    ) -> Result<Option<Json>, PassError> {
        let condition = match self.rules.compile_condition(source) {
            Ok(condition) => condition,
            Err(error) => {
                self.condition_failed(&error);
                return Ok(None);
            }
        };
        match self.evaluate(&condition).await {
            Ok(value) => Ok(Some(value.to_json())),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(PassError::DeadlineExceeded)
            }
            Err(error) => {
                self.condition_failed(&error);
                Ok(None)
            }
        }
    }

    /// Render a rule template; text without template syntax is returned as is. A deadline and a
    /// template the sandbox refuses end the pass; any other render failure yields the source
    /// text (templating.py:318-325).
    pub(in crate::engine) async fn render(&mut self, source: &str) -> Result<String, PassError> {
        if !source.contains("{{") && !source.contains("{%") {
            return Ok(source.to_owned());
        }
        let context = context_map(
            self.input,
            self.facts,
            &self.variables,
            self.source,
            &self.event,
        );
        let templates = self.rules.shared_templates();
        match templates
            .render_rule_with_scope(
                source,
                context,
                rule_tool_input_error(self.input.data),
                &mut self.scope(),
            )
            .await
        {
            Ok(text) => Ok(text),
            Err(RenderError::DeadlineExceeded) => Err(PassError::DeadlineExceeded),
            Err(RenderError::Template(kind)) => Ok(self.template_failed(&kind, source)),
            Err(RenderError::Undefined(_)) => Ok(self.template_failed("UndefinedError", source)),
            Err(RenderError::Security(detail)) => {
                self.template_failed("SecurityError", source);
                Err(PassError::TemplateRefused(TemplateRefusal(detail)))
            }
        }
    }

    /// Log a failed render by rule and kind, and answer the source text.
    fn template_failed(&mut self, kind: &str, source: &str) -> String {
        self.plan.spoil();
        tracing::warn!(target: TARGET, rule = %self.rule_name, kind, "rule template failed");
        source.to_owned()
    }

    fn condition_failed(&mut self, error: &ConditionError) {
        self.plan.spoil();
        if let ConditionError::Deterministic(Deterministic { cause, .. }) = error {
            tracing::warn!(
                target: TARGET,
                rule = %self.rule_name,
                kind = ?cause,
                "rule condition failed"
            );
        }
    }
}
