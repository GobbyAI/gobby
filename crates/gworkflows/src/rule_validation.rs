//! Dry validation of one rule definition, the port of Python's `validate_rule`. Nothing at
//! runtime is read and no effect runs: the report lists issues and the effects as rendered.
//!
//! The passes follow Python's order: the context label, the schema, the definition's regexes,
//! the rule condition, then each effect's conditions, rendered templates and `set_variable`
//! expression. A helper never runs: [`unavailable_helper`] answers every call in a condition
//! or a template, and a call that needs runtime context is an `unresolved` warning. As in
//! Python, the call is first bound to the helper's declared signature, so a reached call that
//! cannot bind is an `evaluation` or `template` error instead.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruff_python_ast::visitor::{Visitor, walk_expr};
use serde_json::{Map, Value};

use crate::condition::helpers::signatures::{bind, signature};
use crate::condition::regex_specs::cap_patterns;
use crate::condition::value::Value as ConditionValue;
use crate::condition::{
    Args, Cause, Condition, ConditionError, FunctionSet, HelperError, HelperFuture, Scope,
    Vocabulary,
};
use crate::definitions::{BodyValidationError, ErrorKind, RuleDefinitionBody};
use crate::engine::compiled::condition_functions;
use crate::engine::is_expression;
use crate::matching::patterns;
use crate::normalize::python_source::{ast, parse_expression};
use crate::templates::{
    DryHelper, HelperError as TemplateHelperError, RenderError, TemplateMode, Templates,
};

/// The kind of problem an issue reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueCode {
    Label,
    Schema,
    Expression,
    Evaluation,
    Unresolved,
    Template,
    Regex,
}

impl IssueCode {
    /// Python's code text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Schema => "schema",
            Self::Expression => "expression",
            Self::Evaluation => "evaluation",
            Self::Unresolved => "unresolved",
            Self::Template => "template",
            Self::Regex => "regex",
        }
    }
}

/// An error makes the rule invalid; a warning names something only runtime can settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueLevel {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleValidationIssue {
    /// Dotted location in the definition, such as `when` or `effects.0.reason`.
    pub field: String,
    pub code: IssueCode,
    pub message: String,
    pub level: IssueLevel,
}

/// One effect as the dry run renders it, without its `when` and `recovery_when`.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectTrace {
    pub effect_type: String,
    pub fields: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleValidationReport {
    pub issues: Vec<RuleValidationIssue>,
    pub trace: Vec<EffectTrace>,
}

impl RuleValidationReport {
    /// A rule is valid when no issue is an error.
    pub fn valid(&self) -> bool {
        !self
            .issues
            .iter()
            .any(|issue| issue.level == IssueLevel::Error)
    }
}

/// Values the caller supplies for the dry run, in place of runtime state.
#[derive(Clone, Debug, Default)]
pub struct ValidationContext {
    /// Empty means none were supplied: `variables` is then unbound, as in Python.
    pub variables: Map<String, Value>,
}

/// Python's `MAX_CONTEXT_LABEL_CHARS`, for the `rule:{name}` label.
const LABEL_LIMIT: usize = 200;

/// The builtins Python's dry run calls directly; every other helper needs runtime context.
const PURE: [&str; 9] = [
    "len",
    "bool",
    "str",
    "int",
    "list",
    "dict",
    "any",
    "all",
    "isinstance",
];

/// The dry answer to a helper call, shared by conditions and templates. The helper never runs,
/// whatever its arguments.
fn unavailable_helper(name: &str) -> String {
    format!("Helper '{name}' requires runtime context")
}

/// Binds a call's shape to the helper's declared signature, as Python's dry wrapper does before
/// it answers; `Err` holds Python's binding text. A name without a signature binds.
fn bind_call(name: &str, positional: usize, keywords: &[&str]) -> Result<(), String> {
    signature(name).map_or(Ok(()), |params| bind(params, positional, keywords))
}

