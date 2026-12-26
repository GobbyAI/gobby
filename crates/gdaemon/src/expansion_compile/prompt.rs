use gobby_templates::prompt_loader::{PromptError, PromptTemplate};
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value};

fn render_compile_prompt(
    templates: &Templates,
    prompt: &PromptTemplate,
    context: &Map<String, Value>,
) -> Result<String, PromptError> {
    prompt.render(
        context,
        true,
        Some(&|source, values| {
            templates
                .render(TemplateMode::Prompt, source, values)
                .map_err(|error| error.to_string())
        }),
    )
}

#[cfg(test)]
mod tests;
