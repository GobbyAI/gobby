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

mod inputs;
mod outputs;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use gobby_workflows::condition::ConditionError;
use gobby_workflows::templates::{RenderError, Templates};
use serde_json::{Map, Value};

pub use inputs::input_refusal;
pub use outputs::{build_outputs, coerce_rendered_value};

/// A JSON object used as a render or evaluation context.
pub type Context = Map<String, Value>;

/// Host-local calendar date as `YYYY-MM-DD`, the day dated reports are named by.
///
/// Mirrors `host_local_today` (`renderer.py:28-30`).
pub fn host_local_today() -> String {
    String::new()
}

/// Whether a regular file exists at `relative_path` under the project checkout at
/// `project_path`, after resolving symlinks, and stays inside it.
///
/// Mirrors the closure `_project_file_exists` builds (`renderer.py:33-43`): no project path, an
/// empty or absolute relative path, a missing file, a directory, or a resolved path outside the
/// resolved checkout all answer `false`.
pub fn project_file_exists(project_path: Option<&str>, relative_path: &str) -> bool {
    let _ = (project_path, relative_path);
    false
}

/// A copy of `env` with sensitive variables removed, in input order.
///
/// Mirrors `_filter_env` (`renderer.py:76-98`). With `allowed_keys`, only those exact names
/// are kept, and the database credential names (compared upper-cased) stay excluded. Without
/// it, the sensitive names and any name with a sensitive underscore-delimited segment are
/// excluded case-insensitively.
pub fn filter_env(
    env: impl IntoIterator<Item = (String, String)>,
    allowed_keys: Option<&BTreeSet<String>>,
) -> Vec<(String, String)> {
    let _ = (env, allowed_keys);
    Vec::new()
}

/// Auto-coerce a rendered argument string to a native value: `""`, `null` and `none` become
/// null, `true`/`false` (any case) become booleans, then Python `int()` and `float()` parses
/// are tried. Non-strings pass through.
///
/// Mirrors `StepRenderer._coerce_value` (`renderer.py:238-267`).
pub fn coerce_value(value: Value) -> Value {
    let _ = value;
    Value::Null
}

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
        false
    }

    /// The render context: inputs, steps, the filtered environment, session and project
    /// fields, `today` and `_string_inputs`, plus each step id that is not a reserved context
    /// key as a top-level name.
    ///
    /// Mirrors `StepRenderer.build_render_context` (`renderer.py:132-161`).
    pub fn build_render_context(&self, context: &Context) -> Context {
        let _ = (
            self.templates.is_some(),
            &self.allowed_env_keys,
            self.strict_conditions,
            &self.env,
            &self.today,
            context,
        );
        Map::new()
    }

    /// Render the step's `exec`, `timeout_seconds`, `prompt`, `mcp.arguments`,
    /// `invoke_pipeline` and `wait` fields, returning a rendered copy. Without a template
    /// engine the step is returned unchanged.
    ///
    /// Mirrors `StepRenderer.render_step` (`renderer.py:163-225`).
    pub fn render_step(&self, step: &Value, context: &Context) -> Result<Value, StepRenderError> {
        let _ = (step, context);
        Ok(Value::Null)
    }

    /// Rewrite each `${{ ... }}` to `{{ ... }}` and render the result. Empty text, and any text
    /// without a template engine, returns unchanged.
    ///
    /// Mirrors `StepRenderer.render_string` (`renderer.py:227-236`).
    pub fn render_string(&self, source: &str, context: &Context) -> Result<String, RenderFailure> {
        let _ = (source, context);
        Ok(String::new())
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
        let _ = (expression, context);
        Ok(Value::Null)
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
        let _ = (args, context, options);
        Ok(Map::new())
    }

    /// Resolve `$step_id.output[.field.path]` from `context["steps"]`. A string that is not
    /// such a reference returns itself; a missing step or output resolves to null.
    ///
    /// Mirrors `StepRenderer.resolve_reference` (`renderer.py:352-382`).
    pub fn resolve_reference(&self, reference: &str, context: &Context) -> Value {
        let _ = (reference, context);
        Value::Null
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
        let _ = (step, context);
        Ok(false)
    }
}