/// Validates a rule definition: an object, or a JSON string holding one.
pub async fn validate_rule(
    definition: &Value,
    name: &str,
    context: &ValidationContext,
) -> RuleValidationReport {
    validate(definition, name, context, Templating::Render).await
}

/// Whether a dry run renders templates.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Templating {
    Render,
    /// Leave templates unrendered, for reads of a stored definition and disable-only edits.
    /// Python renders there too; the native reads skip that work, so their warnings carry no
    /// template findings (security ruling, named difference).
    Skip,
}

pub(crate) async fn validate(
    definition: &Value,
    name: &str,
    context: &ValidationContext,
    templating: Templating,
) -> RuleValidationReport {
    let mut report = RuleValidationReport::default();
    let label = name.chars().count() + "rule:".len();
    if label > LABEL_LIMIT {
        report.issues.push(error(
            "name",
            IssueCode::Label,
            format!(
                "rule '{name}' makes a {label}-character context label; the limit is {LABEL_LIMIT}"
            ),
        ));
        return report;
    }
    let decoded;
    let data = match definition {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(value) => {
                decoded = value;
                &decoded
            }
            Err(failure) => {
                report
                    .issues
                    .push(error("definition", IssueCode::Schema, failure.to_string()));
                return report;
            }
        },
        value => value,
    };
    let body = match RuleDefinitionBody::parse(data) {
        Ok(body) => body,
        Err(failure) => {
            let field = schema_field(&failure);
            report
                .issues
                .push(error(field, IssueCode::Schema, failure.to_string()));
            return report;
        }
    };
    let mut run = DryRun::new(report, condition_functions(body.event), context);
    run.skip_templates = templating == Templating::Skip;
    // One budget for the whole request: every field the dry run could render shares it.
    run.templates
        .share_validation_budget(templated(&body.normalized));
    run.regexes(data, String::new());
    run.condition("when", body.when.as_deref()).await;
    let authored = data.get("effects").and_then(Value::as_array);
    let normalized = body.normalized.get("effects").and_then(Value::as_array);
    for (index, effect) in body.effects.iter().enumerate() {
        let path = format!("effects.{index}");
        run.condition(&format!("{path}.when"), effect.when.as_deref())
            .await;
        run.condition(
            &format!("{path}.recovery_when"),
            effect.recovery_when.as_deref(),
        )
        .await;
        let authored = authored
            .and_then(|effects| effects.get(index))
            .and_then(Value::as_object);
        let normalized = normalized
            .and_then(|effects| effects.get(index))
            .and_then(Value::as_object);
        let mut fields = Map::new();
        if let (Some(authored), Some(normalized)) = (authored, normalized) {
            for key in authored.keys() {
                if key == "when" || key == "recovery_when" {
                    continue;
                }
                if let Some(value) = normalized.get(key) {
                    let prepared = run.prepare(value, &format!("{path}.{key}"));
                    fields.insert(key.clone(), prepared);
                }
            }
        }
        let effect_type = fields
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if effect_type == "set_variable"
            && let Some(Value::String(value)) = authored.and_then(|effect| effect.get("value"))
            && !value.contains("{{")
            && is_expression(value)
        {
            let evaluated = run.evaluate(&format!("{path}.value"), value).await;
            fields.insert("value".to_owned(), evaluated.unwrap_or(Value::Null));
        }
        run.report.trace.push(EffectTrace {
            effect_type,
            fields,
        });
    }
    run.report
}

/// The field a schema refusal is reported at. Python checks an effect's per-type required
/// fields in the effect's own validator, so it reports them at `effects.N`; a missing `type`
/// stays a field error, as in Python.
fn schema_field(failure: &BodyValidationError) -> &str {
    let path = failure.path();
    if path.is_empty() {
        return "definition";
    }
    if matches!(failure.kind(), ErrorKind::Missing)
        && let Some((effect, key)) = path.rsplit_once('.')
        && key != "type"
        && effect
            .strip_prefix("effects.")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
    {
        return effect;
    }
    path
}

