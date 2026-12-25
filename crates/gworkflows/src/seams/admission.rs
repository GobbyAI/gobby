//! The stored-definition model that task evidence admission consults.
//!
//! Dormant: nothing constructs it in production yet.

use std::future::Future;
use std::task::{Context, Poll, Waker};

use gobby_runtime::pystr::repr;
use gobby_tasks::admission::{AdmissionPolicy, Declaration, Evidence, PolicyError};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::Value;

use crate::condition::value::{Value as ConditionValue, truthy};
use crate::condition::{Args, Condition, FunctionSet, HelperError, HelperFuture, Scope};
use crate::definitions::{AttestationShape, RuleDefinitionBody, decode_tags};
use crate::matching::selectors::{RuleFacts, resolve_rules_for_agent};

/// The capability that exempts an author from authorship separation.
const WAIVE_REVIEW_GATES: &str = "waive_review_gates";

/// The rule events whose closure rules declare authorship.
const CLOSURE_EVENTS: [&str; 2] = ["task_close", "task_land"];

/// Judges an attestation author by its stored agent definition and the closure rules it
/// selects.
pub struct DefinitionAdmission;

fn validated(definition: &Value) -> Option<AgentDefinitionBody> {
    AgentDefinitionBody::validate(definition.clone(), InputMode::IgnoreExtras).ok()
}

/// `select_closure_rules`: the enabled rows `body` selects whose event is a closure event, in
/// the rows' effective order. Stored tags decode as the registry reads them.
fn selected_closure_rules<'a>(body: &AgentDefinitionBody, rules: &'a [Value]) -> Vec<&'a Value> {
    selected_rules(body, rules, &CLOSURE_EVENTS)
}

fn selected_rules<'a>(
    body: &AgentDefinitionBody,
    rules: &'a [Value],
    events: &[&str],
) -> Vec<&'a Value> {
    let enabled: Vec<(&Value, Vec<String>)> = rules
        .iter()
        .filter(|rule| rule["enabled"] == Value::Bool(true))
        .map(|rule| {
            let tags = (!rule["tags"].is_null()).then(|| rule["tags"].to_string());
            (rule, decode_tags(tags))
        })
        .collect();
    let facts: Vec<RuleFacts<'_>> = enabled
        .iter()
        .map(|(rule, tags)| RuleFacts {
            name: rule["name"].as_str().unwrap_or_default(),
            source: rule["source"].as_str().unwrap_or_default(),
            tags,
            definition: &rule["definition"],
        })
        .collect();
    let selected = resolve_rules_for_agent(body.normalized(), &facts);
    enabled
        .iter()
        .map(|(rule, _)| *rule)
        .filter(|rule| {
            rule["definition"]["event"]
                .as_str()
                .is_some_and(|event| events.contains(&event))
                && rule["name"]
                    .as_str()
                    .is_some_and(|name| selected.contains(name))
        })
        .collect()
}

impl AdmissionPolicy for DefinitionAdmission {
    fn claim_handoff(
        &self,
        definition: &Value,
        rules: &[Value],
        task: &Value,
        evidence: &Evidence<'_>,
    ) -> Result<Option<String>, PolicyError> {
        let Some(body) = validated(definition) else {
            return Err(PolicyError(
                "invalid installed author definition".to_owned(),
            ));
        };
        let mut recipient = None;
        for row in selected_rules(&body, rules, &["task_attestation"]) {
            let rule = RuleDefinitionBody::parse(&row["definition"])
                .map_err(|error| PolicyError(format!("{}: {error}", row["name"])))?;
            let Some(handoff) = rule.claim_handoff else {
                continue;
            };
            if handoff.kind != evidence.kind || handoff.result != evidence.result {
                continue;
            }
            let applies = TaskScope::new(task)
                .and_then(|mut scope| scope.evaluate(rule.when.as_deref()))
                .ok_or_else(|| {
                    PolicyError(format!("{}: invalid claim handoff condition", row["name"]))
                })?;
            if !applies {
                continue;
            }
            if recipient.replace(handoff.recipient_agent).is_some() {
                return Err(PolicyError(
                    "multiple claim handoff rules match the attestation".into(),
                ));
            }
        }
        Ok(recipient)
    }

    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>> {
        let body = validated(definition)?;
        let capabilities = body.normalized()["capabilities"].as_array()?;
        Some(
            capabilities
                .iter()
                .filter_map(|capability| capability.as_str().map(str::to_owned))
                .collect(),
        )
    }

