//! The gobby-worktrees and gobby-clones descriptors match the frozen Python contract,
//! malformed arguments reach no handler, and every valid call to a tool without a native
//! handler fails closed (agents-family 9.2.18 and 9.3.14). The handled tools' caller mapping
//! is pinned by `ag4_checkouts_mcp_callers`. Their place in the production gateway, where
//! Python still answers them, is pinned by
//! `mcp_registry_hook::the_production_hook_contributes_task_session_and_rule_tools_on_proxy`.

use std::collections::{BTreeMap, BTreeSet};

use gobby_agents::checkout_tools::families;
use gobby_core::family::FamilyContext;
use gobby_core::json::{Json, RAW_CANONICAL, dumps};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const CONTRACTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/");

/// The recorded tools with no native handler yet; `create_worktree` is handled
/// (`ag4_checkouts_create`).
const UNHANDLED: &[&str] = &[
    #[cfg(not(unix))]
    "merge_worktree",
    #[cfg(not(unix))]
    "push_branch",
    #[cfg(not(unix))]
    "create_clone",
    #[cfg(not(unix))]
    "merge_clone",
];

/// The tools Python registers with `read_only=True`; every other tool mutates.
const READ_ONLY: &[&str] = &[
    "gobby-worktrees:get_worktree",
    "gobby-worktrees:list_worktrees",
    "gobby-worktrees:get_worktree_stats",
    "gobby-worktrees:get_worktree_by_task",
    "gobby-worktrees:detect_stale_worktrees",
    "gobby-clones:get_clone",
    "gobby-clones:list_clones",
    "gobby-clones:get_clone_by_task",
    "gobby-clones:get_clone_stats",
    "gobby-clones:detect_stale_clones",
];

fn contract(path: &str) -> Value {
    let bytes = std::fs::read(format!("{CONTRACTS}{path}")).expect("contract file");
    serde_json::from_slice(&bytes).expect("contract JSON")
}

