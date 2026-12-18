//! Prompt-surface help and skill interception on an isolated migrated hub. Expected text
//! comes from Python's `_generate_help_content` and `_skill_not_found_context` on the same
//! synthetic inputs.

use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::hook_agent_prompts::{
    HELP_CONTENT_PROMPT, HubAgentPrompts, SKILL_NOT_FOUND_PROMPT,
};
use gobby_ingress::seams::HandlerError;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use crate::hook_execution::{EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

const OTHER_SESSION: &str = "22222222-3333-4444-8555-666666666666";

const CATALOG: &str = r#"{"version": 1, "capabilities": [{"name": "fixture-index", "description": "Index rows. Second sentence.", "when": "When indexing", "overview": "references/fixture/overview.md", "topics": []}]}"#;

const HELP_SLASH: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `/gobby fixture-alpha` — Alpha skill.\n",
    "- `/gobby fixture-beta` — Beta skill.\n",
    "- `/gobby fixture-gamma` — Gamma skill.\n\n",
    "Use `/gobby <capability> references` for topics.",
);

const HELP_DOLLAR: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `$gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `$gobby fixture-alpha` — Alpha skill.\n",
    "- `$gobby fixture-beta` — Beta skill.\n",
    "- `$gobby fixture-gamma` — Gamma skill.\n\n",
    "Use `$gobby <capability> references` for topics.",
);

const HELP_EXCLUDED: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `/gobby fixture-beta` — Beta skill.\n",
    "- `/gobby fixture-gamma` — Gamma skill.\n\n",
    "Use `/gobby <capability> references` for topics.",
);

const OVERFLOW_SLASH: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "Gobby help exceeds the display limit. Use `/gobby skills` to browse skills.",
);

const UNAVAILABLE: &str =
    "Display this help immediately and finish. Make zero tool calls.\n\nGobby help is unavailable.";

const HELP_TEMPLATE: &str =
    "Fixture help {{ command_prefix }}\n{{ capabilities_list }}\n--\n{{ skills_list }}";

const HELP_TEMPLATE_DOLLAR: &str = concat!(
    "Fixture help $gobby\n- `$gobby fixture-index` — Index rows.\n--\n",
    "- `$gobby fixture-alpha` — Alpha skill.\n",
    "- `$gobby fixture-beta` — Beta skill.\n",
    "- `$gobby fixture-gamma` — Gamma skill.",
);

const NOT_FOUND_TEMPLATE: &str = "Fixture missing {{ skill_name }} via {{ command_prefix }}:{% for match in close_matches %} {{ match }}{% endfor %}";

const CLOSE_ALL: &str = concat!(
    "Skill 'fixture' not found.\n\nDid you mean:\n",
    "  - `/gobby fixture-alpha`\n",
    "  - `/gobby fixture-beta`\n",
    "  - `/gobby fixture-gamma`\n\n",
    "Run `/gobby` or `/gobby help` to see all available skills.",
);

const CLOSE_EXCLUDED: &str = concat!(
    "Skill 'fixture' not found.\n\nDid you mean:\n",
    "  - `/gobby fixture-beta`\n",
    "  - `/gobby fixture-gamma`\n\n",
    "Run `/gobby` or `/gobby help` to see all available skills.",
);

const LONG: &str = concat!(
    "Fixture long description word word word word word word word word word word word word ",
    "word word word word word word word word word word word word word word word word word ",
    "word end",
);

const LONG_120: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `/gobby fixture-long` — Fixture long description word word word word word word word ",
    "word word word word word word word word word word word word…\n\n",
    "Use `/gobby <capability> references` for topics.",
);

const LONG_60: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `/gobby fixture-long` — Fixture long description word word word word word word word…\n\n",
    "Use `/gobby <capability> references` for topics.",
);

const LONG_0: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index`\n\n",
    "Installed skills:\n\n- `/gobby fixture-long`\n\n",
    "Use `/gobby <capability> references` for topics.",
);

