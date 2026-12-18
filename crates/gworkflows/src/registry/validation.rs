//! Dry checks for the HTTP rule registry, over the shared rule validator. Runtime data and
//! effects are never read.

use std::cell::RefCell;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_sessions::variables::{RESERVED, RESERVED_PREFIXES};
use gobby_templates::sync::rules::{
    PreparedRule, PublishError, RuleWrite, validate_regex_cap_in_pool,
};
use serde_json::{Value, json};

use super::views;
use crate::condition::regex_specs::string_regex_specs;
use crate::condition::{Condition, ConditionError, Vocabulary};
use crate::definitions::{RuleDefinitionBody, variable_write_targets};
use crate::normalize::python_source::parse_expression;
use crate::rule_validation::{IssueLevel, Templating, ValidationContext, validate};

/// The validator's report in the registry's shapes: errors as `field: message`, warnings as
/// `{field, code, message}`, as Python's routes give them.
#[derive(Default)]
pub(super) struct DryRun {
    pub warnings: Vec<Value>,
    pub errors: Vec<String>,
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

pub(super) async fn dry_run(name: &str, definition: &Value) -> DryRun {
    dry_run_in(name, definition, Templating::Render).await
}

async fn dry_run_in(name: &str, definition: &Value, templating: Templating) -> DryRun {
    let mut report = DryRun::default();
    let context = ValidationContext::default();
    for issue in validate(definition, name, &context, templating)
        .await
        .issues
    {
        match issue.level {
            IssueLevel::Error => report
                .errors
                .push(format!("{}: {}", issue.field, issue.message)),
            IssueLevel::Warning => report.warnings.push(json!({
                "field": issue.field,
                "code": issue.code.as_str(),
                "message": issue.message,
            })),
        }
    }
    report
}

/// Warnings for a stored definition: a read or a disable-only edit, which renders no template.
pub(super) async fn stored_warnings(
    name: &str,
    body: &serde_json::Map<String, Value>,
) -> Vec<Value> {
    cheap_warnings(name, &Value::Object(body.clone())).await
}

/// Warnings without template rendering (see [`Templating::Skip`]).
pub(super) async fn cheap_warnings(name: &str, body: &Value) -> Vec<Value> {
    dry_run_in(name, body, Templating::Skip).await.warnings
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
