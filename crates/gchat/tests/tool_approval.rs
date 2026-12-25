use gobby_chat::tool_approval::{
    ApprovalTool, ProviderPermission, needs_tool_approval, provider_permission,
};
use gobby_chat::ws_config::ChatMode;
use gobby_core::project_metadata::MetadataRefusal;
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
struct Capture {
    cases: Vec<ChatCase>,
}

#[derive(Deserialize)]
struct ChatCase {
    mode: String,
    tool: String,
    session: Vec<String>,
    project: Vec<String>,
    global_rules: Vec<String>,
    needed: bool,
    read_count: usize,
}

#[test]
fn normal_chat_modes_match_the_python_decision_and_read_order() {
    let capture: Capture = serde_json::from_str(include_str!("tool_approval.json")).unwrap();
    assert_eq!(capture.cases.len(), 8);
    for case in capture.cases {
        let mode = match case.mode.as_str() {
            "bypass" => ChatMode::Bypass,
            "plan" => ChatMode::Plan,
            "normal" | "accept_edits" => ChatMode::Normal,
            other => panic!("unknown captured mode {other}"),
        };
        let mut reads = 0;
        let needed = needs_tool_approval(
            mode,
            ApprovalTool {
                name: &case.tool,
                input: &Map::new(),
            },
            &case.session,
            &case.global_rules,
            || {
                reads += 1;
                Ok(case.project)
            },
        );
        assert_eq!(needed, case.needed, "{} {}", case.mode, case.tool);
        assert_eq!(reads, case.read_count, "{} {}", case.mode, case.tool);
    }
}

// D63 adds refusal handling. These expectations are specified by the port, not captured from Python.
#[test]
fn a_metadata_refusal_requires_approval_even_for_an_otherwise_allowed_tool() {
    let edit = ["Edit".to_owned()];
    let global = ["tool:Edit".to_owned()];
    for (name, session, global) in [
        ("Edit", edit.as_slice(), &[][..]),
        ("Edit", &[][..], global.as_slice()),
        ("mcp__gobby__list_tools", &[][..], &[][..]),
    ] {
        assert!(
            needs_tool_approval(
                ChatMode::Normal,
                ApprovalTool {
                    name,
                    input: &Map::new()
                },
                session,
                global,
                || Err(MetadataRefusal::PendingRecovery),
            ),
            "{name}"
        );
    }
}

#[test]
fn a_provider_allows_a_request_when_every_tool_matches() {
    let input: Map<String, Value> = Map::new();
    let tools = [
        ApprovalTool {
            name: "Edit",
            input: &input,
        },
        ApprovalTool {
            name: "Write",
            input: &input,
        },
        ApprovalTool {
            name: "Read",
            input: &input,
        },
    ];
    let session = ["Edit".to_owned()];
    let global = ["tool:Read".to_owned()];
    assert_eq!(
        provider_permission(&tools, &session, &global, Ok(vec!["tool:Wr*".to_owned()])),
        ProviderPermission::Allow,
    );
}

#[test]
fn a_provider_asks_when_a_request_contains_an_unmatched_tool() {
    let input = Map::new();
    let tools = [
        ApprovalTool {
            name: "Edit",
            input: &input,
        },
        ApprovalTool {
            name: "Write",
            input: &input,
        },
    ];
    assert_eq!(
        provider_permission(&tools, &["Edit".to_owned()], &[], Ok(Vec::new())),
        ProviderPermission::Ask,
    );
}

#[test]
fn a_provider_refuses_an_empty_request() {
    assert_eq!(
        provider_permission(&[], &[], &[], Ok(Vec::new())),
        ProviderPermission::Refuse,
    );
}

#[test]
fn a_provider_refuses_an_otherwise_allowed_request_on_metadata_refusal() {
    let input = Map::new();
    let tools = [
        ApprovalTool {
            name: "Edit",
            input: &input,
        },
        ApprovalTool {
            name: "Read",
            input: &input,
        },
        ApprovalTool {
            name: "mcp__gobby__list_tools",
            input: &input,
        },
    ];
    assert_eq!(
        provider_permission(
            &tools,
            &["Edit".to_owned()],
            &["tool:Read".to_owned()],
            Err(MetadataRefusal::Malformed),
        ),
        ProviderPermission::Refuse,
    );
}

#[test]
fn a_provider_refuses_an_unmatched_tool_on_metadata_refusal() {
    let input = Map::new();
    let tools = [ApprovalTool {
        name: "Edit",
        input: &input,
    }];
    assert_eq!(
        provider_permission(&tools, &[], &[], Err(MetadataRefusal::Malformed)),
        ProviderPermission::Refuse,
    );
}

#[derive(Deserialize)]
struct InputCapture {
    input_cases: InputCases,
}

#[derive(Deserialize)]
struct InputCases {
    normal_shell: ChatInputDecision,
    normal_mcp: ChatInputDecision,
    provider_mcp: ProviderInputDecision,
}

#[derive(Deserialize)]
struct InputRequest {
    tool: String,
    input: Map<String, Value>,
    project: Vec<String>,
}

#[derive(Deserialize)]
struct ChatInputDecision {
    #[serde(flatten)]
    request: InputRequest,
    needed: bool,
    read_count: usize,
}

#[derive(Deserialize)]
struct ProviderInputDecision {
    #[serde(flatten)]
    request: InputRequest,
    allowed: bool,
}

fn input_cases() -> InputCases {
    let capture: InputCapture = serde_json::from_str(include_str!("tool_approval.json")).unwrap();
    capture.input_cases
}

fn assert_chat_input_decision(case: ChatInputDecision) {
    let mut reads = 0;
    let needed = needs_tool_approval(
        ChatMode::Normal,
        ApprovalTool {
            name: &case.request.tool,
            input: &case.request.input,
        },
        &[],
        &[],
        || {
            reads += 1;
            Ok(case.request.project)
        },
    );
    assert_eq!(needed, case.needed, "{}", case.request.tool);
    assert_eq!(reads, case.read_count, "{}", case.request.tool);
}

#[test]
fn normal_chat_uses_the_shell_command_for_approval() {
    assert_chat_input_decision(input_cases().normal_shell);
}

#[test]
fn normal_chat_uses_the_mcp_target_for_approval() {
    assert_chat_input_decision(input_cases().normal_mcp);
}

#[test]
fn provider_permission_uses_the_mcp_target_for_approval() {
    let case = input_cases().provider_mcp;
    let expected = if case.allowed {
        ProviderPermission::Allow
    } else {
        ProviderPermission::Ask
    };
    assert_eq!(
        provider_permission(
            &[ApprovalTool {
                name: &case.request.tool,
                input: &case.request.input,
            }],
            &[],
            &[],
            Ok(case.request.project),
        ),
        expected,
    );
}
