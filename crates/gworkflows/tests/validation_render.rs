use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::Map;

fn render_for_validation(templates: &Templates, source: &str) -> Result<String, String> {
    templates
        .render(TemplateMode::Rule, source, &Map::new())
        .map_err(|error| error.to_string())
}

#[test]
fn validation_renders_valid_text_and_reports_ordinary_failure() {
    let templates = Templates::new();
    assert_eq!(
        render_for_validation(&templates, "{{ 1 + 2 }}").unwrap(),
        "3"
    );
    let invalid = "{{ 1 + 'sample' }}";
    assert_eq!(
        templates
            .render(TemplateMode::Rule, invalid, &Map::new())
            .unwrap(),
        invalid,
        "ordinary runtime retains source fallback"
    );
    assert!(
        render_for_validation(&templates, invalid).is_err(),
        "validation must report render failure"
    );
}
