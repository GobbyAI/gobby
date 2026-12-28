//! Pipeline step rendering: the render context, template and pure-expression rendering, value
//! coercion, `$step.output` references and step conditions.
//!
//! Mirrors `src/gobby/workflows/pipeline/renderer.py` (`StepRenderer` and its helpers). The
//! strict-input check of `src/gobby/workflows/pipeline_inputs.py` is [`input_refusal`], and the
//! output helpers of `src/gobby/workflows/pipeline_executor_outputs.py` are [`build_outputs`]
//! and [`coerce_rendered_value`].
//!
//! Steps and pipelines are the normalized JSON of [`crate::model`]; contexts are JSON objects.
//! The host environment and the host-local day are injectable so rendering is deterministic
//! under test: without an injected value a renderer reads the process environment and
//! [`host_local_today`] at each call, as Python reads `os.environ` and `date.today()`.
//!
//! Templates render in the strict workflow environment ([`TemplateMode::StrictWorkflow`]), the
//! immutable sandbox Python's `TemplateEngine()` builds. Pure expressions and conditions use the
//! shared condition evaluator with Python's exact helper sets.

mod coerce;
mod expression;
mod host;
mod inputs;
mod outputs;
mod step;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use gobby_runtime::pystr;
use gobby_workflows::condition::ConditionError;
use gobby_workflows::templates::{RenderError, TemplateMode, Templates};
use serde_json::{Map, Value};

pub use coerce::coerce_value;
pub(crate) use coerce::{numeric, parse_float};
pub use host::{filter_env, host_local_today, project_file_exists};
pub use inputs::input_refusal;
pub use outputs::{build_outputs, coerce_rendered_value};

/// A JSON object used as a render or evaluation context.
pub type Context = Map<String, Value>;

/// Context keys a step id never replaces when steps flatten to top-level names
/// (`renderer.py:101-115`).
const RESERVED_CONTEXT_KEYS: [&str; 11] = [
    "inputs",
    "steps",
    "env",
    "session_id",
    "parent_session_id",
    "project_id",
    "project_path",
    "current_branch",
    "invocation_id",
    "today",
    "_string_inputs",
];

/// Session and project fields copied into render and condition contexts.
const SESSION_FIELDS: [&str; 6] = [
    "session_id",
    "parent_session_id",
    "project_id",
    "project_path",
    "current_branch",
    "invocation_id",
];

/// How [`StepRenderer::render_mcp_arguments`] treats rendered values.
///
/// Mirrors the keyword flags of `StepRenderer.render_mcp_arguments` (`renderer.py:312-337`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgumentOptions {
    /// Coerce the value of a pure `${{ expr }}` argument with [`coerce_value`].
    pub coerce_strings: bool,
    /// Omit top-level keys whose rendered value is null; nested nulls stay.
    pub drop_none: bool,
}

impl Default for ArgumentOptions {
    fn default() -> Self {
        Self {
            coerce_strings: true,
            drop_none: false,
        }
    }
}

/// Why a template or a pure expression did not render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderFailure {
    /// The template engine refused the template (Python's Jinja2 exceptions).
    Template(RenderError),
    /// A pure `${{ expr }}` did not evaluate (`SafeExpressionEvaluator`'s `ValueError`).
    Expression(ConditionError),
}

impl fmt::Display for RenderFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Template(error) => write!(formatter, "{error}"),
            Self::Expression(error) => write!(formatter, "Invalid expression: {error:?}"),
        }
    }
}

impl std::error::Error for RenderFailure {}

/// A template error with its engine detail replaced by fixed text. Engine details can quote
/// rendered data (an undefined key, a filter argument), and render context data includes
/// the exposed environment, so a pipeline error keeps only the kind of failure.
fn value_free(error: RenderError) -> RenderError {
    match error {
        RenderError::Undefined(_) => {
            RenderError::Undefined("template referenced an undefined value".to_owned())
        }
        RenderError::Security(_) => {
            RenderError::Security("template operation refused by the sandbox".to_owned())
        }
        RenderError::Template(_) => RenderError::Template("template failed to render".to_owned()),
        RenderError::DeadlineExceeded => RenderError::DeadlineExceeded,
    }
}

