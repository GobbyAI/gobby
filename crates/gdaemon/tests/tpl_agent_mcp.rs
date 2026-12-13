//! The agent-definition tools of `gobby-workflows`, called through a registry that holds the
//! templates family alone. The production registry leaves the family out, which
//! `mcp_registry_hook` pins with its exact list of contributed families.
//!
//! Oracles: the recorded REST cases `tests/contracts/v3/catalog_tpl_mcp_*_agent*.json` with
//! their seeds, the recorded listing `gateway_tools_all.json`, and for what no case records the
//! Python lines each test cites. `_agents.py` and `__init__.py` are the files under
//! `src/gobby/mcp_proxy/tools/workflows/`. Validation texts leave out pydantic's input values,
//! which the HTTP routes do as well.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_templates::mcp::family;
use gobby_test_support::database::RunDatabase;
use gobby_workflows::condition::regex_specs::cap_patterns;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::fixture_database;

const SERVER: &str = "gobby-workflows";
const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";
const USER: &str = "4c000000-0000-4000-8000-000000000001";
const SESSION: &str = "4a000000-0000-4000-8000-000000000001";
const RUN: &str = "4d000000-0000-4000-8000-000000000001";
/// A synthetic endpoint credential, which no answer may carry.
const TOKEN: &str = "synthetic-endpoint-credential";

/// The tools in `__init__.py:456-631` order: name, description, properties, required.
fn declared() -> Vec<(&'static str, &'static str, Value, Value)> {
    vec![
        (
            "list_agent_definitions",
            "List agent definitions. Supports filtering by enabled status, project ID, and usage surface.",
            json!({"enabled": {"type": "boolean"}, "project_id": {"type": "string"}, "surface_filter": {"type": "string"}}),
            json!([]),
        ),
        (
            "get_agent_definition",
            "Get full details of an agent definition by name.",
            json!({"name": {"type": "string"}}),
            json!(["name"]),
        ),
        (
            "create_agent_definition",
            "Create a new agent definition. Validates with AgentDefinitionBody before inserting.",
            json!({"name": {"type": "string"}, "definition": {"type": "object"}, "project_path": {"type": "string"}, "make_template": {"type": "boolean", "default": false}}),
            json!(["name", "definition"]),
        ),
        (
            "toggle_agent_definition",
            "Enable or disable an agent definition by name.",
            json!({"name": {"type": "string"}, "enabled": {"type": "boolean"}}),
            json!(["name", "enabled"]),
        ),
        (
            "delete_agent_definition",
            "Delete an agent definition by name (soft-delete). Template agents are protected unless force=True.",
            json!({"name": {"type": "string"}, "force": {"type": "boolean", "default": false}}),
            json!(["name"]),
        ),
        (
            "update_agent_rules",
            "Add or remove rules from an agent definition's workflows.rules list.",
            json!({"name": {"type": "string"}, "add": {"type": "array"}, "remove": {"type": "array"}, "project_path": {"type": "string"}, "make_template": {"type": "boolean", "default": false}}),
            json!(["name"]),
        ),
        (
            "update_agent_variables",
            "Set or remove variables from an agent definition's workflows.variables dict.",
            json!({"name": {"type": "string"}, "set_vars": {"type": "object"}, "remove": {"type": "array"}, "project_path": {"type": "string"}, "make_template": {"type": "boolean", "default": false}}),
            json!(["name"]),
        ),
        (
            "update_agent_step_workflow",
            "Replace an agent's nested step_workflow. Omitting step_workflow leaves the stored workflow unchanged. Pass clear_step_workflow=true to remove it.",
            json!({"name": {"type": "string"}, "step_workflow": {"type": "object"}, "clear_step_workflow": {"type": "boolean", "default": false}, "project_path": {"type": "string"}, "make_template": {"type": "boolean", "default": false}}),
            json!(["name"]),
        ),
    ]
}

