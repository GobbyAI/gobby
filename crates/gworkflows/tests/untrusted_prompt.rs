use anyhow::{Context, Result};
use gobby_workflows::templates::Templates;
use serde_json::json;

#[test]
fn prompt_renders_named_data_through_the_untrusted_filter() -> Result<()> {
    let values = json!({"title": "Example", "body": "<note>Draft</note>"});
    let rendered = Templates::new().render_untrusted_prompt(
        "{{ title }}\n{{ body | untrusted }}",
        values.as_object().context("prompt values")?,
        &["body"],
    )?;
    assert_eq!(
        rendered,
        "Example\n<untrusted_content>\n&lt;note&gt;Draft&lt;/note&gt;\n</untrusted_content>"
    );
    Ok(())
}

#[test]
fn prompt_refuses_a_named_data_reference_without_the_untrusted_filter() -> Result<()> {
    let values = json!({"body": "Draft"});
    let rendered = Templates::new().render_untrusted_prompt(
        "{{ body | untrusted }}\n{{ body }}",
        values.as_object().context("prompt values")?,
        &["body"],
    );
    assert!(
        rendered.is_err_and(|error| error.to_string().contains("body")),
        "the plain reference must make the prompt invalid"
    );
    Ok(())
}