/// What failed inside [`StepRenderer::render_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepRenderCause {
    /// A field did not render.
    Render(RenderFailure),
    /// The rendered `timeout_seconds` is not a valid timeout.
    Timeout(String),
}

impl fmt::Display for StepRenderCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => write!(formatter, "{error}"),
            Self::Timeout(detail) => formatter.write_str(detail),
        }
    }
}

/// `ValueError(f"Failed to render step {step.id}: {e}")` (`renderer.py:222-223`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRenderError {
    pub step_id: String,
    pub cause: StepRenderCause,
}

impl fmt::Display for StepRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Failed to render step {}: {}",
            self.step_id, self.cause
        )
    }
}

impl std::error::Error for StepRenderError {}

/// `ValueError(f"Condition evaluation failed for step {step.id}: {e}")`, raised only by a
/// renderer with strict conditions (`renderer.py:420-422`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionFailure {
    pub step_id: String,
    pub error: ConditionError,
}

impl fmt::Display for ConditionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Condition evaluation failed for step {}: {:?}",
            self.step_id, self.error
        )
    }
}

impl std::error::Error for ConditionFailure {}

/// Variable substitution and type coercion for pipeline steps.
///
/// Mirrors `StepRenderer` (`renderer.py:118-425`). Its `Debug` output names no environment
/// variable and no value.
pub struct StepRenderer {
    templates: Option<Arc<Templates>>,
    allowed_env_keys: Option<BTreeSet<String>>,
    strict_conditions: bool,
    env: Option<Vec<(String, String)>>,
    today: Option<String>,
}

impl fmt::Debug for StepRenderer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("StepRenderer")
    }
}

/// `context.get(key, default)`.
fn field_or(context: &Context, key: &str, default: Value) -> Value {
    context.get(key).cloned().unwrap_or(default)
}

impl StepRenderer {
    /// `StepRenderer(template_engine)`: no allowlist, lenient conditions, and the process
    /// environment and host-local day read at each call.
    pub fn new(templates: Option<Arc<Templates>>) -> Self {
        Self {
            templates,
            allowed_env_keys: None,
            strict_conditions: false,
            env: None,
            today: None,
        }
    }

    /// `allowed_env_keys=`: expose only these environment names (see [`filter_env`]).
    pub fn with_allowed_env_keys(mut self, keys: BTreeSet<String>) -> Self {
        self.allowed_env_keys = Some(keys);
        self
    }

    /// `strict_conditions=`: a condition that fails to evaluate is an error, not a skip.
    pub fn with_strict_conditions(mut self, strict: bool) -> Self {
        self.strict_conditions = strict;
        self
    }