fn contracts() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn recorded(name: &str) -> Value {
    let text = std::fs::read_to_string(contracts().join(format!("{name}.json")))
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn registry(url: &str) -> ToolRegistry {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tpl-agent-mcp-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("fixture pool");
    // No test here exports, so the Gobby home is a folder that does not exist.
    let tools = family(Arc::new(pool), cap_patterns, PathBuf::from("/nonexistent"));
    ToolRegistry::new(vec![tools]).expect("the family registers")
}

/// A definition body: the recorded seeds' shape with `extra` keys on top, and the keys of an
/// extra `workflows` beside the rule selectors the model requires.
fn body(name: &str, extra: &Value) -> Value {
    let mut body = json!({
        "name": name,
        "prompts": {"agent": "Synthetic agent prompt."},
        "workflows": {"rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}},
        "enabled": true,
    });
    for (key, value) in extra.as_object().expect("extra keys") {
        if key == "workflows" {
            for (key, value) in value.as_object().expect("workflow keys") {
                body["workflows"][key] = value.clone();
            }
        } else {
            body[key] = value.clone();
        }
    }
    body
}

fn context(project_id: Option<&str>, caller: Option<ToolCaller>) -> ToolContext {
    ToolContext {
        project_id: project_id.map(str::to_owned),
        caller,
        ..ToolContext::default()
    }
}

/// A caller the writes admit, calling from `PROJECT`.
fn admitted() -> ToolContext {
    let user_id = USER.to_owned();
    context(Some(PROJECT), Some(ToolCaller::ApiKey { user_id }))
}

fn raised(message: &str) -> Result<Value, (String, String)> {
    Err(("EXECUTION_ERROR".to_owned(), message.to_owned()))
}

fn refused(error: &str) -> Result<Value, (String, String)> {
    Ok(json!({"success": false, "error": error}))
}

struct Tools {
    registry: ToolRegistry,
    client: Client,
    _database: RunDatabase,
}

impl Tools {
    async fn open() -> Option<Self> {
        let database = fixture_database::ready_database()?;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect the fixture database");
        tokio::spawn(connection);
        for project in [PROJECT, OTHER_PROJECT] {
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
                    &[&project],
                )
                .await
                .expect("seed a project");
        }
        Some(Self {
            registry: registry(database.url()),
            client,
            _database: database,
        })
    }

    /// A live row with no description, and its id.
    async fn seed(&self, name: &str, project_id: Option<&str>, tag: &str, extra: &Value) -> String {
        let id = Uuid::new_v4().to_string();
        self.client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, enabled, source, tags,
                     created_at, updated_at, definition_json)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, true, 'installed',
                     jsonb_build_array($4::text), '2026-01-01T00:00:00Z',
                     '2026-01-01T00:00:00Z', $5::text::jsonb)",
                &[
                    &id,
                    &project_id,
                    &name,
                    &tag,
                    &body(name, extra).to_string(),
                ],
            )
            .await
            .expect("seed an agent row");
        id
    }

    /// The tool's answer, or the code and message of the error it raised.
    async fn call(
        &self,
        context: ToolContext,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, (String, String)> {
        match self.registry.call(SERVER, tool, context, arguments).await {
            Ok(answer) => Ok(answer),
            Err(ToolError::Failed { code, message }) => Err((code, message)),
            Err(error) => panic!("{tool}: {error}"),
        }
    }

    async fn json(&self, sql: &str, id: &str) -> Value {
        let text: String = self
            .client
            .query_one(sql, &[&id])
            .await
            .expect("read a row")
            .get(0);
        serde_json::from_str(&text).expect("a row is JSON")
    }

    /// The whole stored row.
    async fn row(&self, id: &str) -> Value {
        self.json(
            "SELECT to_jsonb(a)::text FROM agent_definitions a WHERE id = $1::text::uuid",
            id,
        )
        .await
    }

    /// The stored step workflows of one definition, without their ids and times.
    async fn children(&self, id: &str) -> Value {
        self.json(
            "SELECT COALESCE(jsonb_agg(jsonb_build_object('steps', steps_json,
                 'variables', variables_json, 'exit_condition', exit_condition)), '[]')::text
               FROM agent_step_workflows WHERE agent_definition_id = $1::text::uuid",
            id,
        )
        .await
    }

    /// One definition revision, which each accepted write advances.
    async fn revision(&self, domain: &str) -> i64 {
        self.client
            .query_one(
                "SELECT COALESCE((SELECT revision::bigint FROM definition_revisions
                                  WHERE domain = $1), 0)",
                &[&domain],
            )
            .await
            .expect("read a revision")
            .get(0)
    }

    /// Every stored definition, step workflow and revision.
    async fn snapshot(&self) -> String {
        self.client
            .query_one(
                "SELECT jsonb_build_array(
                     (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM agent_definitions a),
                     (SELECT jsonb_agg(to_jsonb(w) ORDER BY w.id) FROM agent_step_workflows w),
                     (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.domain) FROM definition_revisions r)
                 )::text",
                &[],
            )
            .await
            .expect("read the definitions")
            .get(0)
    }
}