const WIDE_60: &str = concat!(
    "Display this help immediately and finish. Make zero tool calls.\n\n",
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n",
    "Installed skills:\n\n",
    "- `/gobby fixture-long` — Fixture long description word word word word word word word…\n",
    "- `/gobby fixture-wide` — 界 界 界 界 界 界 界 界 界 界 界 界 界 界 界 ",
    "界 界 界 界 界 界 界 界 界 界 界 界 界 界 界…\n\n",
    "Use `/gobby <capability> references` for topics.",
);

struct Rig {
    hub: Hub,
    prompts: HubAgentPrompts,
    runtime: Runtime,
}

impl Rig {
    fn new() -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
        hub.session(OTHER_SESSION, "fixture-external-2", HUB, "grok", PROJECT)?;
        Ok(Self {
            prompts: HubAgentPrompts::new(Arc::clone(&hub.pool), Some(CATALOG.to_owned())),
            hub,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
    }

    /// Two global skills, one project skill and one internal project skill.
    fn with_skills() -> Result<Self> {
        let rig = Self::new()?;
        rig.skill(None, "fixture-alpha", "Alpha skill.", &json!({}))?;
        rig.skill(None, "fixture-beta", "Beta skill.", &json!({}))?;
        rig.skill(Some(PROJECT), "fixture-gamma", "Gamma skill.", &json!({}))?;
        rig.skill(
            Some(PROJECT),
            "fixture-internal",
            "Internal skill.",
            &json!({"gobby": {"internal": true}}),
        )?;
        Ok(rig)
    }

    fn sql(&self, statement: &str) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.batch_execute(statement)?;
        Ok(())
    }

    fn skill(
        &self,
        project: Option<&str>,
        name: &str,
        description: &str,
        metadata: &Value,
    ) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO skills
                 (id, project_id, name, description, content, source_type, enabled, metadata)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, 'fixture body', 'local', TRUE,
                     $4::text::jsonb)",
            &[&project, &name, &description, &metadata.to_string()],
        )?;
        Ok(())
    }

    fn prompt(&self, project: Option<&str>, name: &str, content: &str) -> Result<()> {
        let scope = if project.is_some() {
            "project"
        } else {
            "global"
        };
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO prompts (id, name, content, scope, project_id, enabled)
             VALUES (gen_random_uuid(), $1, $2, $3, $4::text::uuid, TRUE)",
            &[&name, &content, &scope, &project],
        )?;
        Ok(())
    }

    fn ceiling(&self, value: &str) -> Result<()> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "INSERT INTO config_store (key, value)
             VALUES ('skills.bundled_max_content_size', $1)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&value],
        )?;
        Ok(())
    }

    /// The session excludes `fixture-alpha` through its agent.
    fn exclude_alpha(&self) -> Result<()> {
        let body = json!({"name": "fixture-agent", "prompts": {"agent": "Fixture prompt."},
            "workflows": {"rule_selectors": {},
                "skill_selectors": {"exclude": ["fixture-alpha"]}}});
        let mut client = connect_readwrite_without_grant(self.hub.database.url())?;
        client.execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json)
             VALUES (gen_random_uuid(), NULL, 'fixture-agent', $1::text::jsonb)",
            &[&body.to_string()],
        )?;
        client.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, '{\"_agent_type\": \"fixture-agent\"}'::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&SESSION],
        )?;
        Ok(())
    }

    fn help(
        &self,
        project: &str,
        session: Option<&str>,
        prefix: &str,
    ) -> Result<Result<String, HandlerError>> {
        let session = session.map(uuid).transpose()?;
        Ok(self.runtime.block_on(
            self.prompts
                .help_text(Some(uuid(project)?), session, prefix),
        ))
    }

    fn intercept(
        &self,
        project: &str,
        session: Option<&str>,
        prompt: &str,
    ) -> Result<Result<Option<String>, HandlerError>> {
        let session = session.map(uuid).transpose()?;
        Ok(self.runtime.block_on(
            self.prompts
                .intercept(Some(uuid(project)?), session, prompt),
        ))
    }
}

fn shown(text: &str) -> Result<Option<String>, HandlerError> {
    Ok(Some(text.to_owned()))
}

