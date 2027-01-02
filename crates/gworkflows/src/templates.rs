//! Rule and prompt template rendering in one immutable sandbox.
//!
//! Python keeps three Jinja2 environments: the workflow renderer
//! (`src/gobby/workflows/templates.py:76-90`, lenient undefined, trimmed blocks and
//! the three workflow filters), the same renderer with strict undefined that
//! `TemplateEngine()` builds by default (`templates.py:93-124`), and the prompt renderer
//! (`src/gobby/prompts/loader.py:116-130`, strict undefined and the `untrusted`
//! filter). [`Templates`] builds all three once and never mutates them afterwards.

mod ast;
mod bounded;
mod filters;
mod nested_format;
mod sandbox;
mod scoped;
mod unsafe_use;

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use minijinja::{Environment, ErrorKind};
use serde_json::{Map, Value};

use crate::matching::patterns;

use ast::Evaluate;
pub use filters::{InvisibleCounts, UntrustedKeyError, clean_untrusted_value};

/// The most bytes a definition request body may carry. A bounded validation render may not
/// write more than this either: a template that expands past what any definition could send
/// is refused deterministically. Python has no such bound (named difference).
pub const DEFINITION_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The work budget of one bounded validation render, in minijinja fuel (about one unit per
/// instruction or per 64 bytes of data). Python's dry run renders without a bound; a stored
/// or authored template must not be able to tie up the daemon, so the native dry run refuses
/// a template that runs out (named difference).
///
/// The budget covers one whole validation: its renders split it evenly
/// ([`Templates::share_validation_budget`]), and they share one [`DEFINITION_BODY_LIMIT`] of
/// output. Fuel charges every instruction, the data templates create (literals, operators,
/// built-in filters and the output, about one unit per 64 bytes, paid before a sized value such
/// as `"x" * n` is built), and the items built-in filters iterate or sort, so it bounds both time
/// and intermediate allocation: about 100,000 instructions or 6 MB in all. Gobby's native
/// filters pay the same fuel before they allocate or iterate (`tojson`'s conversion, text and
/// escaping; the regex filters' subject, matcher calls, capture slots and output), the regex
/// filters match through the shared bounded matcher, and the dry run's helpers return without
/// running. A failed render's undefined message evaluates only name-and-lookup bases, so no
/// evaluation runs outside this budget.
///
/// Measured 2026-12-17 over the 312 bundled rules with an empty context: every dry render fits
/// in 30 fuel (one needs more than 10), and no rule carries more than two templated fields, so
/// each field's share is at least 1,600 times what it uses.
pub const VALIDATION_RENDER_FUEL: u64 = 100_000;

const WORK_LIMIT_MESSAGE: &str = "template work limit exceeded";
const OUTPUT_LIMIT_MESSAGE: &str = "template output limit exceeded";

/// Render output that refuses a write past `limit` bytes.
struct CappedOutput {
    bytes: Vec<u8>,
    limit: usize,
    overflowed: bool,
}

impl std::io::Write for CappedOutput {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(chunk.len()) > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::other(OUTPUT_LIMIT_MESSAGE));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Which of Python's three environments a template renders in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateMode {
    /// The workflow renderer used for rule effects and agent prompts.
    Rule,
    /// The prompt renderer behind gtpl's `PromptTemplate::render`.
    Prompt,
    /// `TemplateEngine()`'s default environment: the workflow renderer's trimmed blocks and
    /// filters with strict undefined, failing instead of falling back to the source.
    StrictWorkflow,
}