/// Puts the recorder's `@uuid:N@` tokens where `expected` has them, once each id is a UUID.
fn mask_ids(answer: &mut Value, expected: &Value) {
    match (answer, expected) {
        (Value::Object(answer), Value::Object(expected)) => {
            for (key, value) in answer.iter_mut() {
                mask_ids(value, expected.get(key).unwrap_or(&Value::Null));
            }
        }
        (Value::Array(answer), Value::Array(expected)) => {
            for (value, expected) in answer.iter_mut().zip(expected) {
                mask_ids(value, expected);
            }
        }
        (answer, Value::String(token)) if token.starts_with("@uuid:") => {
            let id = answer.as_str().expect("an id is text");
            Uuid::parse_str(id).expect("an id is a UUID");
            *answer = json!(token);
        }
        _ => {}
    }
}

/// Descriptions and schemas are the decorated functions' (`__init__.py:456-631`), with schemas
/// built as `tools/internal.py:208-244` builds them. Order and briefs are the recorded listing's.
#[test]
fn agent_definition_tools_list_as_python_declares_them() {
    let registry = registry("postgresql://test@127.0.0.1:1/test");
    assert_eq!(
        registry.servers().collect::<Vec<_>>(),
        [(
            SERVER,
            "Workflow management - list, activate, status, transition, end"
        )]
    );
    let declared = declared();
    let names: Vec<&str> = registry.tools(SERVER).map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        declared.iter().map(|tool| tool.0).collect::<Vec<_>>()
    );

    let listing = recorded("gateway_tools_all");
    let listed: Vec<(&str, &str)> = listing["response"]["body"]["tools"][SERVER]
        .as_array()
        .expect("the recorded listing")
        .iter()
        .filter_map(|tool| Some((tool["name"].as_str()?, tool["brief"].as_str()?)))
        .filter(|(name, _)| names.contains(name))
        .collect();
    let briefs: Vec<(&str, &str)> = registry
        .tools(SERVER)
        .map(|tool| (tool.name(), tool.brief().unwrap_or_default()))
        .collect();
    assert_eq!(briefs, listed);

    for (name, description, properties, required) in declared {
        let tool = registry.tool(SERVER, name).expect("a declared tool");
        assert_eq!(tool.description(), description, "{name}");
        assert_eq!(
            tool.input_schema(),
            &json!({"type": "object", "properties": properties, "required": required}),
            "{name}"
        );
        let reads = ["list_agent_definitions", "get_agent_definition"].contains(&name);
        assert_eq!(tool.read_only(), reads, "{name}");
    }
    assert_eq!(
        registry
            .tool(SERVER, "list_agent_definitions")
            .map(|tool| tool.input_schema().clone()),
        Some(
            recorded("catalog_tpl_mcp_list_agent_definitions_bad_arg")["response"]["schema"]
                .clone()
        )
    );
}

/// Each recorded call answers with its recorded body, key order included. REST wraps a tool's
/// bare answer in `success` and `result` and passes a refusal through.
#[tokio::test]
async fn agent_definition_tools_replay_pythons_recorded_answers() {
    let Some(tools) = Tools::open().await else {
        return;
    };
    for name in ["default", "synthetic-plain", "synthetic-tpl-agent"] {
        tools.seed(name, None, "synthetic", &json!({})).await;
    }
    // The listing holds every row, so it runs ahead of the other cases' seeds.
    for case in [
        "list_agent_definitions_ok",
        "get_agent_definition_ok",
        "get_agent_definition_missing",
        "create_agent_definition_ok",
        "create_agent_definition_conflict",
        "toggle_agent_definition_ok",
        "toggle_agent_definition_missing",
        "delete_agent_definition_ok",
        "delete_agent_definition_missing",
        "update_agent_rules_ok",
        "update_agent_rules_missing",
        "update_agent_variables_ok",
        "update_agent_variables_missing",
        "update_agent_step_workflow_ok",
        "update_agent_step_workflow_missing",
    ] {
        let name = format!("catalog_tpl_mcp_{case}");
        let recorded = recorded(&name);
        if recorded.get("seed").is_some() {
            let seed = contracts().join(format!("seeds/{name}.sql"));
            let sql = std::fs::read_to_string(seed).expect("the recorded seed");
            tools.client.batch_execute(&sql).await.expect(case);
        }
        let invocation = &recorded["invocation"];
        let tool = invocation["tool"].as_str().expect("the recorded tool");
        let answer = tools
            .call(admitted(), tool, invocation["arguments"].clone())
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        let mut answer = if answer.get("success") == Some(&json!(false)) {
            answer
        } else {
            json!({"success": true, "result": answer})
        };
        let expected = &recorded["response"];
        mask_ids(&mut answer, expected);
        assert_eq!(&answer, expected, "{case}");
        assert_eq!(answer.to_string(), expected.to_string(), "{case}");
    }
}