    /// Read `env` in place of the process environment.
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = Some(env);
        self
    }

    /// Use `today` in place of [`host_local_today`].
    pub fn with_today(mut self, today: impl Into<String>) -> Self {
        self.today = Some(today.into());
        self
    }

    /// Whether a template engine is configured (Python's `self.template_engine` truthiness).
    pub fn has_templates(&self) -> bool {
        self.templates.is_some()
    }

    fn today(&self) -> String {
        self.today.clone().unwrap_or_else(host_local_today)
    }

    fn filtered_env(&self) -> Map<String, Value> {
        let env = self.env.clone().unwrap_or_else(host::process_env);
        filter_env(env, self.allowed_env_keys.as_ref())
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect()
    }

    /// The render context: inputs, steps, the filtered environment, session and project
    /// fields, `today` and `_string_inputs`, plus each step id that is not a reserved context
    /// key as a top-level name.
    ///
    /// Mirrors `StepRenderer.build_render_context` (`renderer.py:132-161`).
    pub fn build_render_context(&self, context: &Context) -> Context {
        let mut rendered = Map::new();
        rendered.insert(
            "inputs".to_owned(),
            field_or(context, "inputs", Value::Object(Map::new())),
        );
        let steps = field_or(context, "steps", Value::Object(Map::new()));
        rendered.insert("steps".to_owned(), steps.clone());
        rendered.insert("env".to_owned(), Value::Object(self.filtered_env()));
        for field in SESSION_FIELDS {
            rendered.insert(field.to_owned(), field_or(context, field, Value::Null));
        }
        rendered.insert("today".to_owned(), Value::String(self.today()));
        rendered.insert(
            "_string_inputs".to_owned(),
            field_or(context, "_string_inputs", Value::Array(Vec::new())),
        );
        flatten_steps(&mut rendered, &steps);
        rendered
    }

    /// Render the step's `exec`, `timeout_seconds`, `prompt`, `mcp.arguments`,
    /// `invoke_pipeline` and `wait` fields, returning a rendered copy. Without a template
    /// engine the step is returned unchanged.
    ///
    /// Mirrors `StepRenderer.render_step` (`renderer.py:163-225`).
    pub fn render_step(&self, step: &Value, context: &Context) -> Result<Value, StepRenderError> {
        if self.templates.is_none() {
            return Ok(step.clone());
        }
        let render_context = self.build_render_context(context);
        let mut rendered = step.clone();
        step::render_fields(self, &mut rendered, &render_context).map_err(|cause| {
            StepRenderError {
                step_id: step_id(step),
                cause,
            }
        })?;
        Ok(rendered)
    }

    /// Rewrite each `${{ ... }}` to `{{ ... }}` and render the result. Empty text, and any text
    /// without a template engine, returns unchanged.
    ///
    /// Mirrors `StepRenderer.render_string` (`renderer.py:227-236`).
    pub fn render_string(&self, source: &str, context: &Context) -> Result<String, RenderFailure> {
        let Some(templates) = self.templates.as_deref() else {
            return Ok(source.to_owned());
        };
        if source.is_empty() {
            return Ok(String::new());
        }
        templates
            .render(
                TemplateMode::StrictWorkflow,
                &jinja_delimiters(source),
                context,
            )
            .map_err(|error| RenderFailure::Template(value_free(error)))
    }

    /// Evaluate a pure expression over `context` with the pipeline helpers (`len`, `bool`,
    /// `str`, `int`, `any`, `all`) and return its native value.
    ///
    /// Mirrors `StepRenderer._resolve_expression` (`renderer.py:269-272`).
    pub fn resolve_expression(
        &self,
        expression: &str,
        context: &Context,
    ) -> Result<Value, RenderFailure> {
        expression::evaluate_value(expression, context)
            .map(|value| value.to_json())
            .map_err(RenderFailure::Expression)
    }

    /// Render nested tool arguments. A pure `${{ expr }}` keeps its value's native type (a
    /// declared string input keeps its text); any other string renders as a template.
    ///
    /// Mirrors `StepRenderer.render_mcp_arguments`, `_render_argument_value` and
    /// `_render_list` (`renderer.py:274-350`).
    pub fn render_mcp_arguments(
        &self,
        args: &Context,
        context: &Context,
        options: ArgumentOptions,
    ) -> Result<Context, RenderFailure> {
        let mut rendered = Map::new();
        for (key, value) in args {
            let value = self.render_argument_value(value, context, options.coerce_strings)?;
            if options.drop_none && value.is_null() {
                continue;
            }
            rendered.insert(key.clone(), value);
        }
        Ok(rendered)
    }

    fn render_argument_value(
        &self,
        value: &Value,
        context: &Context,
        coerce_strings: bool,
    ) -> Result<Value, RenderFailure> {
        match value {
            Value::String(text) => match expression::pure_expression(text) {
                Some(source) => {
                    let resolved = expression::evaluate_value(source, context)
                        .map_err(RenderFailure::Expression)?;
                    let string_input = expression::direct_input_name(source)
                        .is_some_and(|name| expression::is_string_input(context, &name));
                    if string_input {
                        return Ok(expression::python_str(resolved));
                    }
                    let resolved = resolved.to_json();
                    Ok(if coerce_strings {
                        coerce_value(resolved)
                    } else {
                        resolved
                    })
                }
                None => self.render_string(text, context).map(Value::String),
            },
            Value::Object(fields) => {
                let options = ArgumentOptions {
                    coerce_strings,
                    drop_none: false,
                };
                self.render_mcp_arguments(fields, context, options)
                    .map(Value::Object)
            }
            Value::Array(items) => items
                .iter()
                .map(|item| self.render_argument_value(item, context, coerce_strings))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            other => Ok(other.clone()),
        }
    }

    /// Resolve `$step_id.output[.field.path]` from `context["steps"]`. A string that is not
    /// such a reference returns itself; a missing step or output resolves to null.
    ///
    /// Mirrors `StepRenderer.resolve_reference` (`renderer.py:352-382`).
    pub fn resolve_reference(&self, reference: &str, context: &Context) -> Value {
        let Some((step_id, field_path)) = parse_reference(reference) else {
            return Value::String(reference.to_owned());
        };
        let mut output = context
            .get("steps")
            .and_then(|steps| steps.get(step_id))
            .and_then(|step| step.get("output"))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(path) = field_path
            && output.is_object()
        {
            for part in path.split('.') {
                match output {
                    Value::Object(mut fields) => {
                        output = fields.remove(part).unwrap_or(Value::Null);
                    }
                    _ => break,
                }
            }
        }
        output
    }

    /// Whether the step runs: no condition runs; otherwise the condition (with any
    /// `${{ }}` wrapper stripped) is evaluated over inputs, steps, session and project fields,
    /// `today` and the flattened step ids, with the pipeline helpers and
    /// `project_file_exists`. A failed evaluation skips the step, or is an error with strict
    /// conditions.
    ///
    /// Mirrors `StepRenderer.should_run_step` (`renderer.py:384-425`).
    pub fn should_run_step(
        &self,
        step: &Value,
        context: &Context,
    ) -> Result<bool, ConditionFailure> {
        let condition = match step.get("condition") {
            None | Some(Value::Null) => return Ok(true),
            Some(Value::String(condition)) if condition.is_empty() => return Ok(true),
            Some(Value::String(condition)) => condition.as_str(),
            Some(_) => "",
        };
        let condition = expression::pure_expression(condition).unwrap_or(pystr::strip(condition));
        let steps = field_or(context, "steps", Value::Object(Map::new()));
        let mut scope = Map::new();
        scope.insert(
            "inputs".to_owned(),
            field_or(context, "inputs", Value::Object(Map::new())),
        );
        scope.insert("steps".to_owned(), steps.clone());
        for field in SESSION_FIELDS {
            scope.insert(field.to_owned(), field_or(context, field, Value::Null));
        }
        scope.insert("today".to_owned(), Value::String(self.today()));
        flatten_steps(&mut scope, &steps);
        match expression::evaluate_condition(condition, &scope, context.get("project_path")) {
            Ok(runs) => Ok(runs),
            Err(error) if self.strict_conditions => Err(ConditionFailure {
                step_id: step_id(step),
                error,
            }),
            // Fail closed: a broken condition never runs its step.
            Err(_) => Ok(false),
        }
    }
}