/// A render failure that the caller must see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// A strict-undefined lookup failed (prompt and strict workflow modes).
    Undefined(String),
    /// The sandbox refused a mutation or an unsafe attribute (every mode).
    Security(String),
    /// A helper hit its database deadline or was cancelled (rule mode).
    DeadlineExceeded,
    /// Any other parse or render failure (prompt and strict workflow modes).
    Template(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined(detail) => write!(formatter, "UndefinedError: {detail}"),
            Self::Security(detail) => write!(formatter, "SecurityError: {detail}"),
            Self::DeadlineExceeded => formatter.write_str("DeadlineExceeded"),
            Self::Template(detail) => write!(formatter, "TemplateError: {detail}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// A strict validation render failure, without the rule runtime's source fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationRenderError {
    /// Ordinary template, sandbox or helper failure.
    Render(RenderError),
    /// The shared pattern matcher could not complete a capture read.
    Pattern(patterns::PatternRuntimeError),
}

impl fmt::Display for ValidationRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => write!(formatter, "{error}"),
            Self::Pattern(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ValidationRenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(error) => Some(error),
            Self::Pattern(error) => Some(error),
        }
    }
}

/// Why a template does not compile for native rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// The template does not parse.
    Syntax(String),
    /// The template names a filter or test the mode does not register.
    UnknownName(String),
    /// A string literal whose rendered value would differ from Python's.
    Literal {
        literal_span: Range<usize>,
        detail: String,
    },
    /// A literal pattern of a regex filter is rejected by both regex engines.
    Pattern {
        literal_span: Range<usize>,
        error: patterns::PatternIncompatible,
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(detail) | Self::UnknownName(detail) => formatter.write_str(detail),
            Self::Literal {
                literal_span,
                detail,
            } => write!(
                formatter,
                "string literal at bytes {}..{} {detail}",
                literal_span.start, literal_span.end
            ),
            Self::Pattern {
                literal_span,
                error,
            } => write!(
                formatter,
                "regex literal at bytes {}..{}: {error}",
                literal_span.start, literal_span.end
            ),
        }
    }
}

impl std::error::Error for CompileError {}

/// The workflow regex filter that receives a literal pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegexFilter {
    Search,
    Replace,
}

/// A string literal passed as the pattern of `regex_search` or `regex_replace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralPattern {
    pub filter: RegexFilter,
    /// The pattern after Python string-literal escapes.
    pub pattern: String,
    /// Byte range of the quoted literal in the template source.
    pub literal_span: Range<usize>,
}

/// A failure a rule-mode helper reports to the renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperError {
    /// A database deadline or query cancellation; it is never folded into a default.
    DeadlineExceeded,
    /// The tool input could not be read; rendering yields Python's explanation.
    ToolInputUnavailable(String),
    /// Any other failure; rule mode falls back to the template text.
    Failed(String),
    /// A dry run cannot call this helper; a strict render reports it as undefined, as Python's
    /// validator treats a helper that needs runtime context.
    Unavailable(String),
}

/// An allowlisted callable exposed to a rule-mode render.
pub type TemplateHelper = Arc<dyn Fn(&[Value]) -> Result<Value, HelperError> + Send + Sync>;

/// A helper a bounded render answers without running: it sees only the call's shape (how many
/// positional arguments, and the keyword names in order), never an argument value, and always
/// fails. Jinja passes an undefined argument through to the call, so the shape is judged first.
pub type DryHelper = Arc<dyn Fn(usize, &[&str]) -> HelperError + Send + Sync>;

/// The three immutable template environments.
pub struct Templates {
    rule: Environment<'static>,
    prompt: Environment<'static>,
    strict_workflow: Environment<'static>,
    /// The strict workflow environment with a share of [`VALIDATION_RENDER_FUEL`], for bounded
    /// renders.
    bounded: Environment<'static>,
    /// Output bytes the bounded renders of this validation may still write.
    output_left: usize,
}

impl Default for Templates {
    fn default() -> Self {
        Self::new()
    }
}

impl Templates {
    pub fn new() -> Self {
        let mut bounded = sandbox::environment(TemplateMode::StrictWorkflow);
        bounded.set_fuel(Some(VALIDATION_RENDER_FUEL));
        bounded::register(&mut bounded);
        Self {
            rule: sandbox::environment(TemplateMode::Rule),
            prompt: sandbox::environment(TemplateMode::Prompt),
            strict_workflow: sandbox::environment(TemplateMode::StrictWorkflow),
            bounded,
            output_left: DEFINITION_BODY_LIMIT,
        }
    }

