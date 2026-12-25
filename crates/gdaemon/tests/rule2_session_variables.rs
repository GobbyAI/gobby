//! Session-variable contracts for the direct MCP tools and the stdio relay.

#![cfg(unix)]

use anyhow::{Context, Result, bail, ensure};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext};
use serde_json::{Value, json};
use std::time::Duration;

use super::rule2_support::Fixture;
use crate::common::gw2_harness::{GatewayHarness, HarnessOptions};

const SERVER: &str = "gobby";
const GET: &str = "get_variable";
const SET: &str = "set_variable";
const USER: &str = "2a400000-0000-4000-8000-000000000120";
const MACHINE: &str = "2a400000-0000-4000-8000-000000000121";
const PROJECT: &str = "2a400000-0000-4000-8000-000000000122";
const PRIMARY: &str = "2a400000-0000-4000-8000-000000000123";
const OTHER: &str = "2a400000-0000-4000-8000-000000000124";
const FOREIGN_PROJECT: &str = "2a400000-0000-4000-8000-000000000125";
const FOREIGN: &str = "2a400000-0000-4000-8000-000000000126";
const RUN: &str = "2a400000-0000-4000-8000-000000000127";
const STALE_RUN: &str = "2a400000-0000-4000-8000-000000000128";
const TASK: &str = "2a400000-0000-4000-8000-000000000129";
const WRITER: &str = "synthetic-successor-writer";

// (run status, reciprocal session row, verified token run, verified token project)
const SUCCESSOR_CASES: [(&str, bool, Option<&str>, &str, bool); 7] = [
    ("pending", true, Some(RUN), PROJECT, true),
    ("running", true, Some(RUN), PROJECT, true),
    ("running", true, None, PROJECT, false),
    ("running", true, Some(STALE_RUN), PROJECT, false),
    ("success", true, Some(RUN), PROJECT, false),
    ("running", false, Some(RUN), PROJECT, false),
    ("running", true, Some(RUN), FOREIGN_PROJECT, false),
];

fn bound_session(id: &str) -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::Session {
            session_id: id.to_owned(),
            user_id: Some(USER.to_owned()),
            project_id: PROJECT.to_owned(),
        }),
        project_id: Some(PROJECT.to_owned()),
        ..ToolContext::default()
    }
}

async fn seed(fixture: &Fixture) -> Result<Value> {
    let mut client = fixture.pool.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1::text::uuid, 'rule2-variables@example.invalid', 'Variable fixture', 'unused')",
            &[&USER],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&MACHINE, &USER],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO projects (id, name) VALUES
                ($1::text::uuid, 'synthetic-variable-project'),
                ($2::text::uuid, 'synthetic-variable-foreign')",
            &[&PROJECT, &FOREIGN_PROJECT],
        )
        .await?;
    for (id, project, sequence, external) in [
        (PRIMARY, PROJECT, 124, "synthetic-variable-primary"),
        (OTHER, PROJECT, 125, "synthetic-variable-other"),
        (FOREIGN, FOREIGN_PROJECT, 124, "synthetic-variable-foreign"),
    ] {
        transaction
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, source, status, seq_num)
                 VALUES ($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, 'codex', 'active', $5)",
                &[&id, &external, &MACHINE, &project, &sequence],
            )
            .await?;
    }
    let session_variables = json!({
        "_agent_type": "default",
        "primary": "session",
        "nested": {"name": "nested", "nullable": null},
        "nested.name": "exact",
        "nullable": null,
    });
    transaction
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::jsonb)",
            &[&PRIMARY, &session_variables],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO agent_step_instances
              (id, session_id, agent_name, current_step, variables, snapshot_json)
             VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-variable-agent', 'entry',
                 '{\"primary\":\"step\"}'::jsonb, '{\"steps\":[{\"name\":\"entry\"}]}'::jsonb)",
            &[&PRIMARY],
        )
        .await?;
    transaction.commit().await?;
    Ok(session_variables)
}

async fn stored(fixture: &Fixture, id: &str) -> Result<Value> {
    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT jsonb_build_object(
              'session', (SELECT variables FROM session_variables WHERE session_id = $1::text::uuid),
              'step', (SELECT variables FROM agent_step_instances WHERE session_id = $1::text::uuid)
             )",
            &[&id],
        )
        .await?;
    Ok(row.get(0))
}

async fn seed_run(fixture: &Fixture) -> Result<()> {
    let client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                 provider, prompt, status, started_at)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid,
                 'codex', 'Synthetic clear successor', 'running', now())",
            &[&RUN, &MACHINE, &OTHER, &PRIMARY],
        )
        .await?;
    Ok(())
}

async fn allow_successor_writes(fixture: &Fixture) -> Result<()> {
    let client = fixture.pool.get().await?;
    let body = json!({
        "name": WRITER,
        "capabilities": ["write_session_variables"],
        "prompts": {"agent": "Synthetic variable writer."},
        "workflows": {"rule_selectors": {"include": []}}
    });
    client.execute(
        "INSERT INTO agent_definitions (id, name, project_id, enabled, source, tags, definition_json)
         VALUES (gen_random_uuid(), $1, $2::text::uuid, true, 'installed', '[]'::jsonb, $3)",
        &[&WRITER, &PROJECT, &body],
    ).await?;
    let role = json!({"_agent_type": WRITER});
    for id in [PRIMARY, OTHER] {
        client.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = session_variables.variables || EXCLUDED.variables",
            &[&id, &role],
        ).await?;
    }
    Ok(())
}