fn error(field: &str, code: IssueCode, message: String) -> RuleValidationIssue {
    RuleValidationIssue {
        field: field.to_owned(),
        code,
        message,
        level: IssueLevel::Error,
    }
}

struct DryRun<'c> {
    report: RuleValidationReport,
    functions: FunctionSet,
    variables: &'c Map<String, Value>,
    /// Python's template context: the variables at the top level and under `variables`.
    template_context: Map<String, Value>,
    templates: Templates,
    skip_templates: bool,
    /// The regex refusals reported so far, by field, so a render failure can be matched to one
    /// without scanning the whole report.
    refused_patterns: HashMap<String, HashSet<String>>,
}

impl<'c> DryRun<'c> {
    fn new(
        report: RuleValidationReport,
        functions: FunctionSet,
        context: &'c ValidationContext,
    ) -> Self {
        let mut template_context = context.variables.clone();
        if !context.variables.is_empty() {
            template_context.insert(
                "variables".to_owned(),
                Value::Object(context.variables.clone()),
            );
        }
        Self {
            report,
            functions,
            variables: &context.variables,
            template_context,
            templates: Templates::new(),
            skip_templates: false,
            refused_patterns: HashMap::new(),
        }
    }

    /// Whether `name` may be called: the event's vocabulary, beside the pure builtins when the
    /// vocabulary admits them.
    fn admits(&self, name: &str) -> bool {
        self.functions.admits(name) || (self.functions.with_builtins() && PURE.contains(&name))
    }

    fn push(&mut self, field: &str, code: IssueCode, message: String, level: IssueLevel) {
        self.report.issues.push(RuleValidationIssue {
            field: field.to_owned(),
            code,
            message,
            level,
        });
    }