    fn authorship(
        &self,
        definition: &Value,
        rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError> {
        let body = validated(definition)
            .ok_or_else(|| PolicyError("author definition is invalid".to_owned()))?;
        if body.holds(WAIVE_REVIEW_GATES) {
            return Ok((true, Vec::new()));
        }
        // Parse only selected closure rules, so a malformed rule the author does not select,
        // or one on another event, cannot fail the evaluation.
        let mut declarations = Vec::new();
        for rule in selected_closure_rules(&body, rules) {
            let name = rule["name"].as_str().unwrap_or_default();
            let parsed = RuleDefinitionBody::parse(&rule["definition"])
                .map_err(|_| PolicyError(format!("{name} rule body is invalid")))?;
            if let Some(authorship) = parsed.attestation_authorship {
                declarations.push(Declaration {
                    rule: name.to_owned(),
                    implementation_kind: authorship.implementation_kind,
                    maker_kinds: authorship.maker_kinds,
                });
            }
        }
        Ok((false, declarations))
    }

    fn evidence_grant(
        &self,
        definition: &Value,
        kind: &str,
        result: &str,
    ) -> Result<Value, String> {
        let body = validated(definition)
            .ok_or("attestation author requires an enabled installed definition")?;
        let agent = body.normalized();
        let writes: Vec<&str> = agent["task_attestation_writes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !writes.iter().any(|grant| *grant == "*" || *grant == kind) {
            return Err("definition has no writer grant for this attestation kind".to_owned());
        }
        let kinds = &agent["task_attestation_kinds"];
        let declared = kinds.get(kind);
        let undeclared_allowed =
            kinds.as_object().is_none_or(|kinds| kinds.is_empty()) && writes.contains(&"*");
        if declared.is_none() && !undeclared_allowed {
            return Err("attestation kind is not declared by this definition".to_owned());
        }
        if let Some(declared) = declared {
            let allowed: Vec<&str> = allowed_results(declared);
            if !allowed.contains(&result) {
                return Err(format!(
                    "Invalid result {} for {kind}; allowed results: {}. {}",
                    repr(result),
                    allowed.join(", "),
                    declared["guidance"].as_str().unwrap_or_default(),
                ));
            }
        }
        Ok(agent["task_attestation_scope"].clone())
    }

    fn shape_refusal(
        &self,
        definition: &Value,
        rules: &[Value],
        task: &Value,
        evidence: &Evidence<'_>,
    ) -> Option<String> {
        let body = validated(definition)?;
        let declared = body.normalized()["task_attestation_kinds"].get(evidence.kind);
        let mut scope = TaskScope::new(task)?;
        let shapes: Vec<(&str, &str, AttestationShape)> = selected_closure_rules(&body, rules)
            .into_iter()
            .filter_map(|rule| {
                let shape = RuleDefinitionBody::parse(&rule["definition"])
                    .ok()?
                    .attestation_shape?;
                if !shape.kinds.iter().any(|kind| kind == evidence.kind)
                    || !scope.applies(shape.applies_when.as_deref())
                {
                    return None;
                }
                Some((
                    rule["name"].as_str().unwrap_or_default(),
                    rule["definition"]["event"].as_str().unwrap_or_default(),
                    shape,
                ))
            })
            .collect();
        let mut problems = Vec::new();
        for (name, event, shape) in &shapes {
            if let Some(expected) = &shape.result
                && evidence.result != expected
            {
                if declared
                    .is_some_and(|declared| allowed_results(declared).contains(&evidence.result))
                {
                    return None;
                }
                problems.push(format!(
                    "{event} rule {name} needs result {}, got result {}",
                    repr(expected),
                    repr(evidence.result),
                ));
            }
            let Some(reference) = &shape.reference else {
                continue;
            };
            match evidence.reference {
                None => problems.push(format!(
                    "{event} rule {name} needs a reference, got no reference"
                )),
                Some((scheme, _)) if scheme != reference.scheme => problems.push(format!(
                    "{event} rule {name} needs reference scheme {}, got reference scheme {}",
                    repr(&reference.scheme),
                    repr(scheme),
                )),
                Some((_, value)) if !full_match(&reference.value_pattern, value) => {
                    problems.push(format!(
                        "{event} rule {name} needs a reference value matching {}, \
                         got reference value {}",
                        repr(&reference.value_pattern),
                        repr(value),
                    ));
                }
                Some(_) => {}
            }
        }
        if problems.is_empty() {
            return None;
        }
        let mut accepted: Vec<String> = Vec::new();
        for (_, _, shape) in &shapes {
            let result = shape
                .result
                .as_ref()
                .map(|result| format!("result {}", repr(result)));
            let reference = shape.reference.as_ref().map(|reference| {
                format!(
                    "reference {{scheme {}, value matching {}}}",
                    repr(&reference.scheme),
                    repr(&reference.value_pattern),
                )
            });
            for item in result.into_iter().chain(reference) {
                if !accepted.contains(&item) {
                    accepted.push(item);
                }
            }
        }
        Some(format!(
            "Selected closure rules can never accept this {} attestation: {}. \
             Accepted shape: {}.",
            evidence.kind,
            problems.join("; "),
            accepted.join(", "),
        ))
    }
}

/// A declared kind's `allowed_results`.
fn allowed_results(declared: &Value) -> Vec<&str> {
    declared["allowed_results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// `re.fullmatch(pattern, value)`, compiled as the rule body validated it: `regex`, else
/// `fancy-regex`. A pattern neither compiles never matches.
fn full_match(pattern: &str, value: &str) -> bool {
    let anchored = format!("^(?:{pattern})$");
    match regex::Regex::new(&anchored) {
        Ok(compiled) => compiled.is_match(value),
        Err(_) => fancy_regex::Regex::new(&anchored)
            .ok()
            .and_then(|compiled| compiled.is_match(value).ok())
            .unwrap_or(false),
    }
}

/// `ATTESTATION_SHAPE_FUNCTIONS`: the only calls an `applies_when` expression may make.
fn shape_function(name: &str) -> bool {
    matches!(name, "len" | "any" | "all")
}

/// The `{"task": task}` namespace an `applies_when` expression reads.
struct TaskScope {
    task: ConditionValue,
}

impl TaskScope {
    fn new(task: &Value) -> Option<Self> {
        ConditionValue::from_json(task)
            .ok()
            .map(|task| Self { task })
    }

    /// Whether the shape applies to the task. An expression that cannot be evaluated skips
    /// the shape, as Python's record time does.
    fn applies(&mut self, expression: Option<&str>) -> bool {
        self.evaluate(expression).unwrap_or(false)
    }

    fn evaluate(&mut self, expression: Option<&str>) -> Option<bool> {
        let Some(source) = expression else {
            return Some(true);
        };
        let condition = Condition::prepare(source, &FunctionSet::exact(shape_function)).ok()?;
        // The scope has no asynchronous helpers, so one poll settles the evaluation.
        let mut evaluation = std::pin::pin!(condition.evaluate(self));
        match evaluation
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(Ok(value)) => Some(truthy(&value)),
            Poll::Ready(Err(_)) | Poll::Pending => None,
        }
    }
}

impl Scope for TaskScope {
    fn variable(&self, name: &str) -> Option<ConditionValue> {
        (name == "task").then(|| self.task.clone())
    }

    fn has_function(&self, name: &str) -> bool {
        shape_function(name)
    }

    fn call<'a>(&'a mut self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        Box::pin(std::future::ready(Err(HelperError::Exception)))
    }
}
