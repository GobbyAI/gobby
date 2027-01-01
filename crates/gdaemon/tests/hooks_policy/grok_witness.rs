use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use gobby_sessions::register::{Registration, register_local_session_in};
use gobby_workflows::definitions::{RuleDefinitionSource, RuleRepository, RuleTriggerEvent};
use serde_json::{Value, json};

use super::{EXTERNAL, HUB, Hub, PROJECT, context, run, seams, uuid};
use crate::hook_execution::Delivery;

const RULE: &str = "fixture-grok-witness-rewrite";
const REQUESTED: &str = "/bin/echo fixture-request";
const APPROVED: &str = "/bin/echo fixture-approved";

#[test]
fn grok_witness_rewrite_depends_on_rule_selection() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let project = uuid(PROJECT)?;
    let machine = uuid(HUB)?;
    let rule = json!({
        "event": "before_tool",
        "tools": ["Bash"],
        "when": format!("event.project_id == \"{PROJECT}\" and tool_input.get(\"command\") == \"{REQUESTED}\""),
        "effects": [
            {"type": "rewrite_input", "when": "source == \"agy\"", "auto_approve": true,
             "input_updates": {"command": APPROVED}},
            {"type": "rewrite_input", "when": "source != \"agy\"", "auto_approve": false,
             "input_updates": {"command": APPROVED}},
        ],
    });
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO rule_definitions
         (id, name, enabled, enabled_pinned, priority, definition_json, source, tags, created_at, updated_at)
         VALUES (gen_random_uuid(), $1, true, false, 100, $2::text::jsonb, 'custom',
             '[\"user\"]'::jsonb, clock_timestamp(), clock_timestamp())",
        &[&RULE, &rule.to_string()],
    )?;
    let rules = RuleRepository::new(Arc::clone(&hub.pool));
    let rows = runtime.block_on(rules.load(&[RuleTriggerEvent::BeforeTool], Some(project)))?;
    ensure!(
        rows.iter().any(|row| row.name == RULE
            && row.project_id.is_none()
            && row.tags == ["user"]
            && row.source == "custom"
            && row.priority == 100
            && row.definition.as_ref() == Some(&rule)),
        "the production reader must load the exact redacted fixture row"
    );

    for (name, external, selectors, expected) in [
        (
            "fixture-restricted",
            EXTERNAL.to_owned(),
            vec!["tag:default".to_owned()],
            None,
        ),
        (
            "fixture-included",
            format!("{EXTERNAL}-included"),
            vec!["tag:default".to_owned(), format!("name:{RULE}")],
            Some(APPROVED),
        ),
    ] {
        let registration = Registration {
            external_id: &external,
            source: "grok",
            machine_id: machine,
            project_id: project,
            transcript_path: None,
            git_branch: None,
            parent_session_id: None,
            agent_run_id: None,
            agent_depth: 0,
            sandbox_enabled: None,
            sandbox_policy_hash: None,
        };
        let session = runtime
            .block_on(hub.pool.transaction(None, async |tx| -> Result<_> {
                Ok(register_local_session_in(tx, &registration).await?)
            }))?
            .context("register the Grok fixture session")?;
        let definition = json!({"name": name, "prompts": {"agent": "fixture seat"},
            "workflows": {"rule_selectors": {"include": selectors}}});
        admin.execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, true)",
            &[&project, &name, &definition.to_string()],
        )?;
        admin.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1, jsonb_build_object('_agent_type', $2::text,
                     '_agent_blocked_tools', '[]'::jsonb,
                     '_agent_blocked_mcp_tools', '[]'::jsonb))",
            &[&session.id, &name],
        )?;
        let passes = rule_pass(Arc::clone(&hub.pool), machine, seams(&hub));
        let port = adapter_execution(context(
            &hub,
            &Arc::default(),
            &Arc::default(),
            passes.hook,
        )?);
        let payload = json!({
            "session_id": external,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "pre_tool_use",
            "tool_name": "run_terminal_command",
            "tool_input": {"command": REQUESTED, "description": "fixture shell action"},
        });
        let delivery = Delivery::claude("pre_tool_use", EpochScope::Local, payload)
            .source("grok")
            .header(&session.id.to_string())
            .envelope(&format!("fixture-grok-witness-{name}"));
        let outcome =
            run(&port, &delivery)?.map_err(|_| anyhow!("Grok fixture delivery failed"))?;
        assert!(
            outcome.evaluated,
            "the {name} fixture runs the native rule pass"
        );
        let reply = Value::Object(outcome.response);
        assert_eq!(
            reply
                .pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(Value::as_str),
            expected,
            "only the seat whose selector includes the identical fixture rule receives a rewrite"
        );
    }
    Ok(())
}
