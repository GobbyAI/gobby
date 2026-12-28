use gobby_templates::prompt_loader::{PromptError, PromptTemplate};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value};

const UNTRUSTED_FIELDS: &[&str] = &[
    "task_id",
    "title",
    "description",
    "context_str",
    "research_str",
    "enabled_stages",
];

pub(super) fn render_compile_prompt(
    templates: &Templates,
    prompt: &PromptTemplate,
    context: &Map<String, Value>,
) -> Result<String, PromptError> {
    prompt.render(
        context,
        true,
        Some(&|source, values| {
            templates
                .render_untrusted_prompt(source, values, UNTRUSTED_FIELDS)
                .map_err(|error| error.to_string())
        }),
    )
}

#[cfg(test)]
mod tests;
