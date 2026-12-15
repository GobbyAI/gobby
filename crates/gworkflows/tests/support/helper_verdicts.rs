use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use gobby_workflows::condition::helpers::paths::PathHost;
use gobby_workflows::event::HookDecision;
use gobby_workflows::seams::{CheckoutReadCode, CheckoutReadError, CheckoutReadUnavailable};

use super::session_dispatch::Queries;
use super::{
    Arc, CheckoutReads, CompiledRules, EpochScope, LocalCheckout, Map, PassDriver, PassInput,
    PassOutcome, Recorder, Rows, RuleTriggerEvent, ScriptedCheckout, Templates, ToolClassPolicy,
    Uuid, json, map, rule_functions, skill_rule,
};

const PROJECT: Uuid = Uuid::from_u128(619);
const NEGATED_DIGEST: &str = "not write_paths_match(variables.event_arg, variables.tool_arg, './project/fixture/own/digest[.]md')";
const WORKSPACE_VIOLATION: &str = "agent_workspace_write_violation(variables.event_arg, variables.tool_arg, variables.workspace_arg, None)";

async fn evaluate(cwd: &Path, root: &Path, condition: &str) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let own = root.join("project/fixture/own");
    let variables = map(json!({
        "event_arg": {"tool_name": "Write", "cwd": cwd},
        "tool_arg": {"file_path": own.join("digest.md")},
        "workspace_arg": {"_agent_workspace_dir": own},
    }));
    let path_host = PathHost {
        workspaces_root: Some(root.to_owned()),
        ..PathHost::default()
    };
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::default();
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, cwd.to_str().unwrap(), &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: Some(PROJECT),
        project_path: None,
        data: &Map::new(),
        metadata: &Map::new(),
        variables: &variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: Some(&path_host),
        can_rewrite_input: false,
    };
    let rules = Rows(vec![
        skill_rule(
            1,
            Some(condition),
            json!([{"type": "set_variable", "variable": "fixture_condition_held", "value": true}]),
        ),
        skill_rule(
            2,
            None,
            json!([{"type": "block", "when": condition, "reason": "Fixture helper refusal"}]),
        ),
    ]);
    driver
        .evaluate(
            &rules,
            &input,
            &mut reads,
            Some(&mut Queries::default()),
            None,
        )
        .await
        .expect("checkout refusal is resolved at the rule verdict")
}

#[tokio::test]
async fn checkout_refusal_blocks_without_applying_guarded_writes() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join(".gobby"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    fs::create_dir_all(root.join("project/fixture/own"))?;
    fs::write(root.join("project/fixture/own/digest.md"), "")?;
    let looping = root.join("loop");
    symlink(&looping, &looping)?;
    let locked = root.join("locked");
    fs::create_dir(&locked)?;
    let unreadable = locked.join("link");
    symlink(&root, &unreadable)?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;

    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads =
        CheckoutReads::new(EpochScope::Local, root.to_str().unwrap(), &local, &mut node);
    let mut outcomes = Vec::new();
    for (cwd, code) in [
        (&looping, Some(CheckoutReadCode::LinkLoop)),
        (&unreadable, Some(CheckoutReadCode::LinkUnreadable)),
        (&root, None),
    ] {
        let project_root = reads.project_root(cwd);
        for condition in [NEGATED_DIGEST, WORKSPACE_VIOLATION] {
            let outcome = evaluate(cwd, &root, condition).await;
            outcomes.push((cwd, code.clone(), project_root.clone(), condition, outcome));
        }
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;

    for (cwd, code, project_root, condition, outcome) in outcomes {
        let decision = if let Some(code) = code {
            assert_eq!(
                project_root,
                Err(CheckoutReadError::Unavailable(CheckoutReadUnavailable {
                    code,
                    machine_id: Uuid::nil()
                },))
            );
            assert_eq!(outcome.matched, vec![Uuid::from_u128(2)]);
            HookDecision::Block
        } else {
            assert_eq!(project_root, Ok(Some(root.clone())));
            assert!(outcome.matched.is_empty());
            HookDecision::Allow
        };
        assert_eq!(outcome.response.decision, decision, "{cwd:?}: {condition}");
        assert!(
            !outcome.eager_changes.contains_key("fixture_condition_held"),
            "{cwd:?}: {condition}"
        );
    }
    Ok(())
}