/// Each step id that is not a reserved context key, as a top-level name.
fn flatten_steps(context: &mut Context, steps: &Value) {
    let Value::Object(steps) = steps else {
        return;
    };
    for (step_id, data) in steps {
        if !RESERVED_CONTEXT_KEYS.contains(&step_id.as_str()) {
            context.insert(step_id.clone(), data.clone());
        }
    }
}

/// The step's id as Python formats it into an error.
fn step_id(step: &Value) -> String {
    match step.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(other) => other.to_string(),
        None => "None".to_owned(),
    }
}

/// `re.sub(r"\$\{\{(.*?)\}\}", r"{{\1}}", source, flags=re.DOTALL)`.
fn jinja_delimiters(source: &str) -> String {
    let mut rewritten = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("${{") {
        let Some(end) = rest[start + 3..].find("}}") else {
            break;
        };
        rewritten.push_str(&rest[..start]);
        rewritten.push_str("{{");
        rewritten.push_str(&rest[start + 3..start + 3 + end]);
        rewritten.push_str("}}");
        rest = &rest[start + 3 + end + 2..];
    }
    rewritten.push_str(rest);
    rewritten
}

/// `re.match(r"\$([a-zA-Z_][a-zA-Z0-9_]*)\.output(?:\.(.+))?", reference)`: the step id and
/// the field path, which stops before a newline.
fn parse_reference(reference: &str) -> Option<(&str, Option<&str>)> {
    let rest = reference.strip_prefix('$')?;
    let length = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    let (step_id, rest) = rest.split_at(length);
    if step_id.is_empty() || step_id.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let rest = rest.strip_prefix(".output")?;
    let path = rest
        .strip_prefix('.')
        .map(|path| path.split('\n').next().unwrap_or_default())
        .filter(|path| !path.is_empty());
    Some((step_id, path))
}
