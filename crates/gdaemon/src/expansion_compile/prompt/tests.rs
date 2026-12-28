use gobby_templates::prompt_loader::PromptTemplate;
use gobby_workflows::templates::Templates;
use serde_json::{Map, json};

use super::render_compile_prompt;

#[test]
fn compile_prompt_caller_guards_all_outside_context_fields() {
    let renderer = Templates::new();
    let context = Map::from_iter([
        ("task_id".into(), json!("synthetic-task")),
        ("title".into(), json!("<external>Title</external>")),
        ("description".into(), json!("External description")),
        ("context_str".into(), json!("External checkout context")),
        ("research_str".into(), json!("External planning context")),
        ("enabled_stages".into(), json!(["synthetic-stage"])),
        ("tdd_mode".into(), json!(true)),
    ]);
    let mut template = PromptTemplate {
        name: "synthetic-override".into(),
        description: "".into(),
        content: "{{ tdd_mode }}\n{{ title | untrusted }}".into(),
        version: "1.0.0".into(),
        variables: None,
        source_path: None,
        scope: "project".into(),
    };
    let safe = render_compile_prompt(&renderer, &template, &context).expect("safe prompt renders");
    assert!(safe.contains("&lt;external&gt;Title&lt;/external&gt;"));
    for field in [
        "task_id",
        "title",
        "description",
        "context_str",
        "research_str",
        "enabled_stages",
    ] {
        template.content = format!("{{{{ {field} }}}}");
        assert!(
            render_compile_prompt(&renderer, &template, &context)
                .is_err_and(|error| error.to_string().contains(field)),
            "unfiltered outside field must be refused: {field}"
        );
    }
}
