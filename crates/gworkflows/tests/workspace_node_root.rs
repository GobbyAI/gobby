//! Workspace policy decisions over synthetic node paths. No tools are dispatched.

#![cfg(unix)]

#[path = "rule_1h_support/checkout_native.rs"]
pub mod checkout;
#[path = "support/stored_seat.rs"]
pub mod stored_seat;

use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::helpers::paths::{
    PathHost, agent_workspace_read_violation, agent_workspace_write_violation,
};
use gobby_workflows::condition::helpers::sessions::Reads;
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use serde_json::{Value, json};
use uuid::Uuid;

use checkout::{LexicalNode, NODE_CWD};
use stored_seat::StoredSeat;

const HUB_ROOT: &str = "/synthetic/hub/agents_workspaces";
const OWN: &str = "/synthetic/node/agents_workspaces/one/example/session-one";
const OTHER: &str = "/synthetic/node/agents_workspaces/two/example/session-two/note.txt";
const EPIC: &str = "/synthetic/node/agents_workspaces/one/epics/epic-1";
const OTHER_EPIC: &str = "/synthetic/node/agents_workspaces/two/epics/epic-2/note.txt";

struct CountingNode {
    lexical: LexicalNode<'static>,
    requests: usize,
}

impl NodeCheckoutBackend for CountingNode {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        self.requests += 1;
        self.lexical.read(machine, request)
    }
}

async fn decision(
    tool: &str,
    target: &str,
    variables: &Value,
    configured_root: &str,
    seat: &mut StoredSeat,
) -> (Result<bool, HelperError>, usize) {
    let host = PathHost {
        workspaces_root: Some(configured_root.into()),
        ..PathHost::default()
    };
    let native = |value: &Value| Native::from_json(value).expect("shallow fixture JSON");
    let event = native(&json!({"tool_name": tool}));
    let input = native(&json!({"file_path": target}));
    let variables = native(variables);
    let local = LocalCheckout::default();
    let mut node = CountingNode {
        lexical: LexicalNode { first: None },
        requests: 0,
    };
    let mut reads =
        CheckoutReads::new(checkout::machine(&Value::Null), NODE_CWD, &local, &mut node);
    let mut identities = checkout::identities(&Value::Null);
    let decision = if tool == "Write" {
        agent_workspace_write_violation(
            &mut reads,
            &host,
            &mut identities,
            &event,
            &input,
            &variables,
            None,
        )
    } else {
        agent_workspace_read_violation(
            &mut Reads::new(seat),
            &mut reads,
            &host,
            &mut identities,
            &[event, input, variables, Native::None],
        )
        .await
    };
    (decision, node.requests)
}

async fn sibling_decision_after_own_control(
    tool: &str,
    variable: &str,
    own: &str,
    other: &str,
) -> Result<bool, HelperError> {
    let variables = json!({(variable): own});
    let own_file = format!("{own}/note.txt");
    let mut seat = StoredSeat::operator();
    let (own_decision, _) = decision(tool, &own_file, &variables, HUB_ROOT, &mut seat).await;
    assert!(
        matches!(own_decision, Ok(false)),
        "own file: {own_decision:?}"
    );
    decision(tool, other, &variables, HUB_ROOT, &mut seat)
        .await
        .0
}

#[tokio::test]
async fn a_node_write_outside_its_folder_is_checked_against_the_node_root() {
    let other =
        sibling_decision_after_own_control("Write", "_agent_workspace_dir", OWN, OTHER).await;
    assert!(
        matches!(other, Ok(true)),
        "another workspace under the node root: {other:?}"
    );
}

#[tokio::test]
async fn a_node_read_outside_its_folder_is_checked_against_the_node_root() {
    let other =
        sibling_decision_after_own_control("Read", "_agent_workspace_dir", OWN, OTHER).await;
    assert!(
        matches!(other, Ok(true)),
        "another workspace under the node root: {other:?}"
    );
}

#[tokio::test]
async fn a_node_write_outside_its_epic_folder_is_checked_against_the_node_root() {
    let other =
        sibling_decision_after_own_control("Write", "_agent_workspace_epic_dir", EPIC, OTHER_EPIC)
            .await;
    assert!(
        matches!(other, Ok(true)),
        "another workspace under the node root: {other:?}"
    );
}

#[tokio::test]
async fn a_node_read_outside_its_epic_folder_is_checked_against_the_node_root() {
    let other =
        sibling_decision_after_own_control("Read", "_agent_workspace_epic_dir", EPIC, OTHER_EPIC)
            .await;
    assert!(
        matches!(other, Ok(true)),
        "another workspace under the node root: {other:?}"
    );
}

type RefusalOutcome<'a> = (&'a str, &'static str, Result<bool, HelperError>, usize);

async fn unexpected_refusal_outcomes<'a>(
    configured_root: &str,
    cases: &[(&'a str, Value)],
) -> Vec<RefusalOutcome<'a>> {
    let mut outcomes = Vec::new();
    for (case, variables) in cases {
        for tool in ["Read", "Write"] {
            let (result, requests) = decision(
                tool,
                "/synthetic/note.txt",
                variables,
                configured_root,
                &mut StoredSeat::unreadable(),
            )
            .await;
            if !matches!(result, Ok(true)) || requests != 0 {
                outcomes.push((*case, tool, result, requests));
            }
        }
    }
    outcomes
}