    /// Every regex the definition carries compiles, read as Python's `iter_definition_regexes`
    /// reads it, with `[n]` spelled `.n`.
    fn regexes(&mut self, value: &Value, field: String) {
        let join = |key: &str| {
            if field.is_empty() {
                key.to_owned()
            } else {
                format!("{field}.{key}")
            }
        };
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let path = join(key);
                    if !is_pattern_key(key) {
                        self.regexes(child, path);
                        continue;
                    }
                    match child {
                        Value::String(pattern) => self.pattern(&path, pattern),
                        Value::Array(items) => {
                            for (index, item) in items.iter().enumerate() {
                                if let Value::String(pattern) = item {
                                    self.pattern(&format!("{path}.{index}"), pattern);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.regexes(item, join(&index.to_string()));
                }
            }
            Value::String(text) => {
                for pattern in cap_patterns(text) {
                    self.pattern(&field, &pattern);
                }
            }
            _ => {}
        }
    }

    fn pattern(&mut self, field: &str, pattern: &str) {
        if let Err(refused) = patterns::compile(pattern) {
            let message = refused.to_string();
            self.refused_patterns
                .entry(field.to_owned())
                .or_default()
                .insert(message.clone());
            self.push(field, IssueCode::Regex, message, IssueLevel::Error);
        }
    }

    /// A condition: admission is an `expression` issue, evaluation an `evaluation` one.
    async fn condition(&mut self, field: &str, source: Option<&str>) {
        if let Some(source) = source {
            self.evaluate(field, source).await;
        }
    }

    /// Admits then evaluates `source`, returning its value or None when either fails.
    async fn evaluate(&mut self, field: &str, source: &str) -> Option<Value> {
        // Admission runs in its own block so the capturing parser, which is not `Send`, is gone
        // before the evaluation await.
        let admitted = {
            let normalized = RefCell::new(None::<String>);
            let parser = |text: &str| {
                *normalized.borrow_mut() = Some(text.to_owned());
                parse_expression(text)
            };
            Condition::prepare_with_parser(source, &self.functions, &parser).map_err(|failure| {
                match failure {
                    ConditionError::Deterministic(refusal) if refusal.cause == Cause::Subset => {
                        normalized
                            .into_inner()
                            .and_then(|text| self.refused_call(&text))
                            .map_or_else(
                                || refusal.reason.to_owned(),
                                |name| format!("Function not allowed: {name}"),
                            )
                    }
                    other => reason(other).to_owned(),
                }
            })
        };
        let prepared = match admitted {
            Ok(prepared) => prepared,
            Err(message) => {
                self.push(field, IssueCode::Expression, message, IssueLevel::Error);
                return None;
            }
        };
        let mut scope = DryScope {
            functions: self.functions,
            variables: self.variables,
            missing: RefCell::new(None),
            unbound: None,
        };
        match prepared.evaluate(&mut scope).await {
            Ok(value) => Some(value.to_json()),
            Err(ConditionError::Deterministic(refusal))
                if matches!(refusal.cause, Cause::Binding | Cause::UnavailableReader) =>
            {
                let detail = scope
                    .missing
                    .into_inner()
                    .unwrap_or_else(|| refusal.reason.to_owned());
                self.push(
                    field,
                    IssueCode::Unresolved,
                    format!("Invalid expression: {detail}"),
                    IssueLevel::Warning,
                );
                None
            }
            Err(failure) => {
                let detail = scope.unbound.unwrap_or_else(|| reason(failure).to_owned());
                self.push(
                    field,
                    IssueCode::Evaluation,
                    format!("Invalid expression: {detail}"),
                    IssueLevel::Error,
                );
                None
            }
        }
    }

    /// The first bare-name call in `text` outside the vocabulary.
    fn refused_call(&self, text: &str) -> Option<String> {
        let tree = parse_expression(text).ok()?;
        let mut finder = RefusedCall {
            run: self,
            name: None,
        };
        finder.visit_expr(tree.expression());
        finder.name
    }

    /// A value with its templates rendered; a template that fails keeps its text.
    fn prepare(&mut self, value: &Value, path: &str) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), self.prepare(item, &format!("{path}.{key}"))))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| self.prepare(item, &format!("{path}.{index}")))
                    .collect(),
            ),
            Value::String(text)
                if !self.skip_templates && (text.contains("{{") || text.contains("{%")) =>
            {
                match self.render(text, path) {
                    Some(rendered) => Value::String(rendered),
                    None => value.clone(),
                }
            }
            other => other.clone(),
        }
    }

    fn render(&mut self, source: &str, path: &str) -> Option<String> {
        let calls = match self
            .templates
            .free_calls(TemplateMode::StrictWorkflow, source)
        {
            Ok(calls) => calls,
            Err(failure) => {
                self.push(
                    path,
                    IssueCode::Template,
                    failure.to_string(),
                    IssueLevel::Error,
                );
                return None;
            }
        };
        if let Some(name) = calls.iter().find(|name| !self.admits(name)) {
            let message = format!("Function not allowed: {name}");
            self.push(path, IssueCode::Template, message, IssueLevel::Error);
            return None;
        }
        let mut helpers: Vec<(&str, DryHelper)> = Vec::new();
        for name in &calls {
            if PURE.contains(&name.as_str()) || helpers.iter().any(|(seen, _)| seen == name) {
                continue;
            }
            let owned = name.clone();
            let helper: DryHelper = Arc::new(move |positional, keywords| {
                match bind_call(&owned, positional, keywords) {
                    Ok(()) => TemplateHelperError::Unavailable(unavailable_helper(&owned)),
                    Err(unbound) => TemplateHelperError::Failed(unbound),
                }
            });
            helpers.push((name, helper));
        }
        let rendered = self
            .templates
            .render_bounded(source, &self.template_context, &helpers);
        let (code, message) = match rendered {
            Ok(rendered) => return Some(rendered),
            Err(RenderError::Undefined(detail)) => (IssueCode::Unresolved, detail),
            Err(RenderError::Template(detail) | RenderError::Security(detail)) => {
                (IssueCode::Template, detail)
            }
            Err(RenderError::DeadlineExceeded) => {
                (IssueCode::Template, "deadline exceeded".to_owned())
            }
        };
        self.template_failure(path, code, message);
        None
    }

    /// A render failure, unless it is the pattern the regex pass already refused at this field:
    /// the render reached that pattern, where Python's render raises, so the regex issue stands
    /// alone. A failure the render met before the pattern is its own issue, as in Python.
    fn template_failure(&mut self, path: &str, code: IssueCode, message: String) {
        let refused_pattern = self
            .refused_patterns
            .get(path)
            .is_some_and(|messages| messages.contains(&message));
        if refused_pattern {
            return;
        }
        let level = match code {
            IssueCode::Unresolved => IssueLevel::Warning,
            _ => IssueLevel::Error,
        };
        self.push(path, code, message, level);
    }
}