async fn set_run_state(fixture: &Fixture, status: &str, reciprocal: bool) -> Result<()> {
    let mut client = fixture.pool.get().await?;
    let update = client.transaction().await?;
    update
        .execute(
            "UPDATE agent_runs SET status = $2 WHERE id = $1::text::uuid",
            &[&RUN, &status],
        )
        .await?;
    let run = reciprocal.then_some(RUN);
    update
        .execute(
            "UPDATE sessions SET agent_run_id = $2::text::uuid WHERE id = $1::text::uuid",
            &[&PRIMARY, &run],
        )
        .await?;
    update.commit().await?;
    Ok(())
}

#[tokio::test]
async fn variable_tools_preserve_scope_presence_and_coercion() -> Result<()> {
    let fixture = Fixture::open().await?;
    let original = seed(&fixture).await?;
    let before = stored(&fixture, PRIMARY).await?;
    for (scope, name, exists, value) in [
        ("session", "nullable", true, Value::Null),
        ("session", "absent", false, Value::Null),
        ("session", "nested.name", true, json!("exact")),
        ("session", "nested.nullable", true, Value::Null),
        ("step", "primary", true, json!("step")),
    ] {
        let answer = fixture
            .registry
            .call(
                SERVER,
                GET,
                bound_session(PRIMARY),
                json!({"session_id": "#124", "scope": scope, "name": name}),
            )
            .await;
        assert!(answer.is_ok(), "direct get {scope}/{name}: {answer:?}");
        let answer = answer?;
        assert_eq!(
            answer,
            json!({"success": true, "session_id": PRIMARY, "scope": scope,
                   "variable": name, "exists": exists, "value": value})
        );
    }
    for (brief, expected) in [
        (
            true,
            json!({"names": ["_agent_type", "nested", "nested.name", "nullable", "primary"]}),
        ),
        (false, json!({"variables": original})),
    ] {
        let answer = fixture
            .registry
            .call(
                SERVER,
                GET,
                bound_session(PRIMARY),
                json!({"session_id": PRIMARY, "brief": brief}),
            )
            .await?;
        let mut expected = expected;
        expected["success"] = json!(true);
        expected["session_id"] = json!(PRIMARY);
        expected["scope"] = json!("session");
        assert_eq!(answer, expected);
    }
    assert_eq!(stored(&fixture, PRIMARY).await?, before);
    let mut after = before;
    for (scope, name, input, output) in [
        ("session", "boolean", json!(" False "), json!(false)),
        ("session", "null", json!(" None "), Value::Null),
        ("session", "integer", json!(" +042 "), json!(42)),
        ("step", "decimal", json!(" 1.5e0 "), json!(1.5)),
        (
            "step",
            "structured",
            json!({"preserve": ["true", 2, null]}),
            json!({"preserve": ["true", 2, null]}),
        ),
    ] {
        let answer = fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({"session_id": PRIMARY, "scope": scope, "name": name, "value": input}),
            )
            .await?;
        assert_eq!(
            answer,
            json!({"success": true, "value": output, "scope": scope})
        );
        after[scope][name] = output;
        assert_eq!(stored(&fixture, PRIMARY).await?, after);
    }
    for (tool, read_only) in [(GET, true), (SET, false)] {
        let descriptor = fixture
            .registry
            .tool(SERVER, tool)
            .with_context(|| format!("native {tool} descriptor"))?;
        assert_eq!(
            normalized_variable_schema(descriptor.input_schema().clone()),
            expected_variable_schema(tool, true),
            "native {tool}"
        );
        assert_eq!(descriptor.read_only(), read_only, "{tool}");
    }
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    Ok(())
}