#[tokio::test]
async fn unresolved_drive_root_refuses_node_workspace_checks() {
    let outcomes = unexpected_refusal_outcomes(
        HUB_ROOT,
        &[
            (
                "drive backslashes",
                json!({
                    "_agent_workspace_dir": r"C:\agent\agents_workspaces\one\example\session-one",
                }),
            ),
            (
                "drive slashes",
                json!({
                    "_agent_workspace_dir": "C:/agent/agents_workspaces/one/example/session-one",
                }),
            ),
            (
                "drive relative",
                json!({
                    "_agent_workspace_dir": "C:agent/agents_workspaces/one/example/session-one",
                }),
            ),
            (
                "POSIX folder with drive epic",
                json!({
                    "_agent_workspace_dir": OWN,
                    "_agent_workspace_epic_dir": "C:/agent/agents_workspaces/one/epics/epic-1",
                }),
            ),
        ],
    )
    .await;
    assert!(
        outcomes.is_empty(),
        "each check must return a violation before checkout: {outcomes:?}"
    );
}

#[tokio::test]
async fn unresolved_unc_root_refuses_node_workspace_checks() {
    let outcomes = unexpected_refusal_outcomes(
        HUB_ROOT,
        &[
            ("UNC backslashes", json!({
                "_agent_workspace_dir": r"\\server\share\agents_workspaces\one\example\session-one",
            })),
            ("UNC slashes", json!({
                "_agent_workspace_dir": "//server/share/agents_workspaces/one/example/session-one",
            })),
            ("device prefix", json!({
                "_agent_workspace_dir": r"\\?\C:\agent\agents_workspaces\one\example\session-one",
            })),
        ],
    )
    .await;
    assert!(
        outcomes.is_empty(),
        "each check must return a violation before checkout: {outcomes:?}"
    );
}

#[tokio::test]
async fn unresolved_fallback_root_refuses_node_workspace_checks() {
    let outcomes =
        unexpected_refusal_outcomes("a/b/c/d", &[("POSIX-relative fallback", json!({}))]).await;
    assert!(
        outcomes.is_empty(),
        "each check must return a violation before checkout: {outcomes:?}"
    );
}

const HUB_OTHER: &str = "/synthetic/hub/agents_workspaces/two/example/session-two/note.txt";

#[tokio::test]
async fn an_unbound_or_misshapen_node_folder_keeps_the_host_root() {
    let cases = [
        ("both unset", json!({})),
        (
            "relative folder",
            json!({"_agent_workspace_dir": "a/b/c/d"}),
        ),
        (
            "dot-dot folder",
            json!({
                "_agent_workspace_dir": "/synthetic/node/agents_workspaces/one/example/../session-one",
            }),
        ),
        (
            "third ancestor not agents_workspaces",
            json!({"_agent_workspace_dir": "/synthetic/node/workspaces/one/example/session-one"}),
        ),
    ];
    let mut outcomes = Vec::new();
    for (case, variables) in &cases {
        for tool in ["Read", "Write"] {
            for (target, expected) in [(HUB_OTHER, true), (OTHER, false)] {
                let mut seat = StoredSeat::operator();
                let (result, _) = decision(tool, target, variables, HUB_ROOT, &mut seat).await;
                if result != Ok(expected) {
                    outcomes.push((*case, tool, target, result));
                }
            }
        }
    }
    assert!(
        outcomes.is_empty(),
        "the host root judges each node case: {outcomes:?}"
    );
}

async fn hub_decision(
    tool: &str,
    target: &str,
    variables: &Value,
    configured_root: &str,
) -> (Result<bool, HelperError>, usize) {
    let host = PathHost {
        workspaces_root: Some(configured_root.into()),
        ..PathHost::default()
    };
    let native = |value: &Value| Native::from_json(value).expect("shallow fixture JSON");
    let event = native(&json!({"tool_name": tool}));
    let input = native(&json!({"file_path": target}));
    let variables = native(variables);
    let local = LocalCheckout::default();
    let mut node = CountingNode {
        lexical: LexicalNode { first: None },
        requests: 0,
    };
    let hub = json!({"origin": "hub"});
    let mut reads = CheckoutReads::new(checkout::machine(&hub), NODE_CWD, &local, &mut node);
    let mut identities = checkout::identities(&Value::Null);
    let decision = if tool == "Write" {
        agent_workspace_write_violation(
            &mut reads,
            &host,
            &mut identities,
            &event,
            &input,
            &variables,
            None,
        )
    } else {
        agent_workspace_read_violation(
            &mut Reads::new(&mut StoredSeat::operator()),
            &mut reads,
            &host,
            &mut identities,
            &[event, input, variables, Native::None],
        )
        .await
    };
    (decision, node.requests)
}

#[tokio::test]
async fn hub_events_keep_the_host_root() {
    let node_folder = json!({"_agent_workspace_dir": OWN});
    let cases = [
        ("hub root, other hub folder", HUB_ROOT, HUB_OTHER, Ok(true)),
        ("hub root, node folder ignored", HUB_ROOT, OTHER, Ok(false)),
        ("unresolved hub root", "a/b/c/d", HUB_OTHER, Ok(false)),
    ];
    let mut outcomes = Vec::new();
    for (case, root, target, expected) in cases {
        for tool in ["Read", "Write"] {
            let (result, requests) = hub_decision(tool, target, &node_folder, root).await;
            if result != expected || requests != 0 {
                outcomes.push((case, tool, result, requests));
            }
        }
    }
    assert!(
        outcomes.is_empty(),
        "a hub event keeps the host root: {outcomes:?}"
    );
}
