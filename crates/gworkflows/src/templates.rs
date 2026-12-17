//! Rule and prompt template rendering in one immutable sandbox.
//!
//! Python keeps three Jinja2 environments: the workflow renderer
//! (`src/gobby/workflows/templates.py:76-90`, lenient undefined, trimmed blocks and
//! the three workflow filters), the same renderer with strict undefined that
//! `TemplateEngine()` builds by default (`templates.py:93-124`), and the prompt renderer
//! (`src/gobby/prompts/loader.py:116-130`, strict undefined and the `untrusted`
//! filter). [`Templates`] builds all three once and never mutates them afterwards.

mod ast;
mod filters;
mod sandbox;
mod scoped;

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use minijinja::{Environment, ErrorKind};
use serde_json::{Map, Value};

use crate::matching::patterns;

pub use filters::{InvisibleCounts, UntrustedKeyError, clean_untrusted_value};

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
}

/// An allowlisted callable exposed to a rule-mode render.
pub type TemplateHelper = Arc<dyn Fn(&[Value]) -> Result<Value, HelperError> + Send + Sync>;

/// The three immutable template environments.
pub struct Templates {
    rule: Environment<'static>,
    prompt: Environment<'static>,
    strict_workflow: Environment<'static>,
}

impl Default for Templates {
    fn default() -> Self {
        Self::new()
    }
}

impl Templates {
    pub fn new() -> Self {
        Self {
            rule: sandbox::environment(TemplateMode::Rule),
            prompt: sandbox::environment(TemplateMode::Prompt),
            strict_workflow: sandbox::environment(TemplateMode::StrictWorkflow),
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
                ValidationRenderError::Render(self.classify(&self.rule, source, context, error))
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
                    .map_err(|error| self.classify(env, source, context, error))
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
        if !source.contains("{{") && !source.contains("{%") {
            return Ok(source.to_owned());
        }
        let error = match self.render_raw(&self.rule, source, context) {
            Ok(rendered) => return Ok(rendered),
            Err(error) => error,
        };
        match sandbox::marker(&error) {
            Some(sandbox::Marker::Security(detail)) => Err(RenderError::Security(detail)),
            Some(sandbox::Marker::Deadline) => Err(RenderError::DeadlineExceeded),
            Some(sandbox::Marker::ToolInputUnavailable(detail)) => Ok(format!(
                "{detail}: resend the call with its complete arguments as a JSON object."
            )),
            None => {
                tracing::warn!(
                    target: "gobby.workflows.templates",
                    kind = ?error.kind(),
                    "failed to render template"
                );
                Ok(source.to_owned())
            }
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
    ) -> RenderError {
        match sandbox::marker(&error) {
            Some(sandbox::Marker::Security(detail)) => return RenderError::Security(detail),
            Some(sandbox::Marker::Deadline) => return RenderError::DeadlineExceeded,
            Some(sandbox::Marker::ToolInputUnavailable(detail)) => {
                return RenderError::Template(detail);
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
                .and_then(|range| ast::undefined_message(source, range, evaluate))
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
