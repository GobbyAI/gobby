//! Dry condition checks for the HTTP rule registry. Runtime data and effects are never read.

use std::cell::RefCell;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_sessions::variables::{RESERVED, RESERVED_PREFIXES};
use gobby_templates::sync::rules::{
    PreparedRule, PublishError, RuleWrite, validate_regex_cap_in_pool,
};
use serde_json::{Value, json};

use super::views;
use crate::condition::helpers::is_helper;
use crate::condition::regex_specs::string_regex_specs;
use crate::condition::{
    Args, Cause, Condition, ConditionError, HelperError, HelperFuture, Scope, Vocabulary,
};
use crate::definitions::{RuleDefinitionBody, variable_write_targets};
use crate::normalize::python_source::parse_expression;

#[derive(Default)]
pub(super) struct DryRun {
    pub warnings: Vec<Value>,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct DryScope {
    missing: RefCell<Option<String>>,
}

impl Scope for DryScope {
    fn variable(&self, name: &str) -> Option<crate::condition::value::Value> {
        if !is_helper(name) {
            *self.missing.borrow_mut() = Some(format!("Runtime variable '{name}' is unavailable"));
        }
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        *self.missing.get_mut() = Some(format!("Helper '{name}' requires runtime context"));
        Box::pin(async { Err(HelperError::UnavailableReader) })
    }
}

impl DryRun {
    async fn condition(&mut self, field: &str, expression: Option<&str>) {
        let Some(expression) = expression else { return };
        let prepared =
            match Condition::prepare_with_parser(expression, &is_helper, &parse_expression) {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.errors
                        .push(format!("{field}: Invalid expression: {}", reason(error)));
                    return;
                }
            };
        let mut scope = DryScope::default();
        match prepared.evaluate(&mut scope).await {
            Ok(_) => {}
            Err(ConditionError::Deterministic(error))
                if matches!(error.cause, Cause::Binding | Cause::UnavailableReader) =>
            {
                self.warnings.push(json!({
                    "field": field,
                    "code": "unresolved",
                    "message": format!("Invalid expression: {}", scope.missing.into_inner().unwrap_or_else(|| error.reason.to_string())),
                }));
            }
            Err(error) => self
                .errors
                .push(format!("{field}: Invalid expression: {}", reason(error))),
        }
    }
}

fn reason(error: ConditionError) -> &'static str {
    match error {
        ConditionError::Deterministic(error) => error.reason,
        ConditionError::Deadline => "deadline exceeded",
        ConditionError::Cancelled => "cancelled",
    }
}

#[derive(Default)]
struct AttestationFunctions(RefCell<Option<String>>);

impl Vocabulary for AttestationFunctions {
    fn admits(&self, name: &str) -> bool {
        if matches!(name, "len" | "any" | "all") {
            return true;
        }
        *self.0.borrow_mut() = Some(name.to_owned());
        false
    }

    fn with_builtins(&self) -> bool {
        false
    }
}

pub(super) fn check_attestation_applicability(
    definition: &RuleDefinitionBody,
) -> Result<(), String> {
    let Some(expression) = definition
        .attestation_shape
        .as_ref()
        .and_then(|shape| shape.applies_when.as_deref())
    else {
        return Ok(());
    };
    let functions = AttestationFunctions::default();
    Condition::prepare_with_parser(expression, &functions, &parse_expression)
        .map(drop)
        .map_err(|error| match functions.0.into_inner() {
            Some(name) => format!(
                "attestation_shape.applies_when: {}: '{name}'",
                reason(error)
            ),
            None => format!("attestation_shape.applies_when: {}", reason(error)),
        })
}

pub(super) async fn dry_run(name: &str, definition: &RuleDefinitionBody) -> DryRun {
    let mut report = DryRun::default();
    let label_length = name.chars().count() + "rule:".len();
    if label_length > 200 {
        report.errors.push(format!(
            "name: rule '{name}' makes a {label_length}-character context label; the limit is 200"
        ));
        return report;
    }
    report.condition("when", definition.when.as_deref()).await;
    for (index, effect) in definition.effects.iter().enumerate() {
        report
            .condition(&format!("effects.{index}.when"), effect.when.as_deref())
            .await;
        report
            .condition(
                &format!("effects.{index}.recovery_when"),
                effect.recovery_when.as_deref(),
            )
            .await;
    }
    report
}

pub(super) async fn stored_warnings(
    name: &str,
    body: &serde_json::Map<String, Value>,
) -> Vec<Value> {
    match RuleDefinitionBody::parse(&Value::Object(body.clone())) {
        Ok(definition) => dry_run(name, &definition).await.warnings,
        Err(_) => Vec::new(),
    }
}

pub(super) fn reserved_writer(body: &serde_json::Map<String, Value>) -> Option<String> {
    views::effects(body)
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .flat_map(variable_write_targets)
        .find(|name| {
            RESERVED.contains(&name.as_str())
                || RESERVED_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(*prefix))
        })
}

#[derive(Debug)]
pub(super) enum CapFailure {
    Refused(String),
    Store(TransactionError),
}

pub(super) async fn check_cap(
    txn: &Transaction<'_>,
    name: &str,
    body: &Value,
    existing_id: Option<&str>,
) -> Result<(), CapFailure> {
    let rule = RuleWrite {
        name,
        definition: PreparedRule {
            body: body.clone(),
            description: None,
            enabled: true,
            priority: "100".into(),
            tags: Vec::new(),
        },
        project_id: None,
        sources: None,
        sync_tag: "",
        override_bundled: false,
    };
    // Admission reports extraction failures with field paths. The cap pass checks
    // the literals it can identify, including when another field fails extraction.
    let extract = |value: &str| {
        string_regex_specs(value, "", &parse_expression)
            .unwrap_or_default()
            .into_iter()
            .map(|spec| spec.pattern)
            .collect()
    };
    validate_regex_cap_in_pool(txn, &rule, &body.to_string(), existing_id, &extract)
        .await
        .map_err(|error| match error {
            PublishError::RegexCap(message) => CapFailure::Refused(message),
            error @ PublishError::CapNotJson => CapFailure::Refused(error.to_string()),
            PublishError::Pool(error) => CapFailure::Store(error),
            PublishError::Database(error) => CapFailure::Store(TransactionError::Server(error)),
        })
}
