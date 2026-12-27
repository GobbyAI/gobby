//! Skill routing metadata and session exclusions on an isolated migrated hub.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::hook_skill_metadata::HubSkillMetadata;
use gobby_ingress::handlers::skill_interceptor::{SkillInterceptionError, SkillMetadataSource};
use gobby_ingress::seams::HandlerError;
use gobby_skills::mcp::DiscoveryExclusions;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use crate::hook_execution::{EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

const OTHER_SESSION: &str = "22222222-3333-4444-8555-666666666666";

struct Rig {
    hub: Hub,
    source: HubSkillMetadata,
    runtime: Runtime,
}

impl Rig {
    fn new() -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
        hub.session(
            OTHER_SESSION,
            "fixture-external-2",
            HUB,
            "grok",
            NODE_PROJECT,
        )?;
        Ok(Self {
            source: HubSkillMetadata::new(Arc::clone(&hub.pool)),
            hub,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
    }

    fn sql(&self, statement: &str) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.batch_execute(statement)?;
        Ok(())
    }

    fn skill(
        &self,
        project: Option<&str>,
        name: &str,
        enabled: bool,
        metadata: &Value,
    ) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO skills
                 (id, project_id, name, description, content, source_type, enabled, metadata)
             VALUES (gen_random_uuid(), $1::text::uuid, $2,
                     $2 || ' in ' || coalesce($1, 'global'), 'fixture body', 'local', $3,
                     $4::text::jsonb)",
            &[&project, &name, &enabled, &metadata.to_string()],
        )?;
        Ok(())
    }

    fn definition(&self, project: Option<&str>, name: &str, body: &Value) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb)",
            &[&project, &name, &body.to_string()],
        )?;
        Ok(())
    }

    fn variables(&self, session: &str, variables: &Value) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&session, &variables.to_string()],
        )?;
        Ok(())
    }

    fn excluded(&self, project: Option<&str>) -> Result<Result<Vec<String>, HandlerError>> {
        let project = project.map(uuid).transpose()?;
        Ok(self
            .runtime
            .block_on(self.source.exclusions(uuid(SESSION)?, project)))
    }
}

fn excluding(name: &str, selectors: &[&str]) -> Value {
    json!({"name": name, "prompts": {"agent": "Fixture prompt."}, "workflows": {
        "rule_selectors": {}, "skill_selectors": {"exclude": selectors}}})
}

fn names(names: &[&str]) -> Result<Vec<String>, HandlerError> {
    Ok(names.iter().map(|name| (*name).to_owned()).collect())
}

#[test]
fn installed_returns_only_the_supplied_project_and_global_skills() -> Result<()> {
    let rig = Rig::new()?;
    let internal = json!({"gobby": {"internal": true}});
    rig.skill(None, "fixture-a", true, &json!({}))?;
    rig.skill(Some(PROJECT), "fixture-a", true, &internal)?;
    rig.skill(None, "fixture-b", true, &json!({"tier": 1}))?;
    rig.skill(Some(PROJECT), "fixture-b", false, &json!({}))?;
    rig.skill(Some(NODE_PROJECT), "fixture-c", true, &json!({}))?;

    for (project, expected) in [
        (
            Some(PROJECT),
            [
                ("fixture-a", PROJECT, true, internal),
                ("fixture-b", "global", false, json!({"tier": 1})),
            ],
        ),
        (
            None,
            [
                ("fixture-a", "global", false, json!({})),
                ("fixture-b", "global", false, json!({"tier": 1})),
            ],
        ),
    ] {
        let installed = rig
            .runtime
            .block_on(rig.source.installed(project.map(uuid).transpose()?, true))
            .expect("installed skills");
        let actual: Vec<_> = installed
            .into_iter()
            .map(|skill| {
                (
                    skill.name,
                    skill.description,
                    skill.internal,
                    skill.metadata,
                )
            })
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(name, scope, internal, metadata)| {
                (
                    name.to_owned(),
                    format!("{name} in {scope}"),
                    internal,
                    Some(metadata),
                )
            })
            .collect();
        assert_eq!(actual, expected, "{project:?}");
    }
    Ok(())
}

