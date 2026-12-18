use std::sync::{LazyLock, Mutex};

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::*;
use crate::seams::HandlerError;

/// Expected text produced by the Python functions on the same synthetic inputs.
static VECTORS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("python_vectors.json")).expect("vectors parse")
});
const PROJECT: Uuid = Uuid::from_u128(1);

fn vectors(key: &str) -> &'static [Value] {
    VECTORS[key].as_array().expect("vector list")
}

fn text(value: &'static Value, key: &str) -> &'static str {
    value[key].as_str().expect("vector text")
}

fn catalog() -> Option<&'static str> {
    VECTORS["catalog"].as_str()
}

fn skills() -> Vec<InstalledSkill> {
    vectors("skills")
        .iter()
        .map(|skill| InstalledSkill {
            name: text(skill, "name").into(),
            description: text(skill, "description").into(),
            internal: false,
            metadata: Some(skill["metadata"].clone()),
        })
        .collect()
}

fn no_template(_: &Map<String, Value>) -> Option<String> {
    None
}

#[derive(Default)]
struct Source {
    reads: Mutex<Vec<(Option<Uuid>, bool)>>,
    unavailable: bool,
}

impl SkillMetadataSource for Source {
    fn installed(
        &self,
        project: Option<Uuid>,
        require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async move {
            self.reads.lock().unwrap().push((project, require_complete));
            if self.unavailable {
                return Err(SkillInterceptionError::Unavailable);
            }
            Ok(skills())
        })
    }

    fn exclusions(
        &self,
        _session: Uuid,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { panic!("prompt routing never reads exclusions") })
    }
}

async fn route(prompt: &str, source: &Source) -> Result<PromptRoute, SkillInterceptionError> {
    let command = prompt_command(prompt).expect("a prompt command");
    route_prompt(&command, catalog(), Some(source), Some(PROJECT)).await
}

fn routes(kinds: &[&str]) -> impl Iterator<Item = &'static Value> {
    vectors("routes")
        .iter()
        .filter(move |route| kinds.contains(&text(route, "kind")))
}

#[test]
fn prompt_commands_are_recognised_like_python() {
    for route in vectors("routes") {
        let prompt = text(route, "prompt");
        let expected = route["prefix"].as_str();
        assert_eq!(
            prompt_command(prompt).map(|command| command.prefix),
            expected,
            "{prompt:?}"
        );
    }
}

#[tokio::test]
async fn help_requests_route_to_help() {
    for vector in routes(&["help"]) {
        let source = Source::default();
        let prompt = text(vector, "prompt");
        assert_eq!(
            route(prompt, &source).await,
            Ok(PromptRoute::Help),
            "{prompt:?}"
        );
        assert!(
            source.reads.lock().unwrap().is_empty(),
            "{prompt:?} read skills"
        );
    }
}

#[tokio::test]
async fn routed_text_matches_python() {
    for vector in routes(&["context", "unknown"]) {
        let prompt = text(vector, "prompt");
        let expected = if text(vector, "kind") == "unknown" {
            PromptRoute::Unknown(text(vector, "name").into())
        } else {
            PromptRoute::Context(text(vector, "context").into())
        };
        assert_eq!(
            route(prompt, &Source::default()).await,
            Ok(expected),
            "{prompt:?}"
        );
    }
}

#[tokio::test]
async fn the_colon_form_does_not_activate() {
    let source = Source::default();
    assert!(matches!(
        route("/gobby agents fixture-agent", &source).await,
        Ok(PromptRoute::Context(context)) if context.starts_with("Activate on the current session.")
    ));
    assert_eq!(
        route("/gobby:agents fixture-agent", &source).await,
        Ok(PromptRoute::Unknown("agents".into()))
    );
    assert_eq!(
        source.reads.lock().unwrap().as_slice(),
        [(Some(PROJECT), false)],
        "only the colon form looks the name up"
    );
}