fn load(name: &str) -> Result<Option<String>, HandlerError> {
    shown(&format!(
        "Load and fully read the skill in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {{\"name\":\"{name}\"}}). Then continue."
    ))
}

#[test]
fn help_renders_the_stored_template_and_falls_back_without_one() -> Result<()> {
    let rig = Rig::with_skills()?;
    assert_eq!(
        rig.help(PROJECT, None, "/gobby")?,
        Ok(HELP_SLASH.to_owned())
    );

    rig.prompt(None, HELP_CONTENT_PROMPT, HELP_TEMPLATE)?;
    rig.prompt(
        Some(NODE_PROJECT),
        HELP_CONTENT_PROMPT,
        "Fixture other project help",
    )?;
    assert_eq!(
        rig.help(PROJECT, None, "$gobby")?,
        Ok(HELP_TEMPLATE_DOLLAR.to_owned())
    );

    // The admitted project's own row wins over the global one.
    rig.prompt(
        Some(PROJECT),
        HELP_CONTENT_PROMPT,
        "Fixture project help {{ command_prefix }}",
    )?;
    assert_eq!(
        rig.help(PROJECT, None, "$gobby")?,
        Ok("Fixture project help $gobby".to_owned())
    );

    rig.sql("UPDATE prompts SET enabled = FALSE")?;
    assert_eq!(
        rig.help(PROJECT, None, "$gobby")?,
        Ok(HELP_DOLLAR.to_owned())
    );

    rig.sql(
        "UPDATE prompts SET content = 'Fixture {{ broken', enabled = TRUE WHERE scope = 'global'",
    )?;
    assert_eq!(
        rig.help(PROJECT, None, "/gobby")?,
        Ok(HELP_SLASH.to_owned())
    );
    Ok(())
}

#[test]
fn help_steps_down_its_description_limits_to_the_final_text() -> Result<()> {
    let rig = Rig::new()?;
    rig.skill(None, "fixture-long", LONG, &json!({}))?;
    for (ceiling, expected) in [
        ("350", LONG_120),
        ("349", LONG_60),
        ("289", LONG_0),
        ("206", OVERFLOW_SLASH),
    ] {
        rig.ceiling(ceiling)?;
        assert_eq!(
            rig.help(PROJECT, None, "/gobby")?,
            Ok(expected.to_owned()),
            "ceiling {ceiling}"
        );
    }

    // 491 characters but 621 bytes at the 120 limit: the byte count decides.
    rig.skill(
        Some(NODE_PROJECT),
        "fixture-wide",
        &"界 ".repeat(70),
        &json!({}),
    )?;
    rig.ceiling("491")?;
    assert_eq!(
        rig.help(NODE_PROJECT, None, "/gobby")?,
        Ok(WIDE_60.to_owned())
    );
    Ok(())
}

#[test]
fn an_unusable_ceiling_means_the_default() -> Result<()> {
    let rig = Rig::with_skills()?;
    rig.ceiling("5")?;
    assert_eq!(
        rig.help(PROJECT, None, "/gobby")?,
        Ok(OVERFLOW_SLASH.to_owned())
    );
    for value in ["true", "\"5\"", "0", "-5", "2.5", "null"] {
        rig.ceiling(value)?;
        assert_eq!(
            rig.help(PROJECT, None, "/gobby")?,
            Ok(HELP_SLASH.to_owned()),
            "{value}"
        );
    }
    Ok(())
}

#[test]
fn help_hides_only_this_sessions_exclusions() -> Result<()> {
    let rig = Rig::with_skills()?;
    rig.exclude_alpha()?;

    assert_eq!(
        rig.help(PROJECT, Some(SESSION), "/gobby")?,
        Ok(HELP_EXCLUDED.to_owned())
    );
    for session in [Some(OTHER_SESSION), None] {
        assert_eq!(
            rig.help(PROJECT, session, "/gobby")?,
            Ok(HELP_SLASH.to_owned()),
            "{session:?}"
        );
    }
    assert_eq!(
        rig.intercept(PROJECT, Some(SESSION), "/gobby fixture")?,
        shown(&format!("{CLOSE_EXCLUDED}\n\n{HELP_EXCLUDED}"))
    );
    assert_eq!(
        rig.intercept(PROJECT, Some(OTHER_SESSION), "/gobby fixture")?,
        shown(&format!("{CLOSE_ALL}\n\n{HELP_SLASH}"))
    );
    // Exclusions hide menu entries only; the name still resolves, as in Python.
    assert_eq!(
        rig.intercept(PROJECT, Some(SESSION), "/gobby fixture-alpha")?,
        load("fixture-alpha")
    );
    Ok(())
}