    /// Share [`VALIDATION_RENDER_FUEL`] across the `renders` bounded renders of one validation,
    /// so their total work stays within it however many fields a definition carries.
    pub fn share_validation_budget(&mut self, renders: usize) {
        let renders = u64::try_from(renders.max(1)).unwrap_or(u64::MAX);
        self.bounded
            .set_fuel(Some(VALIDATION_RENDER_FUEL / renders));
        self.output_left = DEFINITION_BODY_LIMIT;
    }

    /// Render in strict workflow mode within this render's share of the fuel and the output
    /// bytes every bounded render shares ([`DEFINITION_BODY_LIMIT`] in all); running out of
    /// either is a template refusal.
    pub fn render_bounded(
        &mut self,
        source: &str,
        context: &Map<String, Value>,
        helpers: &[(&str, DryHelper)],
    ) -> Result<String, RenderError> {
        let mut output = CappedOutput {
            bytes: Vec::new(),
            limit: self.output_left,
            overflowed: false,
        };
        let result = self.render_bounded_into(source, context, helpers, &mut output);
        self.output_left = self.output_left.saturating_sub(output.bytes.len());
        result.map(|()| output.bytes).and_then(|bytes| {
            String::from_utf8(bytes)
                .map_err(|_| RenderError::Template("template output is not UTF-8".to_owned()))
        })
    }

    fn render_bounded_into(
        &self,
        source: &str,
        context: &Map<String, Value>,
        helpers: &[(&str, DryHelper)],
        output: &mut CappedOutput,
    ) -> Result<(), RenderError> {
        let env = &self.bounded;
        let rendered = env.template_from_str(source).and_then(|template| {
            ast::check_source_literals(source).map_err(|error| {
                minijinja::Error::new(ErrorKind::SyntaxError, error.to_string())
            })?;
            template
                .render_captured_to(sandbox::dry_context(context, helpers), &mut *output)
                .map(drop)
        });
        match rendered {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::OutOfFuel => {
                Err(RenderError::Template(WORK_LIMIT_MESSAGE.to_owned()))
            }
            Err(_) if output.overflowed => {
                Err(RenderError::Template(OUTPUT_LIMIT_MESSAGE.to_owned()))
            }
            Err(error) => Err(self.classify(env, source, context, error, Evaluate::PathsOnly)),
        }
    }