/// Who may write, which project a call reads and writes, and who owns a widened network.
///
/// Python refuses a write whose request names an agent principal (`__init__.py:227-238`) before
/// it reads anything. Daemon-owned work binds no principal, so Python admits it under either
/// launcher scope. A call with no verified caller is refused, where Python has none to check.
#[tokio::test]
async fn agent_definition_tools_preserve_caller_scope_and_network_authority() {
    let Some(tools) = Tools::open().await else {
        return;
    };
    let shared = "synthetic-tpl-shared";
    let global = tools.seed(shared, None, "synthetic", &json!({})).await;
    let owned = tools
        .seed(shared, Some(PROJECT), "synthetic", &json!({}))
        .await;
    let private = "synthetic-tpl-private";
    let private_id = tools
        .seed(private, Some(OTHER_PROJECT), "synthetic", &json!({}))
        .await;

    let session = ToolCaller::Session {
        session_id: SESSION.to_owned(),
        user_id: Some(USER.to_owned()),
        project_id: OTHER_PROJECT.to_owned(),
    };
    let agent = ToolCaller::Agent {
        session_id: SESSION.to_owned(),
        user_id: Some(USER.to_owned()),
        project_id: PROJECT.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
    };

    // The gate answers before the arguments are judged: the last rows name an absent
    // definition and one that does not validate.
    let before = tools.snapshot().await;
    let forbidden = json!({
        "success": false,
        "error_code": "forbidden",
        "error": "Agent API tokens cannot modify agent definitions",
    });
    for caller in [Some(session.clone()), Some(agent), None] {
        for (tool, arguments) in [
            (
                "create_agent_definition",
                json!({"name": "synthetic-tpl-new", "definition": body("synthetic-tpl-new", &json!({}))}),
            ),
            (
                "toggle_agent_definition",
                json!({"name": shared, "enabled": false}),
            ),
            (
                "delete_agent_definition",
                json!({"name": shared, "force": true}),
            ),
            ("update_agent_rules", json!({"name": shared, "add": ["r"]})),
            (
                "update_agent_variables",
                json!({"name": shared, "set_vars": {"v": 1}}),
            ),
            (
                "update_agent_step_workflow",
                json!({"name": shared, "step_workflow": {"steps": [{"name": "begin"}]}}),
            ),
            ("update_agent_step_workflow", json!({"name": shared})),
            (
                "delete_agent_definition",
                json!({"name": "synthetic-tpl-absent"}),
            ),
            (
                "create_agent_definition",
                json!({"name": "synthetic-tpl-new", "definition": {"enabled": "synthetic"}}),
            ),
        ] {
            let answer = tools
                .call(context(Some(PROJECT), caller.clone()), tool, arguments)
                .await;
            assert_eq!(answer, Ok(forbidden.clone()), "{tool} as {caller:?}");
        }
    }
    assert_eq!(
        tools.snapshot().await,
        before,
        "a refused write stores nothing"
    );

    let user_id = || USER.to_owned();
    for (turn, caller) in [
        ToolCaller::ApiKey { user_id: user_id() },
        ToolCaller::Browser { user_id: user_id() },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound,
        },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::Bound { user_id: None },
        },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::Bound {
                user_id: Some(user_id()),
            },
        },
    ]
    .into_iter()
    .enumerate()
    {
        let enabled = turn % 2 == 1;
        let revision = tools.revision("agents").await;
        let answer = tools
            .call(
                context(None, Some(caller.clone())),
                "toggle_agent_definition",
                json!({"name": shared, "enabled": enabled}),
            )
            .await
            .unwrap_or_else(|error| panic!("{caller:?}: {error:?}"));
        assert_eq!(answer["agent"]["enabled"], enabled, "{caller:?}");
        assert_eq!(tools.row(&global).await["enabled"], enabled, "{caller:?}");
        assert_eq!(tools.revision("agents").await, revision + 1, "{caller:?}");
    }

    // The call's project decides, whatever project the caller's claims name, and a project's
    // own row hides the global one. A session and a call with no caller both read.
    for (project, caller, id) in [
        (Some(PROJECT), Some(session), &owned),
        (Some(OTHER_PROJECT), None, &global),
        (None, None, &global),
    ] {
        let answer = tools
            .call(
                context(project, caller),
                "get_agent_definition",
                json!({"name": shared}),
            )
            .await
            .expect("read the shared name");
        assert_eq!(answer["agent"]["id"], json!(id), "{project:?}");
    }
    for (project, arguments, expected) in [
        (Some(PROJECT), json!({}), vec![&owned]),
        (
            Some(PROJECT),
            json!({"project_id": OTHER_PROJECT}),
            vec![&private_id, &global],
        ),
        // An empty argument falls back to the call's project (`__init__.py:469`).
        (Some(PROJECT), json!({"project_id": ""}), vec![&owned]),
        (None, json!({}), vec![&global]),
    ] {
        let answer = tools
            .call(
                context(project, None),
                "list_agent_definitions",
                arguments.clone(),
            )
            .await
            .expect("list the definitions");
        let ids: Vec<&Value> = answer["agents"]
            .as_array()
            .expect("the summaries")
            .iter()
            .map(|agent| &agent["id"])
            .collect();
        assert_eq!(json!(ids), json!(expected), "{project:?} {arguments}");
        assert_eq!(answer["count"], expected.len(), "{project:?} {arguments}");
    }

    // Writes edit the row the call's project reads.
    let kept = tools.row(&global).await;
    let answer = tools
        .call(
            admitted(),
            "update_agent_rules",
            json!({"name": shared, "add": ["synthetic-rule"]}),
        )
        .await;
    assert_eq!(answer, Ok(json!({"rules": ["synthetic-rule"]})));
    assert_eq!(
        tools.row(&owned).await["definition_json"]["workflows"]["rules"],
        json!(["synthetic-rule"])
    );
    let answer = tools
        .call(
            admitted(),
            "delete_agent_definition",
            json!({"name": shared}),
        )
        .await;
    assert_eq!(
        answer,
        Ok(json!({"deleted": {"id": owned, "name": shared}}))
    );
    assert_ne!(tools.row(&owned).await["deleted_at"], Value::Null);
    assert_eq!(tools.row(&global).await, kept, "the global row stays");
    let answer = tools
        .call(
            admitted(),
            "delete_agent_definition",
            json!({"name": private}),
        )
        .await;
    assert_eq!(
        answer,
        refused("Agent definition 'synthetic-tpl-private' not found")
    );
    // Create looks for a global row only and writes one (`_agents.py:171-185`).
    let answer = tools
        .call(
            admitted(),
            "create_agent_definition",
            json!({"name": private, "definition": body(private, &json!({}))}),
        )
        .await
        .expect("create a global row beside a project's");
    assert_eq!(answer["agent"]["project_id"], Value::Null);

    // Only the bundled sync writes a widened network or a row that has one
    // (`storage/definitions/agents.py:70-90`). Delete checks no network.
    let widened = "synthetic-tpl-widened";
    let trusted = json!({"network": "trusted"});
    let widened_id = tools.seed(widened, None, "synthetic", &trusted).await;
    let before = tools.snapshot().await;
    for (tool, arguments) in [
        (
            "toggle_agent_definition",
            json!({"name": widened, "enabled": false}),
        ),
        (
            "update_agent_rules",
            json!({"name": widened, "add": ["synthetic-rule"]}),
        ),
        (
            "update_agent_variables",
            json!({"name": widened, "set_vars": {"v": 1}}),
        ),
        (
            "update_agent_step_workflow",
            json!({"name": widened, "step_workflow": {"steps": [{"name": "begin"}]}}),
        ),
        (
            "update_agent_step_workflow",
            json!({"name": widened, "clear_step_workflow": true}),
        ),
        (
            "create_agent_definition",
            json!({"name": "synthetic-tpl-new", "definition": body("synthetic-tpl-new", &trusted)}),
        ),
    ] {
        let answer = tools.call(admitted(), tool, arguments.clone()).await;
        assert_eq!(
            answer,
            raised("network is sync-owned"),
            "{tool} {arguments}"
        );
    }
    let answer = tools
        .call(
            admitted(),
            "create_agent_definition",
            json!({"name": widened, "definition": body(widened, &trusted)}),
        )
        .await;
    assert_eq!(
        answer,
        refused("Agent definition 'synthetic-tpl-widened' already exists"),
        "the taken name answers ahead of the network"
    );
    assert_eq!(
        tools.snapshot().await,
        before,
        "a refused write stores nothing"
    );
    let answer = tools
        .call(
            admitted(),
            "delete_agent_definition",
            json!({"name": widened}),
        )
        .await;
    assert_eq!(
        answer,
        Ok(json!({"deleted": {"id": widened_id, "name": widened}}))
    );
}