#[test]
fn exclusions_follow_the_current_persona_then_agent() -> Result<()> {
    let rig = Rig::new()?;
    for name in ["fixture-a", "fixture-b", "fixture-c"] {
        rig.skill(None, name, true, &json!({}))?;
    }
    for (name, selector) in [
        ("fixture-agent", "fixture-a"),
        ("fixture-persona", "fixture-b"),
        ("fixture-other", "fixture-c"),
    ] {
        rig.definition(None, name, &excluding(name, &[selector]))?;
    }
    rig.variables(OTHER_SESSION, &json!({"_persona_name": "fixture-other"}))?;

    for (variables, expected) in [
        (json!({"_agent_type": "fixture-agent"}), "fixture-a"),
        (
            json!({"_persona_name": "fixture-persona", "_agent_type": "fixture-agent"}),
            "fixture-b",
        ),
        (
            json!({"_persona_name": "", "_agent_type": "fixture-agent"}),
            "fixture-a",
        ),
        (
            json!({"_persona_name": [], "_agent_type": "fixture-agent"}),
            "fixture-a",
        ),
        (json!({"_agent_type": "fixture-persona"}), "fixture-b"),
    ] {
        rig.variables(SESSION, &variables)?;
        assert_eq!(
            rig.excluded(Some(PROJECT))?,
            names(&[expected]),
            "{variables}"
        );
    }
    Ok(())
}

#[test]
fn exclusions_use_the_session_project_when_none_is_supplied() -> Result<()> {
    let rig = Rig::new()?;
    for (project, selector) in [(None, "fixture-a"), (Some(PROJECT), "fixture-b")] {
        rig.skill(None, selector, true, &json!({}))?;
        rig.definition(
            project,
            "fixture-agent",
            &excluding("fixture-agent", &[selector]),
        )?;
    }
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;

    assert_eq!(rig.excluded(None)?, names(&["fixture-b"]));
    // A supplied project is the scope, as in Python.
    assert_eq!(rig.excluded(Some(NODE_PROJECT))?, names(&["fixture-a"]));
    Ok(())
}

#[test]
fn exclusions_match_disabled_skills_and_only_exclude_selectors() -> Result<()> {
    let rig = Rig::new()?;
    rig.skill(None, "fixture-a", true, &json!({}))?;
    rig.skill(
        Some(PROJECT),
        "fixture-a",
        false,
        &json!({"gobby": {"category": "hidden"}}),
    )?;
    for name in ["fixture-b", "fixture-c"] {
        rig.skill(None, name, true, &json!({}))?;
    }
    rig.sql("UPDATE skills SET source_type = NULL WHERE name = 'fixture-c'")?;
    let mut body = excluding("fixture-agent", &["category:hidden", "source:"]);
    body["workflows"]["skill_selectors"]["include"] = json!(["fixture-b"]);
    rig.definition(None, "fixture-agent", &body)?;
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;

    assert_eq!(
        rig.excluded(Some(PROJECT))?,
        names(&["fixture-a", "fixture-c"])
    );
    Ok(())
}

#[test]
fn sessions_without_a_usable_agent_exclude_nothing() -> Result<()> {
    let rig = Rig::new()?;
    rig.skill(None, "fixture-a", true, &json!({}))?;
    rig.definition(
        None,
        "fixture-agent",
        &excluding("fixture-agent", &["fixture-a"]),
    )?;
    let mut invalid = excluding("fixture-invalid", &["fixture-a"]);
    invalid["prompts"] = json!(7);
    rig.definition(None, "fixture-invalid", &invalid)?;

    for variables in [
        json!({}),
        json!({"_agent_type": ""}),
        json!({"_agent_type": "none"}),
        json!({"_agent_type": 7}),
        json!({"_persona_name": 7, "_agent_type": "fixture-agent"}),
        json!({"_persona_name": "none", "_agent_type": "fixture-agent"}),
        json!({"_agent_type": "fixture-missing"}),
        json!({"_agent_type": "fixture-invalid"}),
    ] {
        rig.variables(SESSION, &variables)?;
        assert_eq!(rig.excluded(Some(PROJECT))?, names(&[]), "{variables}");
    }
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;
    assert_eq!(
        rig.excluded(Some(PROJECT))?,
        names(&["fixture-a"]),
        "the same session with a usable agent"
    );
    Ok(())
}