#[tokio::test]
async fn variable_tools_refuse_unverified_or_foreign_targets() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let primary = stored(&fixture, PRIMARY).await?;
    let other = stored(&fixture, OTHER).await?;
    let foreign = stored(&fixture, FOREIGN).await?;
    let unverified = ToolContext {
        session_id: Some(PRIMARY.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        ..ToolContext::default()
    };
    for tool in [GET, SET] {
        let value = if tool == SET {
            json!(true)
        } else {
            Value::Null
        };
        let mut args = json!({"session_id": OTHER, "name": "synthetic_flag"});
        if tool == SET {
            args["value"] = value;
        }
        let expected = format!(
            "session_id '{OTHER}' is not the authenticated caller's session. Pass your own session; call_tool takes a target session in arguments.session_id."
        );
        let wrong_target = fixture
            .registry
            .call(SERVER, tool, bound_session(PRIMARY), args.clone())
            .await?;
        assert_eq!(wrong_target, json!({"success": false, "error": expected}));

        args["session_id"] = json!(PRIMARY);
        let missing_caller = fixture
            .registry
            .call(SERVER, tool, unverified.clone(), args)
            .await?;
        assert_eq!(missing_caller["success"], false);
        assert!(missing_caller["error"].is_string());
        assert_eq!(stored(&fixture, PRIMARY).await?, primary);
        assert_eq!(stored(&fixture, OTHER).await?, other);
    }
    for reference in ["#999999", "2a400000"] {
        let refused = fixture
            .registry
            .call(
                SERVER,
                GET,
                bound_session(PRIMARY),
                json!({"session_id": reference}),
            )
            .await?;
        assert_eq!(
            refused,
            json!({
                "success": false,
                "error": format!("session_id '{reference}' not found. Use a session UUID, <project>#N, or local #N reference."),
            })
        );
    }

    for (target, scope, name, value, diagnostic) in [
        (
            PRIMARY,
            "session",
            "_agent_type",
            json!("other"),
            "reserved variable '_agent_type'",
        ),
        (
            PRIMARY,
            "session",
            "required_skills",
            json!([" "]),
            "requires a JSON array of non-empty skill names",
        ),
        (
            OTHER,
            "session",
            "session_task",
            json!("#27"),
            "not the authenticated caller's session",
        ),
        (
            OTHER,
            "step",
            "primary",
            json!("changed"),
            "not the authenticated caller's session",
        ),
    ] {
        let reply = fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({
                    "session_id": target, "scope": scope, "name": name, "value": value,
                }),
            )
            .await?;
        assert_eq!(reply["success"], false, "{name}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|error| error.contains(diagnostic)),
            "{name}: {reply}"
        );
        assert_eq!(stored(&fixture, PRIMARY).await?, primary);
        assert_eq!(stored(&fixture, OTHER).await?, other);
    }

    for caller in [
        ToolCaller::ApiKey {
            user_id: USER.into(),
        },
        ToolCaller::Browser {
            user_id: USER.into(),
        },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        },
    ] {
        let context = ToolContext {
            caller: Some(caller),
            project_id: Some(PROJECT.into()),
            ..ToolContext::default()
        };
        let result = fixture
            .registry
            .call(
                SERVER,
                GET,
                context.clone(),
                json!({
                    "session_id": FOREIGN, "name": "synthetic_missing",
                }),
            )
            .await?;
        assert_eq!(
            result,
            json!({"success": true, "session_id": FOREIGN, "scope": "session",
                                 "variable": "synthetic_missing", "exists": false, "value": null})
        );
        let missing_step = fixture
            .registry
            .call(
                SERVER,
                SET,
                context,
                json!({
                    "session_id": FOREIGN, "name": "synthetic_flag", "value": true, "scope": "step",
                }),
            )
            .await?;
        assert_eq!(
            missing_step,
            json!({"success": false, "error": "No agent-step instance found for session"})
        );
        assert_eq!(stored(&fixture, FOREIGN).await?, foreign);
    }
    seed_run(&fixture).await?;
    allow_successor_writes(&fixture).await?;
    let mut primary = stored(&fixture, PRIMARY).await?;
    let other = stored(&fixture, OTHER).await?;
    for (status, reciprocal, run, token_project, allowed) in SUCCESSOR_CASES {
        set_run_state(&fixture, status, reciprocal).await?;
        let context = ToolContext {
            caller: Some(ToolCaller::Agent {
                session_id: OTHER.into(),
                user_id: Some(USER.into()),
                project_id: token_project.into(),
                agent_run_id: run.map(str::to_owned),
            }),
            project_id: Some(PROJECT.into()),
            ..ToolContext::default()
        };
        let get = fixture
            .registry
            .call(
                SERVER,
                GET,
                context.clone(),
                json!({
                    "session_id": PRIMARY, "name": "primary",
                }),
            )
            .await?;
        assert_eq!(
            get["success"], allowed,
            "{status} {reciprocal} {run:?} {token_project}: {get}"
        );
        if allowed {
            assert_eq!(
                get,
                json!({"success": true, "session_id": PRIMARY, "scope": "session",
                                  "variable": "primary", "exists": true, "value": "session"})
            );
            let value = json!(status);
            let set = fixture
                .registry
                .call(
                    SERVER,
                    SET,
                    context,
                    json!({
                        "session_id": PRIMARY, "name": "successor_probe", "value": value,
                    }),
                )
                .await?;
            assert_eq!(
                set,
                json!({"success": true, "value": value, "scope": "session"})
            );
            primary["session"]["successor_probe"] = value;
        } else {
            let set = fixture
                .registry
                .call(
                    SERVER,
                    SET,
                    context,
                    json!({
                        "session_id": PRIMARY, "name": "primary", "value": "changed",
                    }),
                )
                .await?;
            for refusal in [get, set] {
                assert_eq!(
                    refusal,
                    json!({
                        "success": false,
                        "error": format!("session_id '{PRIMARY}' is not the authenticated caller's session. Pass your own session; call_tool takes a target session in arguments.session_id."),
                    })
                );
            }
        }
        assert_eq!(stored(&fixture, PRIMARY).await?, primary);
        assert_eq!(stored(&fixture, OTHER).await?, other);
    }
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    Ok(())
}

#[tokio::test]
async fn own_session_task_write_matches_python_resolution() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, seq_num, title)
         VALUES ($1::text::uuid, $2::text::uuid, 27, 'Synthetic variable reference')",
            &[&TASK, &PROJECT],
        )
        .await?;

    let script = r#"
import json
import os
import sys

from gobby.mcp_proxy.tools.workflows._variables import set_variable
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context

