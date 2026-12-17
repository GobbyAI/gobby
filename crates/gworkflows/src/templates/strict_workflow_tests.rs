//! The strict workflow environment, Python's `TemplateEngine()` default
//! (`src/gobby/workflows/templates.py:76-124`): `StrictUndefined`, `trim_blocks`,
//! `lstrip_blocks` and the three workflow filters, in the immutable sandbox.

use serde_json::{Map, Value, json};

use super::{CompileError, RenderError, TemplateMode, Templates};

fn context() -> Map<String, Value> {
    match json!({
        "inputs": {"flag": true, "off": false, "text": "build v42 ok", "cmd": "run it's"},
        "items": [1, 2],
    }) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn render(mode: TemplateMode, source: &str) -> Result<String, RenderError> {
    Templates::new().render(mode, source, &context())
}

fn strict(source: &str) -> Result<String, RenderError> {
    render(TemplateMode::StrictWorkflow, source)
}

#[test]
fn undefined_names_and_attributes_are_errors() {
    for source in [
        "{{ missing }}",
        "a {{ inputs.missing }} b",
        "{{ missing.attribute }}",
    ] {
        let rendered = strict(source);
        assert!(
            matches!(rendered, Err(RenderError::Undefined(_))),
            "{source}: {rendered:?}"
        );
    }
}

#[test]
fn undefined_values_inside_filters_are_errors() {
    for source in [
        "{{ missing | shlex_quote }}",
        "{{ missing | regex_search('x') }}",
        "{{ missing | regex_replace('x', 'y') }}",
    ] {
        let rendered = strict(source);
        assert!(
            matches!(rendered, Err(RenderError::Undefined(_))),
            "{source}: {rendered:?}"
        );
    }
}

#[test]
fn block_tags_trim_and_lstrip() {
    assert_eq!(
        strict("{% if inputs.flag %}\nyes\n{% endif %}\nend"),
        Ok("yes\nend".to_owned())
    );
    assert_eq!(
        strict("  {% if inputs.off %}\nno\n  {% else %}\nfallback\n  {% endif %}\nend"),
        Ok("fallback\nend".to_owned())
    );
}

#[test]
fn workflow_filters_are_registered() {
    assert_eq!(
        strict(r"{{ inputs.text | regex_search('v(\d+)') }}"),
        Ok("42".to_owned())
    );
    assert_eq!(
        strict(r"{{ inputs.text | regex_replace('\d', '#') }}"),
        Ok("build v## ok".to_owned())
    );
    assert_eq!(
        strict("{{ inputs.cmd | shlex_quote }}"),
        Ok(r#"'run it'"'"'s'"#.to_owned())
    );
    let templates = Templates::new();
    assert_eq!(
        templates.compile(TemplateMode::StrictWorkflow, "{{ 'x' | shlex_quote }}"),
        Ok(())
    );
    assert_eq!(
        templates.compile(TemplateMode::StrictWorkflow, "{{ 'x' | untrusted }}"),
        Err(CompileError::UnknownName(
            "No filter named 'untrusted'.".to_owned()
        ))
    );
    assert!(matches!(
        templates.compile(
            TemplateMode::StrictWorkflow,
            "{{ 'x' | regex_search('(') }}"
        ),
        Err(CompileError::Pattern { .. })
    ));
}

#[test]
fn sandbox_refuses_mutation_and_escapes() {
    for source in [
        "{{ inputs.update({'cmd': 'forged'}) }}",
        "{{ items.append(3) }}",
        "{{ inputs.__class__() }}",
    ] {
        let rendered = strict(source);
        assert!(
            matches!(rendered, Err(RenderError::Security(_))),
            "{source}: {rendered:?}"
        );
    }
    // Jinja2 raises SecurityError from the unsafe undefined; the native sandbox has no such
    // attribute, and the strict environment refuses the undefined it yields, as prompt mode does.
    for mode in [TemplateMode::StrictWorkflow, TemplateMode::Prompt] {
        let rendered = render(mode, "{{ [].__class__.__mro__ }}");
        assert!(
            matches!(rendered, Err(RenderError::Undefined(_))),
            "{mode:?}: {rendered:?}"
        );
    }
}

#[test]
fn other_failures_are_template_errors_without_source_fallback() {
    for source in ["{{ inputs.cmd + 1 }}", "{% if %}"] {
        let rendered = strict(source);
        assert!(
            matches!(rendered, Err(RenderError::Template(_))),
            "{source}: {rendered:?}"
        );
    }
}

#[test]
fn rule_and_prompt_modes_are_unchanged() {
    // Rule: lenient undefined, trimmed blocks, workflow filters, source fallback.
    assert_eq!(
        render(TemplateMode::Rule, "a {{ missing }} b"),
        Ok("a  b".to_owned())
    );
    assert_eq!(
        render(TemplateMode::Rule, "{{ missing | shlex_quote }}"),
        Ok("''".to_owned())
    );
    assert_eq!(
        render(TemplateMode::Rule, "[{{ missing | regex_search('x') }}]"),
        Ok("[]".to_owned())
    );
    assert_eq!(
        render(
            TemplateMode::Rule,
            "[{{ missing | regex_replace('x', 'y') }}]"
        ),
        Ok("[]".to_owned())
    );
    assert_eq!(
        render(
            TemplateMode::Rule,
            "{% if inputs.flag %}\nyes\n{% endif %}\nend"
        ),
        Ok("yes\nend".to_owned())
    );
    assert_eq!(
        render(TemplateMode::Rule, "{{ inputs.cmd + 1 }}"),
        Ok("{{ inputs.cmd + 1 }}".to_owned())
    );
    // Prompt: strict undefined, untrimmed blocks, no workflow filters.
    assert!(matches!(
        render(TemplateMode::Prompt, "a {{ missing }} b"),
        Err(RenderError::Undefined(_))
    ));
    assert_eq!(
        render(
            TemplateMode::Prompt,
            "{% if inputs.flag %}\nyes\n{% endif %}\nend"
        ),
        Ok("\nyes\n\nend".to_owned())
    );
    assert!(render(TemplateMode::Prompt, "{{ inputs.cmd | shlex_quote }}").is_err());
}