#[test]
fn menus_match_python_at_each_limit() {
    let installed = skills();
    for menu in vectors("menus") {
        let prefix = text(menu, "prefix");
        let limit = usize::try_from(menu["limit"].as_u64().unwrap()).unwrap();
        assert_eq!(
            help_lists(catalog(), &installed, prefix, limit),
            Ok((
                text(menu, "capabilities").into(),
                text(menu, "skills").into()
            )),
            "{prefix} at {limit}"
        );
    }
    for help in vectors("help") {
        let prefix = text(help, "prefix");
        let ceiling = usize::try_from(help["ceiling"].as_u64().unwrap()).unwrap();
        assert_eq!(
            help_content(catalog(), &installed, prefix, ceiling, &no_template),
            Ok(text(help, "text").into()),
            "{prefix} within {ceiling}"
        );
    }

    // This list fits by characters but not by bytes, so the byte count decides.
    let wide = &VECTORS["wide"];
    let only: Vec<_> = installed
        .into_iter()
        .filter(|skill| skill.name == "synthetic-wide")
        .collect();
    assert!(wide["chars"].as_u64() < wide["bytes"].as_u64());
    let ceiling = usize::try_from(wide["ceiling"].as_u64().unwrap()).unwrap();
    assert_eq!(
        help_content(catalog(), &only, "/gobby", ceiling, &no_template),
        Ok(text(wide, "text").into())
    );

    // An empty list keeps Python's placeholder.
    let (_, standalone) = help_lists(catalog(), &[], "/gobby", 120).expect("lists");
    assert_eq!(standalone, "No installed standalone skills.");

    // A stored template receives the three variables and its text is what is measured.
    let template = |values: &Map<String, Value>| {
        let mut keys: Vec<_> = values.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["capabilities_list", "command_prefix", "skills_list"]);
        Some(format!("rendered {}", values["command_prefix"].as_str()?))
    };
    assert_eq!(
        help_content(catalog(), &skills(), "$gobby", 15, &template),
        Ok("rendered $gobby".into())
    );
    assert_eq!(
        help_content(catalog(), &skills(), "$gobby", 14, &template),
        Ok(format!(
            "{HELP_DIRECTIVE}Gobby help exceeds the display limit. Use `$gobby skills` to browse skills."
        ))
    );
}

#[test]
fn an_unknown_name_is_reported_with_its_close_matches() {
    let installed = skills();
    for case in vectors("not_found") {
        let (name, prefix) = (text(case, "name"), text(case, "prefix"));
        let close: Vec<String> = serde_json::from_value(case["close"].clone()).unwrap();
        assert_eq!(close_matches(&installed, name), close, "{name}");
        assert_eq!(
            not_found_content(name, &close, prefix, &no_template),
            text(case, "text"),
            "{name} {prefix}"
        );
    }
    let many: Vec<_> = (0..7)
        .rev()
        .map(|index| InstalledSkill {
            name: format!("synthetic-{index}"),
            description: String::new(),
            internal: false,
            metadata: None,
        })
        .collect();
    assert_eq!(
        close_matches(&many, "SYNTHETIC"),
        [
            "synthetic-0",
            "synthetic-1",
            "synthetic-2",
            "synthetic-3",
            "synthetic-4"
        ]
    );

    let template = |values: &Map<String, Value>| Some(Value::Object(values.clone()).to_string());
    assert_eq!(
        not_found_content("obb", &["gobby".into()], "$gobby", &template),
        json!({"skill_name": "obb", "close_matches": ["gobby"], "command_prefix": "$gobby"})
            .to_string()
    );
}

#[tokio::test]
async fn an_invalid_catalog_or_failed_lookup_is_an_error() {
    let source = Source::default();
    let command = prompt_command("/gobby synthetic-index").expect("a prompt command");
    for invalid in [
        None,
        Some("{"),
        Some(r#"{"version": 2, "capabilities": []}"#),
    ] {
        assert!(
            route_prompt(&command, invalid, Some(&source), None)
                .await
                .is_err(),
            "{invalid:?}"
        );
        assert!(
            help_lists(invalid, &[], "/gobby", 120).is_err(),
            "{invalid:?}"
        );
        assert!(
            help_content(invalid, &[], "/gobby", 15_000, &no_template).is_err(),
            "{invalid:?}"
        );
    }
    // A help request needs neither the catalog nor a skill read to route.
    let help = prompt_command("/gobby help").expect("a prompt command");
    assert_eq!(
        route_prompt(&help, Some("{"), Some(&source), None).await,
        Ok(PromptRoute::Help)
    );

    let failing = Source {
        unavailable: true,
        ..Source::default()
    };
    let lookup = prompt_command("/gobby synthetic-prefix").expect("a prompt command");
    assert_eq!(
        route_prompt(&lookup, catalog(), Some(&failing), Some(PROJECT)).await,
        Err(SkillInterceptionError::Unavailable)
    );
    assert_eq!(
        help_unavailable(),
        format!("{HELP_DIRECTIVE}Gobby help is unavailable.")
    );
}
