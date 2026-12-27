use anyhow::{Result, anyhow};
use gobby_agents::definition_changes::{
    DefinitionChanges, DefinitionChangesError, DefinitionInputs, build_definition_changes,
    definition_pin, resolved_body,
};
use gobby_agents::personas::persona_definition_changes;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_workflows::matching::selectors::{
    MalformedSkillMetadata, RuleFacts, SkillFacts, resolve_excluded_skills_for_agent,
    resolve_skills_for_agent, resolve_variables_for_agent,
};
use serde_json::{Value, json};

fn fixture() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "fixtures/definition_changes/expected.json"
    ))?)
}

fn list(value: &Value) -> &[Value] {
    value.as_array().expect("fixture list")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("fixture string")
}

fn resolve(case: &Value) -> Result<Value> {
    let body = AgentDefinitionBody::validate(case["body"].clone(), InputMode::IgnoreExtras)
        .map_err(|issues| anyhow!("{}: {issues:?}", text(&case["name"])))?;
    Ok(resolved_body(
        body.normalized(),
        case["cli_source"].as_str(),
    ))
}

fn skill_rows(case: &Value) -> Vec<SkillFacts<'_>> {
    list(&case["skills"])
        .iter()
        .map(|row| SkillFacts {
            name: text(&row["name"]),
            source_type: row["source_type"].as_str().unwrap_or_default(),
            metadata: &row["metadata"],
        })
        .collect()
}

fn row_tags(rows: &[Value]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| {
            row["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .map(text)
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

fn rule_rows<'a>(rows: &'a [Value], tags: &'a [Vec<String>]) -> Vec<RuleFacts<'a>> {
    rows.iter()
        .zip(tags)
        .map(|(row, tags)| RuleFacts {
            name: text(&row["name"]),
            source: text(&row["source"]),
            tags,
            definition: &row["definition_json"],
        })
        .collect()
}

fn build_case(
    case: &Value,
    body: &Value,
) -> std::result::Result<DefinitionChanges, DefinitionChangesError> {
    let rules = list(&case["rules"]);
    let variables = list(&case["variables"]);
    let rule_tags = row_tags(rules);
    let variable_tags = row_tags(variables);
    build_definition_changes(&DefinitionInputs {
        body,
        rules: &rule_rows(rules, &rule_tags),
        skills: &skill_rows(case),
        variables: &rule_rows(variables, &variable_tags),
        defaults: case["defaults"].as_object().expect("fixture defaults"),
        spawned: case["spawned"].as_bool().expect("fixture spawn flag"),
    })
}

fn definition_result(result: DefinitionChanges) -> Value {
    json!({
        "changes": result.changes,
        "active_rules": result.active_rules,
        "active_skills": result.active_skills,
    })
}

#[test]
fn definition_variables_do_not_plant_a_chat_clear_marker() -> Result<()> {
    let case =
        json!({"rules": [], "skills": [], "variables": [], "defaults": {}, "spawned": false});
    let body = json!({
        "name": "fixture-agent",
        "workflows": {"variables": {"_web_chat_cleared": true, "fixture_visible": true}}
    });
    let result = build_case(&case, &body)?;
    assert_eq!(
        result.changes.get("fixture_visible"),
        Some(&Value::Bool(true))
    );
    assert!(!result.changes.contains_key("_web_chat_cleared"));
    Ok(())
}

fn persona_result(
    body: &Value,
    skills: &[SkillFacts<'_>],
) -> Result<Value, MalformedSkillMetadata> {
    let (changes, active_skills) = persona_definition_changes(body, skills)?;
    Ok(json!({"changes": changes, "active_skills": active_skills}))
}

#[test]
fn skill_selectors_match_python() -> Result<()> {
    for case in list(&fixture()?["skills"]) {
        let body = resolve(case)?;
        let skills = skill_rows(case);
        let active = resolve_skills_for_agent(&body, &skills)?;
        assert_eq!(
            json!(active),
            case["expect"]["active"],
            "{}",
            text(&case["name"])
        );
        let excluded = resolve_excluded_skills_for_agent(&body, &skills)?;
        assert_eq!(
            json!(excluded),
            case["expect"]["excluded"],
            "{}",
            text(&case["name"])
        );
    }
    Ok(())
}

#[test]
fn variable_selectors_match_python() -> Result<()> {
    for case in list(&fixture()?["variables"]) {
        let body = resolve(case)?;
        let variables = list(&case["variables"]);
        let tags = row_tags(variables);
        let active = resolve_variables_for_agent(&body, &rule_rows(variables, &tags));
        assert_eq!(json!(active), case["expect"], "{}", text(&case["name"]));
    }
    Ok(())
}

#[test]
fn inherited_provider_resolves_to_the_session_source() -> Result<()> {
    for case in list(&fixture()?["pins"]) {
        let body = resolve(case)?;
        assert_eq!(
            body["provider"],
            case["provider"],
            "{}",
            text(&case["name"])
        );
    }
    Ok(())
}

#[test]
fn definition_pins_match_python() -> Result<()> {
    for case in list(&fixture()?["pins"]) {
        let pin = definition_pin(&resolve(case)?)?;
        assert_eq!(pin, text(&case["expect"]), "{}", text(&case["name"]));
    }
    Ok(())
}

#[test]
fn definition_changes_match_python() -> Result<()> {
    for case in list(&fixture()?["changes"]) {
        let result = build_case(case, &resolve(case)?)?;
        assert_eq!(
            definition_result(result),
            case["expect"],
            "{}",
            text(&case["name"])
        );
    }

    Ok(())
}

#[test]
fn persona_definition_changes_match_python() -> Result<()> {
    for case in list(&fixture()?["persona"]) {
        let actual = persona_result(&resolve(case)?, &skill_rows(case))?;
        assert_eq!(actual, case["expect"], "{}", text(&case["name"]));
    }
    Ok(())
}

fn assert_observed(
    actual: Result<Value, MalformedSkillMetadata>,
    expected: &Value,
    case_name: &str,
) {
    if expected["error"].is_string() {
        assert_eq!(
            actual.map_err(|error| error.skill),
            Err(text(&expected["skill"]).to_owned()),
            "{case_name}"
        );
    } else {
        assert_eq!(actual, Ok(expected["result"].clone()), "{case_name}");
    }
}

#[test]
fn malformed_skill_metadata_fails_where_python_raises() -> Result<()> {
    for case in list(&fixture()?["malformed"]) {
        let name = text(&case["name"]);
        let body = resolve(case)?;
        let skills = skill_rows(case);
        let selected = resolve_skills_for_agent(&body, &skills).and_then(|active| {
            let excluded = resolve_excluded_skills_for_agent(&body, &skills)?;
            Ok(json!({"active": active, "excluded": excluded}))
        });
        assert_observed(selected, &case["expect"]["skills"], name);
        if let Some(expected) = case["expect"].get("changes") {
            let mut input = case.clone();
            input["rules"] = json!([]);
            input["variables"] = json!([]);
            input["defaults"] = json!({});
            input["spawned"] = json!(false);
            let actual = match build_case(&input, &body) {
                Ok(changes) => Ok(definition_result(changes)),
                Err(DefinitionChangesError::SkillMetadata(error)) => Err(error),
                Err(error) => return Err(error.into()),
            };
            assert_observed(actual, expected, name);
        }
        if let Some(expected) = case["expect"].get("persona") {
            assert_observed(persona_result(&body, &skills), expected, name);
        }
    }
    Ok(())
}