session_id, reference = sys.argv[1:]
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
token = set_session_context(SessionContext(session_id=session_id))
try:
    print(json.dumps(set_variable(SessionManager(db), db, "session_task", reference, session_id)))
finally:
    reset_session_context(token)
    db.close()
"#;
    let foreign_before = stored(&fixture, FOREIGN).await?;
    let mut results = Vec::new();
    let mut expected_row = stored(&fixture, PRIMARY).await?;
    for (reference, expected) in [("#27", TASK), ("#999999", "#999999")] {
        let oracle = run_python(&fixture, script, &[PRIMARY, reference]).await?;
        assert_eq!(
            oracle,
            json!({"success": true, "scope": "session", "value": expected})
        );
        expected_row["session"]["session_task"] = json!(expected);
        assert_eq!(stored(&fixture, PRIMARY).await?, expected_row);
        results.push((reference, oracle));
    }
    for (reference, oracle) in results {
        let mut expected = stored(&fixture, PRIMARY).await?;
        expected["session"]["session_task"] = oracle["value"].clone();
        let actual = fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({
                    "session_id": PRIMARY, "name": "session_task", "value": reference,
                }),
            )
            .await
            .context("native own-session task reference")?;
        assert_eq!(actual, oracle);
        assert_eq!(stored(&fixture, PRIMARY).await?, expected);
        assert_eq!(stored(&fixture, FOREIGN).await?, foreign_before);
    }
    Ok(())
}