#[test]
fn other_projects_skills_never_appear() -> Result<()> {
    let rig = Rig::with_skills()?;
    rig.skill(
        Some(NODE_PROJECT),
        "fixture-other",
        "Other skill.",
        &json!({}),
    )?;

    assert_eq!(
        rig.help(PROJECT, None, "/gobby")?,
        Ok(HELP_SLASH.to_owned())
    );
    assert_eq!(
        rig.intercept(PROJECT, None, "/gobby other")?,
        shown(&format!(
            "Skill 'other' not found.\n\n\
             Run `/gobby` or `/gobby help` to see all available skills.\n\n{HELP_SLASH}"
        ))
    );
    assert_eq!(
        rig.intercept(PROJECT, None, "/gobby fixture-other")?,
        shown(&format!(
            "Skill 'fixture-other' not found.\n\n\
             Run `/gobby` or `/gobby help` to see all available skills.\n\n{HELP_SLASH}"
        ))
    );
    assert_eq!(
        rig.intercept(NODE_PROJECT, None, "/gobby fixture-other")?,
        load("fixture-other")
    );
    Ok(())
}

#[test]
fn unknown_names_render_the_template_then_help() -> Result<()> {
    let rig = Rig::with_skills()?;
    rig.prompt(None, SKILL_NOT_FOUND_PROMPT, NOT_FOUND_TEMPLATE)?;
    for (prefix, help) in [("/gobby", HELP_SLASH), ("$gobby", HELP_DOLLAR)] {
        assert_eq!(
            rig.intercept(PROJECT, None, &format!("{prefix} fixture"))?,
            shown(&format!(
                "Fixture missing fixture via {prefix}: fixture-alpha fixture-beta fixture-gamma\
                 \n\n{help}"
            )),
            "{prefix}"
        );
    }
    Ok(())
}

#[test]
fn storage_failures_follow_the_caller() -> Result<()> {
    let rig = Rig::with_skills()?;
    rig.exclude_alpha()?;
    for table in [
        "config_store",
        "skills",
        "prompts",
        "session_variables",
        "agent_definitions",
    ] {
        rig.sql(&format!("ALTER TABLE {table} RENAME TO fixture_moved"))?;
        let help = rig.help(PROJECT, Some(SESSION), "/gobby")?;
        assert!(help.is_err(), "{table}: help {help:?}");
        assert_eq!(
            rig.intercept(PROJECT, Some(SESSION), "/gobby help")?,
            shown(UNAVAILABLE),
            "{table}: help request"
        );

        let unknown = rig.intercept(PROJECT, Some(SESSION), "/gobby fixture")?;
        if table == "config_store" {
            // Python swallows a failed help read after the not-found text.
            assert_eq!(
                unknown,
                shown(&format!("{CLOSE_EXCLUDED}\n\n{UNAVAILABLE}")),
                "{table}: unknown"
            );
        } else {
            assert!(unknown.is_err(), "{table}: unknown {unknown:?}");
        }

        let lookup = rig.intercept(PROJECT, Some(SESSION), "/gobby fixture-beta")?;
        if table == "skills" {
            assert!(lookup.is_err(), "{table}: lookup {lookup:?}");
        } else {
            assert_eq!(lookup, load("fixture-beta"), "{table}: lookup");
        }
        rig.sql(&format!("ALTER TABLE fixture_moved RENAME TO {table}"))?;
    }
    assert_eq!(
        rig.help(PROJECT, Some(SESSION), "/gobby")?,
        Ok(HELP_EXCLUDED.to_owned())
    );
    Ok(())
}