/// How many strings in `value` the dry run would render: an upper bound on its renders.
fn templated(value: &Value) -> usize {
    match value {
        Value::Object(map) => map.values().map(templated).sum(),
        Value::Array(items) => items.iter().map(templated).sum(),
        Value::String(text) => usize::from(text.contains("{{") || text.contains("{%")),
        _ => 0,
    }
}

fn is_pattern_key(key: &str) -> bool {
    matches!(key, "pattern" | "regex" | "line_regex")
        || key.ends_with("_pattern")
        || key.ends_with("_regex")
}

fn reason(failure: ConditionError) -> &'static str {
    match failure {
        ConditionError::Deterministic(refusal) => refusal.reason,
        ConditionError::Deadline => "deadline exceeded",
        ConditionError::Cancelled => "cancelled",
    }
}

/// Finds the first call to a bare name the run does not admit.
struct RefusedCall<'r, 'c> {
    run: &'r DryRun<'c>,
    name: Option<String>,
}

impl<'a> Visitor<'a> for RefusedCall<'_, '_> {
    fn visit_expr(&mut self, expr: &'a ast::Expr) {
        if self.name.is_some() {
            return;
        }
        if let ast::Expr::Call(call) = expr
            && let ast::Expr::Name(callee) = &*call.func
            && !self.run.admits(callee.id.as_str())
        {
            self.name = Some(callee.id.to_string());
            return;
        }
        walk_expr(self, expr);
    }
}

/// The dry scope: context variables, and helpers that never run.
struct DryScope<'c> {
    functions: FunctionSet,
    variables: &'c Map<String, Value>,
    missing: RefCell<Option<String>>,
    /// Python's binding text for a call that cannot bind to its helper's signature.
    unbound: Option<String>,
}

impl Scope for DryScope<'_> {
    fn variable(&self, name: &str) -> Option<ConditionValue> {
        // Python binds `variables` only when the caller supplies them.
        let found = if name == "variables" {
            (!self.variables.is_empty()).then(|| Value::Object(self.variables.clone()))
        } else {
            self.variables.get(name).cloned()
        };
        match found {
            Some(value) => ConditionValue::from_json(&value).ok(),
            None => {
                if !self.functions.admits(name) {
                    *self.missing.borrow_mut() =
                        Some(format!("Runtime variable '{name}' is unavailable"));
                }
                None
            }
        }
    }

    fn has_function(&self, name: &str) -> bool {
        self.functions.admits(name) && !PURE.contains(&name)
    }

    /// Binds the call's shape, never its values, then answers without running the helper.
    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        let keywords: Vec<&str> = args
            .keywords
            .iter()
            .map(|(keyword, _)| &**keyword)
            .collect();
        if let Err(unbound) = bind_call(name, args.positional.len(), &keywords) {
            self.unbound = Some(unbound);
            return Box::pin(async { Err(HelperError::Exception) });
        }
        *self.missing.get_mut() = Some(unavailable_helper(name));
        Box::pin(async { Err(HelperError::UnavailableReader) })
    }
}