#[test]
fn storage_and_definition_failures_are_errors() -> Result<()> {
    let rig = Rig::new()?;
    rig.skill(None, "fixture-a", true, &json!({}))?;
    rig.definition(
        None,
        "fixture-agent",
        &excluding("fixture-agent", &["fixture-a"]),
    )?;
    let mut retired = excluding("fixture-retired", &["fixture-a"]);
    retired["terminal_backend"] = json!("fixture");
    rig.definition(None, "fixture-retired", &retired)?;
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;

    for table in ["skills", "session_variables", "agent_definitions"] {
        rig.sql(&format!("ALTER TABLE {table} RENAME TO fixture_moved"))?;
        if table == "skills" {
            for require_complete in [true, false] {
                let installed = rig
                    .runtime
                    .block_on(rig.source.installed(None, require_complete));
                assert!(
                    matches!(installed, Err(SkillInterceptionError::Unreadable(_))),
                    "installed, require_complete {require_complete}"
                );
            }
        }
        let excluded = rig.excluded(Some(PROJECT))?;
        assert!(
            matches!(excluded, Err(HandlerError::Handler { .. })),
            "{table}: {excluded:?}"
        );
        rig.sql(&format!("ALTER TABLE fixture_moved RENAME TO {table}"))?;
    }
    assert_eq!(rig.excluded(Some(PROJECT))?, names(&["fixture-a"]));

    rig.variables(SESSION, &json!({"_agent_type": "fixture-retired"}))?;
    let excluded = rig.excluded(Some(PROJECT))?;
    assert!(
        matches!(excluded, Err(HandlerError::Handler { .. })),
        "retired field: {excluded:?}"
    );
    Ok(())
}

#[test]
fn malformed_skill_metadata_is_an_error_for_exclusions() -> Result<()> {
    let rig = Rig::new()?;
    rig.skill(None, "fixture-a", true, &json!({}))?;
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;

    for (selector, valid, malformed) in [
        (
            "category:hidden",
            json!({"gobby": {"category": "hidden"}}),
            json!({"gobby": "hidden"}),
        ),
        (
            "category:hidden",
            json!({"gobby": {"category": "hidden"}}),
            json!({"gobby": {"category": 7}}),
        ),
        (
            "tag:hidden",
            json!({"gobby": {"tags": ["hidden"]}}),
            json!({"gobby": {"tags": [7]}}),
        ),
    ] {
        rig.sql("DELETE FROM skills WHERE name = 'fixture-b'; DELETE FROM agent_definitions WHERE name = 'fixture-agent'",
        )?;
        rig.definition(
            None,
            "fixture-agent",
            &excluding("fixture-agent", &[selector]),
        )?;
        rig.skill(None, "fixture-b", true, &valid)?;
        assert_eq!(
            rig.excluded(Some(PROJECT))?,
            names(&["fixture-b"]),
            "{selector} {valid}"
        );

        rig.sql("DELETE FROM skills WHERE name = 'fixture-b'")?;
        rig.skill(None, "fixture-b", true, &malformed)?;
        let excluded = rig.excluded(Some(PROJECT))?;
        assert!(
            matches!(excluded, Err(HandlerError::Handler { .. })),
            "{selector} {malformed}: {excluded:?}"
        );
        let listed = rig.runtime.block_on(
            rig.source
                .excluded_names(Some(uuid(PROJECT)?), uuid(SESSION)?),
        );
        assert!(listed.is_err(), "{selector} {malformed}: {listed:?}");
    }
    Ok(())
}

#[test]
fn list_skills_exclusions_match_the_hook_answer() -> Result<()> {
    let rig = Rig::new()?;
    for name in ["fixture-a", "fixture-b"] {
        rig.skill(None, name, true, &json!({}))?;
    }
    rig.definition(
        None,
        "fixture-agent",
        &excluding("fixture-agent", &["fixture-a"]),
    )?;
    rig.variables(SESSION, &json!({"_agent_type": "fixture-agent"}))?;

    let excluded = rig
        .runtime
        .block_on(
            rig.source
                .excluded_names(Some(uuid(PROJECT)?), uuid(SESSION)?),
        )
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(excluded, BTreeSet::from(["fixture-a".to_owned()]));
    assert_eq!(
        rig.excluded(Some(PROJECT))?,
        Ok(excluded.into_iter().collect())
    );
    Ok(())
}