    /// Render `source` over a snapshot of `context`.
    pub fn render(
        &self,
        mode: TemplateMode,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<String, RenderError> {
        self.render_with_helpers(mode, source, context, &[])
    }

    /// Render a prompt whose caller names fields carrying untrusted text.
    pub fn render_untrusted_prompt(
        &self,
        source: &str,
        context: &Map<String, Value>,
        untrusted_fields: &[&str],
    ) -> Result<String, RenderError> {
        ast::check_untrusted_output(source, untrusted_fields)?;
        self.render(TemplateMode::Prompt, source, context)
    }

    /// Render in the rule environment for validation, reporting failures instead
    /// of returning the original template source.
    pub fn render_for_validation(
        &self,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<String, ValidationRenderError> {
        self.render_raw(&self.rule, source, || sandbox::context(context, &[]))
            .map_err(|error| {
                let mut cause = std::error::Error::source(&error);
                while let Some(current) = cause {
                    if let Some(pattern) = current.downcast_ref::<patterns::PatternRuntimeError>() {
                        return ValidationRenderError::Pattern(*pattern);
                    }
                    cause = current.source();
                }
                ValidationRenderError::Render(self.classify(
                    &self.rule,
                    source,
                    context,
                    error,
                    Evaluate::Any,
                ))
            })
    }

    /// Render with allowlisted helpers added to the context, as Python merges
    /// `allowed_funcs` over the evaluation context (`engine/templating.py:303-320`).
    pub fn render_with_helpers(
        &self,
        mode: TemplateMode,
        source: &str,
        context: &Map<String, Value>,
        helpers: &[(&str, TemplateHelper)],
    ) -> Result<String, RenderError> {
        match mode {
            TemplateMode::Rule => self.render_rule(source, || sandbox::context(context, helpers)),
            TemplateMode::Prompt | TemplateMode::StrictWorkflow => {
                let env = self.environment(mode);
                self.render_raw(env, source, || sandbox::context(context, helpers))
                    .map_err(|error| self.classify(env, source, context, error, Evaluate::Any))
            }
        }
    }

    fn environment(&self, mode: TemplateMode) -> &Environment<'static> {
        match mode {
            TemplateMode::Rule => &self.rule,
            TemplateMode::Prompt => &self.prompt,
            TemplateMode::StrictWorkflow => &self.strict_workflow,
        }
    }

    // Plain text returns unchanged, sandbox and deadline errors propagate, an
    // unreadable tool input explains itself, and anything else yields the source.
    fn render_rule(
        &self,
        source: &str,
        context: impl FnOnce() -> minijinja::Value,
    ) -> Result<String, RenderError> {
        match self.render_rule_checked(source, context) {
            Err(RenderError::Template(kind)) => {
                tracing::warn!(
                    target: "gobby.workflows.templates",
                    kind = %kind,
                    "failed to render template"
                );
                Ok(source.to_owned())
            }
            result => result,
        }
    }

    /// As `render_rule`, with the fallback case returned as `RenderError::Template` carrying
    /// only the MiniJinja error kind, so the rule pass can log it under the rule's name.
    fn render_rule_checked(
        &self,
        source: &str,
        context: impl FnOnce() -> minijinja::Value,
    ) -> Result<String, RenderError> {
        if !source.contains("{{") && !source.contains("{%") {
            return Ok(source.to_owned());
        }
        let context = context();
        let rendered = match self.render_raw(&self.rule, source, || context.clone()) {
            Ok(rendered) => Ok(rendered),
            Err(error) => match sandbox::marker(&error) {
                Some(sandbox::Marker::Security(detail)) => {
                    return Err(RenderError::Security(detail));
                }
                Some(sandbox::Marker::Deadline) => return Err(RenderError::DeadlineExceeded),
                Some(sandbox::Marker::ToolInputUnavailable(detail)) => {
                    return Ok(format!(
                        "{detail}: resend the call with its complete arguments as a JSON object."
                    ));
                }
                Some(sandbox::Marker::HelperUnavailable(_)) | None => {
                    Err(RenderError::Template(format!("{:?}", error.kind())))
                }
            },
        };
        match unsafe_use::refused_use(source, &context) {
            Some(detail) => Err(RenderError::Security(detail)),
            None => rendered,
        }
    }

    fn render_raw(
        &self,
        env: &Environment<'static>,
        source: &str,
        context: impl FnOnce() -> minijinja::Value,
    ) -> Result<String, minijinja::Error> {
        let template = env.template_from_str(source)?;
        // Never run a literal Python would read differently; rule mode returns the source.
        ast::check_source_literals(source).map_err(|error| {
            minijinja::Error::new(minijinja::ErrorKind::SyntaxError, error.to_string())
        })?;
        template.render(context())
    }

    fn classify(
        &self,
        env: &Environment<'static>,
        source: &str,
        context: &Map<String, Value>,
        error: minijinja::Error,
        evaluate_bases: Evaluate,
    ) -> RenderError {
        match sandbox::marker(&error) {
            Some(sandbox::Marker::Security(detail)) => return RenderError::Security(detail),
            Some(sandbox::Marker::Deadline) => return RenderError::DeadlineExceeded,
            Some(sandbox::Marker::ToolInputUnavailable(detail)) => {
                return RenderError::Template(detail);
            }
            Some(sandbox::Marker::HelperUnavailable(detail)) => {
                return RenderError::Undefined(detail);
            }
            None => {}
        }
        if error.kind() == ErrorKind::UndefinedError {
            let evaluate = |expression: &str| {
                env.compile_expression(expression)
                    .and_then(|compiled| compiled.eval(sandbox::context(context, &[])))
                    .ok()
            };
            if let Some(detail) = error
                .range()
                .and_then(|range| ast::undefined_message(source, range, evaluate_bases, evaluate))
            {
                return RenderError::Undefined(detail);
            }
            return RenderError::Undefined(error.detail().unwrap_or("undefined value").into());
        }
        RenderError::Template(
            error
                .detail()
                .map_or_else(|| error.to_string(), str::to_owned),
        )
    }

    /// Check that `source` compiles for native rendering in `mode`: it parses,
    /// names only registered filters and tests, as Jinja2 checks at compile time,
    /// and every literal regex pattern compiles through the shared matcher.
    pub fn compile(&self, mode: TemplateMode, source: &str) -> Result<(), CompileError> {
        self.environment(mode)
            .template_from_str(source)
            .map_err(|error| CompileError::Syntax(error.to_string()))?;
        ast::check_names(source, mode)?;
        ast::check_source_literals(source)?;
        if mode != TemplateMode::Prompt {
            for literal in Self::literal_patterns(source)? {
                patterns::compile(&literal.pattern).map_err(|error| CompileError::Pattern {
                    literal_span: literal.literal_span.clone(),
                    error,
                })?;
            }
        }
        Ok(())
    }

    /// Literal patterns of `regex_search` and `regex_replace`, in source order.
    pub fn literal_patterns(source: &str) -> Result<Vec<LiteralPattern>, CompileError> {
        ast::literal_patterns(source)
    }

    /// The bare names `source` calls that `mode` neither defines as a global nor `source`
    /// defines as a macro, in source order: the calls Python's validator checks against the
    /// rule's helper vocabulary.
    pub fn free_calls(
        &self,
        mode: TemplateMode,
        source: &str,
    ) -> Result<Vec<String>, CompileError> {
        let env = self.environment(mode);
        let calls = ast::call_names(source)?;
        Ok(calls
            .calls
            .into_iter()
            .filter(|name| {
                !calls.macros.contains(name) && !env.globals().any(|(global, _)| global == name)
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "templates/strict_workflow_tests.rs"]
mod strict_workflow_tests;

#[cfg(test)]
mod tests {
    use super::{CompileError, TemplateMode, Templates};

    #[test]
    fn unused_filter_center_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | center }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'center'.".to_owned()
                ))
            );
        }
    }

    #[test]
    fn unused_filter_forceescape_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | forceescape }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'forceescape'.".to_owned()
                ))
            );
        }
    }

    #[test]
    fn unused_filter_urlize_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | urlize }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'urlize'.".to_owned()
                ))
            );
        }
    }

    #[test]
    fn unused_filter_xmlattr_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | xmlattr }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'xmlattr'.".to_owned()
                ))
            );
        }
    }

    #[test]
    fn unused_filter_wordcount_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | wordcount }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'wordcount'.".to_owned()
                ))
            );
        }
    }

    #[test]
    fn unused_filter_wordwrap_is_refused() {
        let templates = Templates::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert_eq!(
                templates.compile(mode, "{{ 'sample' | wordwrap }}"),
                Err(CompileError::UnknownName(
                    "No filter named 'wordwrap'.".to_owned()
                ))
            );
        }
    }

    // Jinja2 renders these as 'a\\/b', '\U0001f600', '\x07', 'ab' and 'ab' joined
    // before the regex runs; minijinja's value differs, so each is refused.
    #[test]
    fn literals_python_decodes_differently_are_refused() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        for source in [
            r"{{ 'a\/b' }}",
            r"{{ '\U0001F600' }}",
            r"{{ '\a' }}",
            "{{ 'a' 'b' }}",
            "{{ 'x' | regex_search('[' ']') }}",
        ] {
            assert!(
                matches!(
                    templates.compile(TemplateMode::Rule, source),
                    Err(CompileError::Literal { .. })
                ),
                "{source}"
            );
            let rendered = templates.render(TemplateMode::Rule, source, &context);
            assert_eq!(rendered.as_deref().ok(), Some(source));
            assert!(
                templates
                    .render(TemplateMode::Prompt, source, &context)
                    .is_err()
            );
        }
        let source = r"{{ 'x\d\n' }}";
        assert_eq!(templates.compile(TemplateMode::Rule, source), Ok(()));
        let rendered = templates.render(TemplateMode::Rule, source, &context);
        assert_eq!(rendered.as_deref().ok(), Some("x\\d\n"));
    }

    fn refused_literal_rule_render(source: &str) -> Result<String, super::RenderError> {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            assert!(
                matches!(
                    templates.compile(mode, source),
                    Err(CompileError::Literal { .. })
                ),
                "{source:?} in {mode:?}"
            );
        }
        assert!(
            templates
                .render(TemplateMode::Prompt, source, &context)
                .is_err()
        );
        templates.render(TemplateMode::Rule, source, &context)
    }

    #[test]
    fn python_vertical_tab_escape_is_refused() {
        // Jinja2 renders U+000B; the native literal decoder differs.
        let source = r"{{ '\v' }}";
        assert_eq!(refused_literal_rule_render(source), Ok(source.to_owned()));
    }

    #[test]
    fn python_adjacent_string_literals_are_refused() {
        // Jinja2 joins these literals to "leftright".
        let source = "{{ 'left' 'right' }}";
        assert_eq!(refused_literal_rule_render(source), Ok(source.to_owned()));
    }

    #[test]
    fn python_named_unicode_escape_is_refused() {
        // Jinja2 resolves the Unicode name to "A".
        let source = r"{{ '\N{LATIN CAPITAL LETTER A}' }}";
        assert_eq!(refused_literal_rule_render(source), Ok(source.to_owned()));
    }

    #[test]
    fn python_crlf_in_string_literal_is_refused() {
        // Jinja2 normalizes the literal to "a\nb".
        let source = "{{ 'a\r\nb' }}";
        assert_eq!(refused_literal_rule_render(source), Ok(source.to_owned()));
    }

    // Jinja2's output: template-built dicts keep insertion order.
    #[test]
    fn template_dicts_keep_insertion_order() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        for (source, expected) in [
            ("{% for k in {'z':1,'a':2} %}{{k}}{% endfor %}", "za"),
            ("{{ {'z':1,'a':2} }}", "{'z': 1, 'a': 2}"),
            ("{% set d = dict(z=1, a=2) %}{{ d | list }}", "['z', 'a']"),
        ] {
            let rendered = templates.render(TemplateMode::Rule, source, &context);
            assert_eq!(rendered.as_deref().ok(), Some(expected), "{source}");
        }
    }

    // Jinja2's output in both environments (ImmutableSandboxedEnvironment, measured).
    #[test]
    fn contrib_filters_match_jinja2() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        for (source, expected) in [
            ("{{ 4100000 | filesizeformat }}", "4.1 MB"),
            (
                "{{ '<b>Hello</b>  <!-- note -->world &amp; you' | striptags }}",
                "Hello world & you",
            ),
            ("{{ 'my search/path' | urlencode }}", "my%20search/path"),
            ("{{ ['only'] | random }}", "only"),
        ] {
            for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
                assert_eq!(templates.compile(mode, source), Ok(()), "{source}");
                let rendered = templates.render(mode, source, &context);
                assert_eq!(rendered.as_deref().ok(), Some(expected), "{source}");
            }
        }
    }

    // Jinja2 returns an undefined for an empty sequence: '[]' in the rule environment,
    // UndefinedError in the strict prompt environment.
    #[test]
    fn random_of_an_empty_sequence_is_undefined() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        let source = "[{{ [] | random }}]";
        let rendered = templates.render(TemplateMode::Rule, source, &context);
        assert_eq!(rendered.as_deref().ok(), Some("[]"));
        let rendered = templates.render(TemplateMode::Prompt, source, &context);
        assert!(
            matches!(rendered, Err(super::RenderError::Undefined(_))),
            "{rendered:?}"
        );
    }

    // D84 (lead ruling 9cad4ce7): native results that differ from Jinja2's. Each comment
    // gives Jinja2's measured result.
    fn rendered_in_both_modes(source: &str) -> [Result<String, super::RenderError>; 2] {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        [TemplateMode::Rule, TemplateMode::Prompt]
            .map(|mode| templates.render(mode, source, &context))
    }

    #[test]
    fn native_filesizeformat_keeps_a_fractional_byte_count() {
        // Jinja2: '13 Bytes'.
        let expected = Ok("13.5 Bytes".to_owned());
        assert_eq!(
            rendered_in_both_modes("{{ 13.5 | filesizeformat }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_filesizeformat_scales_a_negative_size() {
        // Jinja2: '-2048 Bytes'.
        let expected = Ok("-2.0 kB".to_owned());
        assert_eq!(
            rendered_in_both_modes("{{ -2048 | filesizeformat }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_filesizeformat_refuses_a_numeric_string() {
        // Jinja2: '13 Bytes'.
        let source = "{{ '13' | filesizeformat }}";
        let [rule, prompt] = rendered_in_both_modes(source);
        assert_eq!(rule, Ok(source.to_owned()));
        assert!(
            matches!(prompt, Err(super::RenderError::Template(_))),
            "{prompt:?}"
        );
    }

    #[test]
    fn native_striptags_keeps_an_unknown_entity() {
        // Jinja2: 'x © y'.
        let expected = Ok("x &copy; y".to_owned());
        assert_eq!(
            rendered_in_both_modes("{{ 'x &copy; y' | striptags }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_urlencode_escapes_a_tilde() {
        // Jinja2: 'a~b'.
        let expected = Ok("a%7Eb".to_owned());
        assert_eq!(
            rendered_in_both_modes("{{ 'a~b' | urlencode }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_urlencode_keeps_mapping_slashes_and_spaces_as_percent() {
        // Jinja2: 'q=my+search&p=a%2Fb'.
        let expected = Ok("q=my%20search&p=a/b".to_owned());
        assert_eq!(
            rendered_in_both_modes("{{ {'q': 'my search', 'p': 'a/b'} | urlencode }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_urlencode_of_none_is_empty() {
        // Jinja2: 'None'.
        let expected = Ok(String::new());
        assert_eq!(
            rendered_in_both_modes("{{ none | urlencode }}"),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn native_random_of_an_empty_sequence_names_no_reason() {
        // Jinja2 prompt mode: UndefinedError 'No random item, sequence was empty.'
        let [_, prompt] = rendered_in_both_modes("{{ [] | random }}");
        assert_eq!(
            prompt,
            Err(super::RenderError::Undefined("undefined value".to_owned()))
        );
    }

    #[test]
    fn native_random_is_seeded_by_a_rand_seed_variable() {
        // Jinja2 ignores RAND_SEED and draws from Python's random module.
        let templates = Templates::new();
        let mut context = serde_json::Map::new();
        context.insert("RAND_SEED".to_owned(), serde_json::json!(7));
        let source = "{{ ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h'] | random }}";
        for mode in [TemplateMode::Rule, TemplateMode::Prompt] {
            for _ in 0..3 {
                let rendered = templates.render(mode, source, &context);
                assert_eq!(rendered.as_deref().ok(), Some("a"), "{mode:?}");
            }
        }
    }
}