/// What the recorded cases leave out of `_agents.py`: list filters, the bundled guard, list and
/// dict edits, validation, the regex cap, and the hidden endpoint credential.
#[tokio::test]
async fn agent_definition_tools_answer_unrecorded_cases_as_python() {
    let Some(tools) = Tools::open().await else {
        return;
    };
    let name = "synthetic-tpl-edited";
    let id = tools
        .seed(
            name,
            None,
            "gobby",
            &json!({
                "api_token": TOKEN,
                "description": "From the body.",
                "mode": "synthetic-mode",
                "surfaces": ["spawn", "persona"],
                "prompts": {"agent": "Synthetic prompt.", "persona": "Synthetic persona."},
                "workflows": {"rules": ["a", "b"], "variables": {"kept": 1, "gone": 2, "set": 3}},
            }),
        )
        .await;
    tools
        .seed("synthetic-tpl-plain", None, "synthetic", &json!({}))
        .await;

    let answer = tools
        .call(admitted(), "get_agent_definition", json!({"name": name}))
        .await
        .expect("read the definition");
    let agent = answer["agent"].as_object().expect("the detail");
    // The row has no description, so the body's shows (`workflows/agent_detail.py:28`).
    assert_eq!(agent["description"], "From the body.");
    assert_eq!(agent["mode"], "synthetic-mode");
    assert!(!agent.contains_key("api_token"));
    assert!(!answer.to_string().contains(TOKEN));

    let answer = tools
        .call(
            admitted(),
            "toggle_agent_definition",
            json!({"name": name, "enabled": false}),
        )
        .await
        .expect("disable the definition");
    assert_eq!(answer["agent"]["provider"], "inherit");
    assert!(!answer.to_string().contains(TOKEN));
    let row = tools.row(&id).await;
    assert_eq!(row["enabled_pinned"], true);
    assert_eq!(row["definition_json"]["enabled"], false);
    assert_eq!(row["definition_json"]["api_token"], TOKEN);

    for (arguments, expected) in [
        (json!({"enabled": true}), vec!["synthetic-tpl-plain"]),
        (json!({"enabled": false}), vec![name]),
        (json!({"surface_filter": "persona"}), vec![name]),
        (
            json!({"surface_filter": "spawn"}),
            vec![name, "synthetic-tpl-plain"],
        ),
        (json!({"surface_filter": "absent"}), vec![]),
    ] {
        let answer = tools
            .call(admitted(), "list_agent_definitions", arguments.clone())
            .await
            .expect("list the definitions");
        let names: Vec<&Value> = answer["agents"]
            .as_array()
            .expect("the summaries")
            .iter()
            .map(|agent| &agent["name"])
            .collect();
        assert_eq!(json!(names), json!(expected), "{arguments}");
        assert!(!answer.to_string().contains(TOKEN));
    }
    let (code, _) = tools
        .call(
            admitted(),
            "list_agent_definitions",
            json!({"project_id": "synthetic"}),
        )
        .await
        .expect_err("a project id that is no UUID fails the query");
    assert_eq!(code, "EXECUTION_ERROR");

    let answer = tools
        .call(
            admitted(),
            "update_agent_rules",
            json!({"name": name, "add": ["a", "b", "c", "c"], "remove": ["a"]}),
        )
        .await;
    assert_eq!(answer, Ok(json!({"rules": ["b", "a", "c"]})));
    let answer = tools
        .call(
            admitted(),
            "update_agent_variables",
            json!({"name": name, "set_vars": {"set": null, "new": true}, "remove": ["gone", "set", "absent"]}),
        )
        .await;
    assert_eq!(
        answer,
        Ok(json!({"variables": {"kept": 1, "set": null, "new": true}}))
    );
    let stored = tools.row(&id).await["definition_json"]["workflows"].clone();
    assert_eq!(stored["rules"], json!(["b", "a", "c"]));
    assert_eq!(
        stored["variables"],
        json!({"kept": 1, "set": null, "new": true})
    );

    // A refused create stores nothing and repeats no input.
    let before = tools.snapshot().await;
    let answer = tools
        .call(
            admitted(),
            "create_agent_definition",
            json!({"name": name, "definition": body(name, &json!({"enabled": TOKEN, "api_token": TOKEN}))}),
        )
        .await;
    assert_eq!(
        answer,
        refused(
            "Validation failed: 1 validation error for AgentDefinitionBody\nenabled\n  \
             Input should be a valid boolean, unable to interpret input"
        ),
        "validation answers ahead of the taken name"
    );
    assert_eq!(tools.snapshot().await, before);

    // The argument's name wins over the definition's, and the credential is stored unshown.
    let answer = tools
        .call(
            admitted(),
            "create_agent_definition",
            json!({"name": "synthetic-tpl-made", "definition": body("ignored", &json!({"api_token": TOKEN, "unknown": 1}))}),
        )
        .await
        .expect("create a definition");
    assert_eq!(answer["agent"]["name"], "synthetic-tpl-made");
    assert!(!answer.to_string().contains(TOKEN));
    let made = tools
        .row(answer["agent"]["id"].as_str().expect("the new id"))
        .await;
    assert_eq!(made["definition_json"]["api_token"], TOKEN);
    assert_eq!(made["tags"], json!(["user"]));

    tools
        .seed(
            "synthetic-tpl-broken",
            None,
            "synthetic",
            &json!({"enabled": TOKEN, "api_token": TOKEN}),
        )
        .await;
    let answer = tools
        .call(
            admitted(),
            "get_agent_definition",
            json!({"name": "synthetic-tpl-broken"}),
        )
        .await;
    assert_eq!(
        answer,
        refused(
            "Failed to parse agent definition: 1 validation error for AgentDefinitionBody\n\
             enabled\n  Input should be a valid boolean, unable to interpret input"
        )
    );

    // Toggle sends no body, so the cap that refuses an edit of the same row lets it through
    // (`storage/definitions/agents.py:436-439`).
    let capped = "synthetic-tpl-capped";
    tools
        .seed(
            capped,
            None,
            "synthetic",
            &json!({"workflows": {"variables": {"pattern": "123456789"}}}),
        )
        .await;
    tools
        .client
        .execute(
            "INSERT INTO config_store (key, value)
             VALUES ('workflow.definition_regex_max_length', '8')",
            &[],
        )
        .await
        .expect("store the regex cap");
    let answer = tools
        .call(
            admitted(),
            "update_agent_rules",
            json!({"name": capped, "add": ["a"]}),
        )
        .await;
    assert_eq!(
        answer,
        raised(
            "Definition 'synthetic-tpl-capped' field 'workflows.variables.pattern': \
             regex length 9 exceeds configured cap 8"
        )
    );
    let answer = tools
        .call(
            admitted(),
            "toggle_agent_definition",
            json!({"name": capped, "enabled": false}),
        )
        .await
        .expect("toggle past the cap");
    assert_eq!(answer["agent"]["enabled"], false);

    // A bundled row needs `force` (`_agents.py:248-256`).
    let answer = tools
        .call(admitted(), "delete_agent_definition", json!({"name": name}))
        .await;
    assert_eq!(
        answer,
        refused(
            "Agent definition 'synthetic-tpl-edited' is bundled and will be re-created on \
             restart. Use force=True to delete anyway."
        )
    );
    assert_eq!(tools.row(&id).await["deleted_at"], Value::Null);
    let answer = tools
        .call(
            admitted(),
            "delete_agent_definition",
            json!({"name": name, "force": true}),
        )
        .await;
    assert_eq!(answer, Ok(json!({"deleted": {"id": id, "name": name}})));
}