#[tokio::test]
async fn variable_shortcuts_refuse_confined_browser_at_all_four_ingresses() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let primary = stored(&fixture, PRIMARY).await?;
    let other = stored(&fixture, OTHER).await?;
    let cookie = fixture.confined_cookie(PROJECT);
    let mut revisions = fixture.watch_revisions().await?;

    for (tool, verb, fields) in [
        (GET, "get", json!({"name": "primary", "brief": false})),
        (SET, "set", json!({"name": "primary", "value": "changed"})),
    ] {
        let mut arguments = fields.clone();
        arguments["session_id"] = json!(PRIMARY);
        let http = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": tool, "arguments": arguments}});
        let relay = format!("/api/sessions/{PRIMARY}/variables/{verb}");
        for (path, body) in [("/mcp", &http), (relay.as_str(), &fields)] {
            let (response, body_read) = fixture
                .observe_request_body(path, body, Some(&cookie))
                .await?;
            assert!(!body_read, "{tool} {path} began reading a confined request");
            assert_eq!(response.status, 403, "{tool} {path}: {}", response.body);
            assert_eq!(
                response.body,
                json!({"error": "Request rejected", "code": "browser_authority_refused"}),
                "{tool} {path}"
            );
        }
    }

    assert_eq!(stored(&fixture, PRIMARY).await?, primary);
    assert_eq!(stored(&fixture, OTHER).await?, other);
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());

    let http = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                     "params": {"name": GET, "arguments": {"session_id": PRIMARY, "name": "primary"}}});
    let relay = format!("/api/sessions/{PRIMARY}/variables/get");
    let fields = json!({"name": "primary"});
    for (path, body) in [("/mcp", &http), (relay.as_str(), &fields)] {
        let (response, body_read) = fixture.observe_request_body(path, body, None).await?;
        assert!(body_read, "authorized {path} control: {}", response.body);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn native_variable_shortcuts_apply_ingress_policy_once() -> Result<()> {
    // The daemon accepts native overrides only for registered tools. Until the
    // shortcuts are registered, send the same requests through the existing route.
    let fixture = Fixture::open().await?;
    let native_tools: Vec<String> = [GET, SET]
        .into_iter()
        .filter(|tool| fixture.registry.tool(SERVER, tool).is_some())
        .map(|tool| format!("{SERVER}:{tool}"))
        .collect();
    drop(fixture);

    tokio::task::spawn_blocking(move || {
        let native_tools: Vec<&str> = native_tools.iter().map(String::as_str).collect();
        check_variable_shortcut_policy(&native_tools, false);
        check_variable_shortcut_policy(&native_tools, true);
    })
    .await?;
    Ok(())
}

#[cfg(unix)]
fn check_variable_shortcut_policy(native_tools: &[&str], proxy_hooks: bool) {
    use crate::common::gw2_harness::POLICY_PROBE_BOOTSTRAP;
    use crate::mcp_gw2_agent::{events, mark};
    use crate::mcp_gw2_harness::create_rule;
    use crate::mcp_gw2_stdio::configure_proxy_hooks;

    const NAME: &str = "fixture_policy_variable";
    const HITS: &str = "fixture_native_variable_rule_hits";
    const REFUSAL: &str = "Fixture policy paused access to this variable";
    let harness = std::sync::Arc::new(GatewayHarness::start_with_native_tools(
        HarnessOptions {
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            configure: Some(Box::new(move |context| {
                if proxy_hooks {
                    configure_proxy_hooks(context.home)?;
                }
                Ok(())
            })),
            ..HarnessOptions::default()
        },
        native_tools,
    ));
    let binding = harness
        .gmcp_stdio()
        .bound_session_in("fixture-variable-policy");
    let target = binding.credential.session_id;
    let session = harness.mcp_session();
    let created = harness.mcp_tool(
        &session,
        SET,
        json!({"session_id": target, "name": NAME, "value": "original"}),
    );
    assert_eq!(created["structuredContent"]["success"], true, "{created}");
    assert_eq!(
        harness.stored_variable(&target, NAME),
        Some(json!("original"))
    );

    let mut effects = Vec::new();
    if !proxy_hooks {
        effects.push(json!({
            "type": "set_variable", "variable": HITS,
            "value": format!("variables.get('{HITS}', 0) + 1"),
        }));
    }
    effects.push(json!({"type": "block", "reason": REFUSAL}));
    for (tool, value_condition) in [
        (GET, "tool_input.get('value') is None"),
        (SET, "tool_input.get('value') == 'updated'"),
    ] {
        create_rule(
            &harness,
            &format!("fixture-variable-ingress-policy-{tool}"),
            json!({
                "event": "before_tool",
                "when": format!("tool_input.get('name') == '{NAME}' and {value_condition}"),
                "effects": effects,
            }),
        );
    }
    let hits = || {
        harness
            .stored_variable(&target, HITS)
            .map_or(0, |value| value.as_u64().expect("native hit count"))
    };
    for (tool, arguments) in [
        (GET, json!({"session_id": target, "name": NAME})),
        (
            SET,
            json!({"session_id": target, "name": NAME, "value": "updated"}),
        ),
    ] {
        let start = mark(&harness);
        let before = (!proxy_hooks).then(&hits);
        let answer = harness.mcp_tool(&session, tool, arguments);
        let passes = events(&harness, &start, "op");
        let decisions = events(&harness, &start, "op_reply");
        if proxy_hooks {
            assert_eq!(passes.len(), 1, "{tool} policy passes: {passes:?}");
            assert_eq!(passes[0]["tool_name"], tool);
            assert_eq!(decisions.len(), 1, "{tool} policy decisions: {decisions:?}");
            assert_eq!(decisions[0]["phase"], "before");
            assert_eq!(decisions[0]["tool_name"], tool);
            assert_eq!(decisions[0]["decision"], "deny");
        } else {
            assert!(passes.is_empty(), "{tool} worker policy passes: {passes:?}");
            assert!(
                decisions.is_empty(),
                "{tool} worker policy decisions: {decisions:?}"
            );
        }
        assert_eq!(answer["isError"], true, "{tool} policy response: {answer}");
        let text = answer["content"][0]["text"]
            .as_str()
            .expect("the policy denial has text content");
        let denial: Value = serde_json::from_str(text).expect("the policy denial is JSON");
        assert_eq!(
            denial["error"]
                .as_str()
                .and_then(|reason| reason.lines().last()),
            Some(REFUSAL),
            "{tool} policy denial: {denial}"
        );
        assert!(
            events(&harness, &start, "call_request").is_empty(),
            "{tool}"
        );
        assert_eq!(
            harness.stored_variable(&target, NAME),
            Some(json!("original"))
        );
        if let Some(before) = before {
            assert_eq!(hits(), before + 1, "{tool} native blocking rule hits");
        }
    }
    std::sync::Arc::into_inner(harness)
        .expect("release the fixture harness")
        .teardown();
}

fn normalized_variable_schema(mut schema: Value) -> Value {
    if let Some(fields) = schema.as_object_mut() {
        for annotation in ["$schema", "description", "title"] {
            fields.remove(annotation);
        }
        if let Some(required) = fields.get_mut("required").and_then(Value::as_array_mut) {
            required.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
        }
        if let Some(properties) = fields.get_mut("properties").and_then(Value::as_object_mut) {
            for property in properties.values_mut() {
                if let Some(fields) = property.as_object_mut() {
                    fields.remove("title");
                    fields.remove("description");
                }
            }
        }
    }
    schema
}

fn expected_variable_schema(tool: &str, scoped_get: bool) -> Value {
    let scope = json!({"default": "session", "enum": ["session", "step"], "type": "string"});
    if tool == SET {
        return json!({
            "type": "object", "required": ["name", "session_id", "value"],
            "properties": {
                "name": {"type": "string"}, "session_id": {"type": "string"}, "scope": scope,
                "value": {"anyOf": [
                    {"type": "string"}, {"type": "integer"}, {"type": "number"},
                    {"type": "boolean"}, {"type": "array", "items": {}},
                    {"type": "object", "additionalProperties": true}, {"type": "null"}
                ]}
            }
        });
    }
    let mut schema = json!({
        "type": "object", "required": ["session_id"],
        "properties": {
            "session_id": {"type": "string"},
            "name": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            "brief": {"default": true, "type": "boolean"}
        }
    });
    if scoped_get {
        schema["properties"]["name"]["default"] = Value::Null;
        schema["properties"]["scope"] = scope;
    }
    schema
}

#[test]
fn stdio_variable_shortcuts_relay_to_the_same_session_rows() {
    let gateway = std::sync::Arc::new(GatewayHarness::start(HarnessOptions::default()));
    let stdio = gateway.gmcp_stdio();
    let binding = stdio.bound_session_in("synthetic-variable-relay");
    let target = &binding.credential.session_id;
    // Wait for the backend worker's admission, as the sibling tests do, so the
    // first SET is not answered 503 "starting".
    gateway.mcp_session();
    let name = "synthetic_relay_value";
    let read = json!({"session_id": target, "name": name});
    let untrusted_browser_fields = |mut arguments: Value| {
        arguments["browser_authority"] = json!("confined");
        arguments["caller_session_id"] = json!("synthetic-foreign-caller");
        arguments["cookie"] = json!("synthetic-browser-cookie");
        arguments
    };

    // Cross the transport in both directions. Each write must appear in the
    // actual SES-2 session row before the other transport reads it.
    for (rust_writer, input, stored) in [
        (false, json!(" +042 "), json!(42)),
        (true, Value::Null, Value::Null),
    ] {
        let write = json!({"session_id": target, "name": name, "value": input});
        let written = if rust_writer {
            stdio.call(SET, &untrusted_browser_fields(write), Some(&binding))
        } else {
            stdio.python_call(SET, &write, Some(&binding))
        };
        // The reply first, so a write that did not land says why.
        assert_eq!(
            written["result"]["structuredContent"],
            json!({"success": true, "value": stored, "scope": "session"}),
            "{written}"
        );
        assert_eq!(gateway.stored_variable(target, name), Some(stored.clone()));
        let read_back = if rust_writer {
            stdio.python_call(GET, &read, Some(&binding))
        } else {
            stdio.call(GET, &untrusted_browser_fields(read.clone()), Some(&binding))
        };
        assert_eq!(
            read_back["result"]["structuredContent"],
            json!({"success": true, "session_id": target, "scope": "session",
                   "variable": name, "exists": true, "value": stored}),
            "{read_back}"
        );
    }
}

#[test]
fn http_variable_shortcuts_keep_the_proxy_schema_and_envelopes() -> Result<()> {
    let gateway = std::sync::Arc::new(GatewayHarness::start(HarnessOptions::default()));
    let binding = gateway
        .gmcp_stdio()
        .bound_session_in("synthetic-http-variables");
    let target = &binding.credential.session_id;
    let session = gateway.mcp_session();
    let (status, body) = gateway.post_with(
        "/mcp",
        &[
            (
                "authorization",
                format!("Bearer {}", gateway.operator_key()),
            ),
            ("accept", "application/json, text/event-stream".into()),
            ("mcp-protocol-version", "2025-06-18".into()),
            ("mcp-session-id", session.clone()),
        ],
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}),
    );
    assert_eq!(status, 200, "{body}");
    let data = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&body);
    let listing: Value = serde_json::from_str(data.trim())?;
    let listed = listing["result"]["tools"]
        .as_array()
        .context("HTTP variable tool listing")?;
    let stdio: Value =
        serde_json::from_str(include_str!("../../gmcp/contracts/tools_list.v1.json"))?;
    let stdio = stdio["tools"]
        .as_array()
        .context("stdio tool listing fixture")?;

    for tool in [GET, SET] {
        let http = listed
            .iter()
            .find(|item| item["name"] == tool)
            .context("HTTP variable schema")?;
        let relayed = stdio
            .iter()
            .find(|item| item["name"] == tool)
            .context("stdio variable schema")?;
        assert_eq!(
            normalized_variable_schema(http["inputSchema"].clone()),
            expected_variable_schema(tool, true),
            "HTTP {tool}"
        );
        assert_eq!(
            normalized_variable_schema(relayed["inputSchema"].clone()),
            expected_variable_schema(tool, false),
            "stdio {tool}"
        );
    }

    let written = gateway.mcp_tool(
        &session,
        SET,
        json!({
            "session_id": target, "name": "synthetic_http_nullable", "value": null,
        }),
    );
    assert_eq!(
        written["structuredContent"],
        json!({"success": true, "value": null, "scope": "session"}),
        "{written}"
    );
    assert_eq!(
        gateway.stored_variable(target, "synthetic_http_nullable"),
        Some(Value::Null)
    );
    for (name, exists) in [
        ("synthetic_http_nullable", true),
        ("synthetic_http_missing", false),
    ] {
        let result = gateway.mcp_tool(&session, GET, json!({"session_id": target, "name": name}));
        assert_eq!(
            result["structuredContent"],
            json!({"success": true, "session_id": target,
                   "scope": "session", "variable": name, "exists": exists, "value": null}),
            "{result}"
        );
    }
    Ok(())
}