fn sha256(definition: &Value) -> String {
    let text = dumps(&Json::from(definition), RAW_CANONICAL).expect("canonical definition");
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[cfg(unix)]
#[tokio::test]
async fn merge_and_push_dispatch_to_native_caller_admission() {
    let registry =
        ToolRegistry::new(families(FamilyContext::unconfigured())).expect("descriptors register");
    for tool in ["merge_worktree", "push_branch"] {
        let answer = registry
            .call(
                "gobby-worktrees",
                tool,
                ToolContext::default(),
                json!({"worktree_id": ID}),
            )
            .await
            .expect("the native handler answers an unowned caller");
        assert_eq!(answer["error_code"], "machine_not_owned", "{tool}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn merge_clone_dispatches_to_native_caller_admission() {
    let registry =
        ToolRegistry::new(families(FamilyContext::unconfigured())).expect("descriptors register");
    let answer = registry
        .call(
            "gobby-clones",
            "merge_clone",
            ToolContext::default(),
            json!({"clone_id": ID}),
        )
        .await
        .expect("the native handler answers an unowned caller");
    assert_eq!(answer["error_code"], "machine_not_owned");
}

#[tokio::test]
async fn catalog_and_validation_match_python() {
    let registry =
        ToolRegistry::new(families(FamilyContext::unconfigured())).expect("descriptors register");

    let servers: BTreeMap<&str, &str> = registry.servers().collect();
    assert_eq!(
        servers,
        BTreeMap::from([
            (
                "gobby-clones",
                "Git clone management for isolated development"
            ),
            (
                "gobby-worktrees",
                "Git worktree management - create, manage, and cleanup isolated development directories",
            ),
        ])
    );

    let hashes: BTreeMap<String, String> = contract("worktrees_schema_hashes.json")
        .as_array()
        .expect("hash list")
        .iter()
        .map(|entry| {
            (
                entry["tool"].as_str().expect("tool key").to_owned(),
                entry["sha256"].as_str().expect("sha256").to_owned(),
            )
        })
        .collect();
    let inventory = contract("family_policy/worktrees.json");
    let mut checked = BTreeSet::new();
    for group in ["worktrees", "clones"] {
        let server = format!("gobby-{group}");
        let expected: BTreeSet<&str> = inventory["tools"][group]
            .as_array()
            .expect("inventory group")
            .iter()
            .map(|entry| {
                assert_eq!(entry["server"], server.as_str());
                entry["tool"].as_str().expect("tool name")
            })
            .collect();
        let actual: BTreeSet<&str> = registry.tools(&server).map(|tool| tool.name()).collect();
        assert_eq!(actual, expected, "{server} inventory");

        for name in expected {
            let key = format!("{server}:{name}");
            let tool = registry.tool(&server, name).expect("registered tool");
            let recorded = contract(&format!("v3/worktrees_schema_{name}.json"));
            let recorded = &recorded["response"]["result"]["structuredContent"]["tool"];
            assert_eq!(
                tool.description(),
                recorded["description"],
                "{key} description"
            );
            assert_eq!(
                tool.input_schema(),
                &recorded["inputSchema"],
                "{key} inputSchema"
            );
            let definition = json!({
                "name": tool.name(),
                "description": tool.description(),
                "inputSchema": tool.input_schema(),
            });
            assert_eq!(Some(&sha256(&definition)), hashes.get(&key), "{key} hash");
            assert_eq!(
                tool.read_only(),
                READ_ONLY.contains(&key.as_str()),
                "{key} read_only"
            );

            // A non-object argument is refused by the schema check, so it reaches no handler.
            let refused = registry
                .call(&server, name, ToolContext::default(), json!([]))
                .await;
            assert!(
                matches!(refused, Err(ToolError::InvalidArguments(_))),
                "{key} malformed: {refused:?}"
            );

            // A tool without a native handler fails closed as unavailable, whoever the
            // caller is.
            let arguments = valid_arguments(tool.input_schema());
            assert!(
                registry.check(&server, name, &arguments).is_ok(),
                "{key} arguments {arguments} pass the schema"
            );
            for context in contexts().into_iter().filter(|_| UNHANDLED.contains(&name)) {
                let answer = registry
                    .call(&server, name, context.clone(), arguments.clone())
                    .await;
                assert!(
                    matches!(&answer, Err(ToolError::Failed { code, .. }) if code == "unavailable"),
                    "{key} under {:?}: {answer:?}",
                    context.caller
                );
            }
            checked.insert(key);
        }
    }
    assert_eq!(
        checked,
        hashes.keys().cloned().collect::<BTreeSet<_>>(),
        "every recorded tool is registered"
    );

    // A property of the wrong type is refused before the handler too.
    let refused = registry
        .call(
            "gobby-worktrees",
            "abandon_worktree",
            ToolContext::default(),
            json!({"worktree_id": 1}),
        )
        .await;
    assert!(
        matches!(refused, Err(ToolError::InvalidArguments(_))),
        "{refused:?}"
    );
}

/// An argument object holding every required property, plus those of the first `oneOf`
/// branch (the delete tools take exactly one of an id and a path). The recorded schemas
/// require only strings, so any other required type fails here instead of being guessed.
fn valid_arguments(schema: &Value) -> Value {
    let mut arguments = serde_json::Map::new();
    let branch = &schema["oneOf"][0]["required"];
    let required = [&schema["required"], branch];
    for name in required.into_iter().filter_map(Value::as_array).flatten() {
        let name = name.as_str().expect("required property name");
        assert_eq!(
            schema["properties"][name]["type"], "string",
            "required property {name}"
        );
        arguments.insert(name.to_owned(), json!(ID));
    }
    Value::Object(arguments)
}

const ID: &str = "26468000-0000-4000-8000-000000000001";

/// A call with no caller, and one under each verified caller class.
fn contexts() -> Vec<ToolContext> {
    let user = Some(ID.to_owned());
    let bound = |caller| ToolContext {
        session_id: Some(ID.to_owned()),
        project_id: Some(ID.to_owned()),
        caller: Some(caller),
        ..ToolContext::default()
    };
    vec![
        ToolContext::default(),
        bound(ToolCaller::ApiKey {
            user_id: ID.to_owned(),
        }),
        bound(ToolCaller::Browser {
            user_id: ID.to_owned(),
        }),
        bound(ToolCaller::Session {
            session_id: ID.to_owned(),
            user_id: user.clone(),
            project_id: ID.to_owned(),
        }),
        bound(ToolCaller::Agent {
            session_id: ID.to_owned(),
            user_id: user,
            project_id: ID.to_owned(),
            agent_run_id: Some(ID.to_owned()),
        }),
        bound(ToolCaller::DaemonOwned {
            launcher: LauncherScope::bound(Some(ID.to_owned())),
        }),
    ]
}