/// `update_agent_step_workflow` writes the child row alone and advances both revisions only when
/// that row changed (`storage/definitions/agents.py:825-847`).
#[tokio::test]
async fn agent_step_workflow_tool_replaces_keeps_and_clears_the_child() {
    let Some(tools) = Tools::open().await else {
        return;
    };
    let name = "synthetic-tpl-stepped";
    let id = tools.seed(name, None, "synthetic", &json!({})).await;
    let parent = tools.row(&id).await;
    let revisions = async || {
        (
            tools.revision("agents").await,
            tools.revision("agent_step_workflows").await,
        )
    };
    let step = |name: &str, transitions: Value| {
        json!({
            "name": name, "description": null, "status_message": null, "idle": false,
            "on_enter": [], "allowed_tools": "all", "blocked_tools": [],
            "allowed_mcp_tools": "all", "blocked_mcp_tools": [], "transitions": transitions,
            "exit_when": null, "on_exit": [], "on_mcp_before": [], "on_mcp_success": [],
            "on_mcp_error": [], "mcp_error_policy": null,
        })
    };
    let when = "variables.get('ready')";
    let sent = json!({
        "steps": [
            {"name": "begin", "transitions": [{"to": "finish", "when": when}]},
            {"name": "finish"},
        ],
        "exit_condition": "current_step == 'finish'",
        "ignored": true,
    });
    let stored = json!({
        "variables": {},
        "exit_condition": "current_step == 'finish'",
        "steps": [
            step("begin", json!([{"to": "finish", "when": when, "on_transition": []}])),
            step("finish", json!([])),
        ],
    });

    let (agents, steps) = revisions().await;
    let arguments = json!({"name": name, "step_workflow": sent});
    let answer = tools
        .call(admitted(), "update_agent_step_workflow", arguments.clone())
        .await
        .expect("store a step workflow");
    let expected = json!({"step_workflow": stored, "step_count": 2});
    assert_eq!(answer, expected);
    assert_eq!(answer.to_string(), expected.to_string());
    assert_eq!(tools.children(&id).await, json!([stored]));
    assert_eq!(tools.row(&id).await, parent, "the parent row stays");
    assert_eq!(revisions().await, (agents + 1, steps + 1));

    // The same program, an omitted one and refused ones store nothing.
    let before = tools.snapshot().await;
    let answer = tools
        .call(admitted(), "update_agent_step_workflow", arguments)
        .await;
    assert_eq!(answer, Ok(expected));
    let omitted = tools
        .call(
            admitted(),
            "update_agent_step_workflow",
            json!({"name": name}),
        )
        .await;
    let got = tools
        .call(admitted(), "get_agent_definition", json!({"name": name}))
        .await;
    assert_eq!(omitted, got, "an omitted program answers as a read");
    assert_eq!(
        omitted.expect("the detail")["agent"]["step_workflow"],
        stored
    );
    let answer = tools
        .call(
            admitted(),
            "update_agent_step_workflow",
            json!({"name": name, "step_workflow": {"steps": []}}),
        )
        .await;
    assert_eq!(
        answer,
        refused(
            "Validation failed: 1 validation error for AgentStepWorkflowBody\nsteps\n  \
             List should have at least 1 item after validation, not 0"
        )
    );
    let long = "x".repeat(2049);
    let answer = tools
        .call(
            admitted(),
            "update_agent_step_workflow",
            json!({"name": name, "step_workflow": {"steps": [{"name": "begin"}], "variables": {"line_regex": long}}}),
        )
        .await;
    assert_eq!(
        answer,
        raised(
            "Definition 'synthetic-tpl-stepped' field 'variables.line_regex': \
             regex length 2049 exceeds configured cap 2048"
        )
    );
    assert_eq!(tools.snapshot().await, before);

    // Clearing wins over a program sent with it, and clearing nothing writes nothing.
    let (agents, steps) = revisions().await;
    for _ in 0..2 {
        let answer = tools
            .call(
                admitted(),
                "update_agent_step_workflow",
                json!({"name": name, "step_workflow": sent, "clear_step_workflow": true}),
            )
            .await;
        assert_eq!(answer, Ok(json!({"step_workflow": null, "step_count": 0})));
        assert_eq!(tools.children(&id).await, json!([]));
        assert_eq!(revisions().await, (agents + 1, steps + 1));
    }
    assert_eq!(tools.row(&id).await, parent, "the parent row stays");
}