// Use the actual Python session and step writers against the Rust fixture's
// disposable database. JSON keeps null distinct from an omitted update.
const PYTHON_VARIABLES: &str = r#"
import json
import os
import sys

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.workflows.state_manager import SessionVariableManager
from gobby.workflows.step_instances import AgentStepInstanceManager

session_id, updates_arg = sys.argv[1:]
updates = json.loads(updates_arg)
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    sessions = SessionVariableManager(db)
    steps = AgentStepInstanceManager(db)
    if "session" in updates:
        sessions.merge_variables(session_id, updates["session"])
    if "step" in updates:
        assert steps.merge_variables(session_id, updates["step"]) is not None
    step = steps.get_for_session(session_id)
    print(json.dumps({"session": sessions.get_variables(session_id), "step": step.variables}))
finally:
    db.close()
"#;

async fn run_python(fixture: &Fixture, script: &str, arguments: &[&str]) -> Result<Value> {
    let mut command = tokio::process::Command::new("uv");
    command
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("DATABASE_URL", fixture.database_url())
        .env("GOBBY_HOME", fixture.home())
        .env("GOBBY_TEST_PROTECT", "1")
        .args(["run", "--no-sync", "python", "-c", script])
        .args(arguments)
        .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .context("Python session-variable fixture timed out")??;
    ensure!(
        result.status.success(),
        "Python session-variable fixture failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}

async fn python_variables(fixture: &Fixture, updates: Value) -> Result<Value> {
    run_python(fixture, PYTHON_VARIABLES, &[PRIMARY, &updates.to_string()]).await
}

const PYTHON_CLEAR_SUCCESSOR: &str = r#"
import json
import os
import sys

from gobby.sessions.clear_run_lineage import current_run_session_id
from gobby.storage.hub.postgres import PostgresHubDatabase

session_id, run_id, project_id = sys.argv[1:]
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    print(json.dumps(current_run_session_id(
        db, agent_run_id=run_id or None, session_id=session_id, project_id=project_id,
    )))
finally:
    db.close()
"#;

#[tokio::test]
async fn python_clear_successor_oracle_requires_live_reciprocal_binding() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    seed_run(&fixture).await?;
    for (status, reciprocal, run, token_project, allowed) in SUCCESSOR_CASES {
        set_run_state(&fixture, status, reciprocal).await?;
        let chosen = run_python(
            &fixture,
            PYTHON_CLEAR_SUCCESSOR,
            &[OTHER, run.unwrap_or_default(), token_project],
        )
        .await?;
        assert_eq!(
            chosen,
            if allowed { PRIMARY } else { OTHER },
            "{status} {reciprocal} {run:?} {token_project}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn python_and_native_variable_writers_share_lock_and_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let mut client = fixture.pool.get().await?;
    client.execute(
        "INSERT INTO session_variable_defaults (id, name, project_id, default_value, description, tags, source)
         VALUES (gen_random_uuid(), 'shared_default', NULL, '1'::jsonb, '', '[]'::jsonb, 'installed'),
                (gen_random_uuid(), 'shared_default', $1::text::uuid, '2'::jsonb, '', '[]'::jsonb, 'installed')",
        &[&PROJECT],
    ).await?;

    let preflight = python_variables(
        &fixture,
        json!({
            "session": {"python_value": 11}, "step": {"python_step": 12},
        }),
    )
    .await?;
    assert_eq!(preflight["session"]["shared_default"], 2);
    assert_eq!(preflight["session"]["python_value"], 11);
    assert_eq!(preflight["step"]["python_step"], 12);

    let lock = client.transaction().await?;
    let key = format!("session_variable:{PRIMARY}");
    let holder: i32 = lock
        .query_one(
            "SELECT pg_backend_pid(), pg_advisory_xact_lock(hashtext($1))",
            &[&key],
        )
        .await?
        .get(0);
    let observer = fixture.pool.get().await?;
    let python = python_variables(&fixture, json!({"session": {"parallel_python": 21}}));
    let native = fixture.registry.call(
        SERVER,
        SET,
        bound_session(PRIMARY),
        json!({
            "session_id": PRIMARY, "name": "shared_default", "value": 22,
        }),
    );
    tokio::pin!(python, native);
    let both_waiting = async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            poll.tick().await;
            let waiters: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_locks waiting JOIN pg_locks held
                   USING (locktype, database, classid, objid, objsubid)
                 WHERE held.pid = $1 AND held.granted AND waiting.locktype = 'advisory'
                   AND NOT waiting.granted",
                    &[&holder],
                )
                .await?
                .get(0);
            if waiters == 2 {
                return Ok::<(), tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut python => { result?; bail!("Python writer bypassed the shared advisory lock"); }
        result = &mut native => { result.context("native session writer")?; bail!("Native writer bypassed the shared advisory lock"); }
        result = tokio::time::timeout(Duration::from_secs(10), both_waiting) => {
            result.context("both writers must wait on the same advisory lock")??;
        }
    }
    lock.commit().await?;
    let (python, native) = tokio::join!(python, native);
    python?;
    assert_eq!(
        native?,
        json!({"success": true, "value": 22, "scope": "session"})
    );

    for (scope, name, value) in [("session", "python_value", 11), ("step", "python_step", 12)] {
        let result = fixture
            .registry
            .call(
                SERVER,
                GET,
                bound_session(PRIMARY),
                json!({
                    "session_id": PRIMARY, "name": name, "scope": scope,
                }),
            )
            .await?;
        assert_eq!(
            result,
            json!({"success": true, "session_id": PRIMARY, "scope": scope,
                                  "variable": name, "exists": true, "value": value})
        );
    }
    let result = fixture
        .registry
        .call(
            SERVER,
            SET,
            bound_session(PRIMARY),
            json!({
                "session_id": PRIMARY, "name": "native_step", "value": 31, "scope": "step",
            }),
        )
        .await?;
    assert_eq!(
        result,
        json!({"success": true, "value": 31, "scope": "step"})
    );

    let observed = python_variables(&fixture, json!({})).await?;
    assert_eq!(observed["session"]["shared_default"], 22);
    assert_eq!(observed["session"]["parallel_python"], 21);
    assert_eq!(observed["session"]["python_value"], 11);
    assert_eq!(observed["session"]["primary"], "session");
    assert_eq!(
        observed["step"],
        json!({"primary": "step", "python_step": 12, "native_step": 31})
    );
    assert_eq!(
        stored(&fixture, PRIMARY).await?["session"].get("native_step"),
        None
    );
    assert!(fixture.frames().is_empty());
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn native_variable_shortcuts_keep_handler_refusals_in_structured_content() {
    let harness = std::sync::Arc::new(GatewayHarness::start_with_native_tools(
        HarnessOptions {
            backend_script: Some(crate::common::gw2_harness::POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            ..HarnessOptions::default()
        },
        &["gobby:get_variable", "gobby:set_variable"],
    ));
    let binding = harness
        .gmcp_stdio()
        .bound_session_in("fixture-variable-no-step");
    let target = binding.credential.session_id;
    let session = harness.mcp_session();
    let answers = [
        (GET, json!({"session_id": target, "scope": "step"})),
        (
            SET,
            json!({"session_id": target, "scope": "step", "name": "fixture_value", "value": 1}),
        ),
    ]
    .map(|(tool, arguments)| (tool, harness.mcp_tool(&session, tool, arguments)));
    std::sync::Arc::into_inner(harness)
        .expect("release the fixture harness")
        .teardown();

    for (tool, answer) in answers {
        assert_eq!(answer["isError"], false, "{tool}: {answer}");
        assert_eq!(
            answer["structuredContent"],
            json!({"success": false, "error": "No agent-step instance found for session"}),
            "{tool}: {answer}"
        );
    }
}

/// The MCP tool refuses the prompt and found-work state at both scopes, for a caller that may
/// write other variables.
#[tokio::test]
async fn variable_tool_refuses_turn_end_state() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let write = async |name: &str, scope: &str| {
        fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({"session_id": PRIMARY, "scope": scope, "name": name, "value": "next"}),
            )
            .await
    };
    for scope in ["session", "step"] {
        assert_eq!(
            write("synthetic_flag", scope).await?,
            json!({"success": true, "value": "next", "scope": scope})
        );
    }
    let before = stored(&fixture, PRIMARY).await?;

    let mut mismatches = Vec::new();
    for name in [
        "_current_user_prompt",
        "_found_work_deferred_tasks",
        "_found_work_gate_armed_at",
    ] {
        for scope in ["session", "step"] {
            let reply = write(name, scope).await?;
            let refused = reply["success"] == false
                && reply["error"]
                    .as_str()
                    .is_some_and(|error| error.contains(&format!("reserved variable '{name}'")));
            if !refused {
                mismatches.push(format!("{name} at {scope}: {reply}"));
            }
        }
    }
    let after = stored(&fixture, PRIMARY).await?;
    if after != before {
        mismatches.push(format!("stored {after}, expected {before}"));
    }
    ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

/// The MCP tool refuses the pending step-transition notice at both scopes, as Python's
/// reserved list does, and writes nothing.
#[tokio::test]
async fn variable_tool_refuses_the_pending_step_transition_notice() -> Result<()> {
    const NAME: &str = "_pending_step_transition_notice";
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let before = stored(&fixture, PRIMARY).await?;
    let mut mismatches = Vec::new();
    for scope in ["session", "step"] {
        let reply = fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({"session_id": PRIMARY, "scope": scope, "name": NAME, "value": "next"}),
            )
            .await?;
        let refused = reply["success"] == false
            && reply["error"]
                .as_str()
                .is_some_and(|error| error.contains(&format!("reserved variable '{NAME}'")));
        if !refused {
            mismatches.push(format!("{NAME} at {scope}: {reply}"));
        }
    }
    let after = stored(&fixture, PRIMARY).await?;
    if after != before {
        mismatches.push(format!("stored {after}, expected {before}"));
    }
    ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

/// The MCP tool refuses every edit ledger at both scopes, for a caller that may write other
/// variables, and writes nothing.
#[tokio::test]
async fn variable_tool_refuses_the_edit_ledgers() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture).await?;
    let write = async |name: &str, scope: &str| {
        fixture
            .registry
            .call(
                SERVER,
                SET,
                bound_session(PRIMARY),
                json!({"session_id": PRIMARY, "scope": scope, "name": name, "value": {}}),
            )
            .await
    };
    for scope in ["session", "step"] {
        assert_eq!(
            write("synthetic_flag", scope).await?,
            json!({"success": true, "value": {}, "scope": scope})
        );
    }
    let before = stored(&fixture, PRIMARY).await?;

    let mut mismatches = Vec::new();
    for name in [
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
        "task_live_edit_starts",
        "task_edited_file_times",
        "task_edited_file_checkouts_history",
        "task_edited_file_checkouts_history_started_at",
        "session_edited_files",
        "task_edited_files",
    ] {
        for scope in ["session", "step"] {
            let reply = write(name, scope).await?;
            let refused = reply["success"] == false
                && reply["error"]
                    .as_str()
                    .is_some_and(|error| error.contains(&format!("reserved variable '{name}'")));
            if !refused {
                mismatches.push(format!("{name} at {scope}: {reply}"));
            }
        }
    }
    let after = stored(&fixture, PRIMARY).await?;
    if after != before {
        mismatches.push(format!("stored {after}, expected {before}"));
    }
    ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}
