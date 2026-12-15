use std::fs;
use std::io::ErrorKind;

use gobby_core::capabilities::{
    ALL_CAPABILITIES, MERGE_BASE_COMMITS, capabilities_contain, holds_capability,
};
use gobby_templates::agent_model::{
    AgentDefinitionBody, AgentRowMetadata, EmbeddedDocumentError, FileCheckError, InputMode,
    ValidationIssue, check_file, embedded_document, format_deleted_at,
};
use serde_json::{Value, json};

const BEHAVIOR_FLAG: &str = "synthetic_behavior";

#[test]
fn deleted_at_uses_python_utc_isoformat_microseconds() {
    for (input, expected) in [
        ("2026-01-02T03:04:05Z", "2026-01-02T03:04:05+00:00"),
        (
            "2024-02-29T23:59:59.12Z",
            "2024-02-29T23:59:59.120000+00:00",
        ),
        (
            "1969-12-31T23:59:59.000001Z",
            "1969-12-31T23:59:59.000001+00:00",
        ),
        ("2026-01-02T03:04:05.000000Z", "2026-01-02T03:04:05+00:00"),
    ] {
        let timestamp = chrono::DateTime::parse_from_rfc3339(input)
            .unwrap()
            .to_utc();
        assert_eq!(format_deleted_at(&timestamp), expected);
    }
}

#[test]
fn ordinary_row_metadata_preserves_nullable_fields() {
    let tags = ["sample".to_owned()];
    let sources: [String; 0] = [];
    let metadata = AgentRowMetadata {
        source: "installed",
        enabled: true,
        db_id: "synthetic-row",
        deleted_at: None,
        tags: Some(&tags),
        sources: Some(&sources),
        has_template_update: false,
    };
    assert_eq!(
        metadata.document(),
        json!({
            "source": "installed", "enabled": true, "db_id": "synthetic-row",
            "deleted_at": null, "tags": ["sample"], "sources": [], "has_template_update": false,
        })
    );
    assert_eq!(
        metadata.document().to_string(),
        r#"{"source":"installed","enabled":true,"db_id":"synthetic-row","deleted_at":null,"tags":["sample"],"sources":[],"has_template_update":false}"#,
    );
    let deleted = AgentRowMetadata {
        deleted_at: Some("2026-01-02T03:04:05.123456+00:00"),
        tags: None,
        sources: None,
        enabled: false,
        has_template_update: true,
        ..metadata
    };
    assert_eq!(
        deleted.document(),
        json!({
            "source": "installed", "enabled": false, "db_id": "synthetic-row",
            "deleted_at": "2026-01-02T03:04:05.123456+00:00", "tags": null, "sources": null, "has_template_update": true,
        })
    );
}

fn definition(fields: Value) -> Value {
    let mut raw = json!({
        "name": "synthetic-tpl-seat",
        "prompts": {"agent": "Synthetic instructions"},
        "workflows": {"rule_selectors": {}},
    });
    raw.as_object_mut()
        .expect("fixture object")
        .extend(fields.as_object().expect("fixture fields").clone());
    raw
}

fn issue(location: &[&str], message: &str) -> ValidationIssue {
    ValidationIssue {
        location: location.iter().map(|part| (*part).to_owned()).collect(),
        message: message.to_owned(),
    }
}

#[test]
fn wildcard_grants_authority_without_enabling_behavior_flags() {
    assert_eq!(ALL_CAPABILITIES, "*");
    let wildcard = vec![ALL_CAPABILITIES.to_owned()];
    let required = vec![BEHAVIOR_FLAG.to_owned(), "synthetic_permission".to_owned()];
    assert!(holds_capability(&wildcard, BEHAVIOR_FLAG));
    assert!(capabilities_contain(&wildcard, &required));
    assert!(capabilities_contain(&required, &[]));
    assert!(!capabilities_contain(&required, &wildcard));
    assert!(!holds_capability(&required[..1], "synthetic_permission"));

    let body = AgentDefinitionBody::validate(
        definition(json!({"capabilities": ["*"]})),
        InputMode::IgnoreExtras,
    )
    .expect("exclusive wildcard is valid");
    assert!(body.holds(BEHAVIOR_FLAG));
    assert!(!body.declares(BEHAVIOR_FLAG));
    let literal = AgentDefinitionBody::validate(
        definition(json!({"capabilities": [BEHAVIOR_FLAG]})),
        InputMode::IgnoreExtras,
    )
    .expect("literal behavior flag is valid");
    assert!(literal.declares(BEHAVIOR_FLAG));
}

#[test]
fn merge_base_commits_capability_has_one_shared_spelling() {
    assert_eq!(MERGE_BASE_COMMITS, "merge_base_commits");
}

#[test]
fn wildcard_capability_cannot_accompany_another_grant() {
    let error = AgentDefinitionBody::validate(
        definition(json!({"capabilities": ["*", "synthetic_read"]})),
        InputMode::IgnoreExtras,
    )
    .expect_err("wildcard with another grant must be refused");
    assert_eq!(
        error,
        [issue(
            &["capabilities"],
            "Value error, capabilities is ['*'] for every permission capability, or a list of capability names, never both",
        )]
    );
}

#[test]
fn normalizes_defaults_and_aliases_and_preserves_declared_collection_shapes() {
    let body = AgentDefinitionBody::validate(
        definition(json!({
            "provider": "",
            "checkout_mode": "",
            "surfaces": ["spawn", "spawn"],
            "reasoning_effort": " XHIGH ",
            "workflows": {
                "rule_selectors": {},
                "variables": {"synthetic_value": [null, true, {"weight": 2}]},
            },
        })),
        InputMode::IgnoreExtras,
    )
    .expect("valid normalized agent body");
    let json = body.normalized();
    assert_eq!(json["provider"], "inherit");
    assert_eq!(json["checkout_mode"], "inherit");
    assert_eq!(json["surfaces"], json!(["spawn"]));
    assert_eq!(json["reasoning_effort"], "xhigh");
    assert_eq!(json["execution_mode"], "one_shot");
    assert_eq!(json["timeout"], json!(0.0));
    assert_eq!(json["enabled"], true);
    assert_eq!(json["send_message_targets"], json!(["parent"]));
    assert_eq!(
        json["workflows"]["rule_selectors"],
        json!({"include": ["*"], "exclude": []}),
    );
    assert_eq!(
        json["workflows"]["variables"],
        json!({"synthetic_value": [null, true, {"weight": 2}]}),
    );
}

#[test]
fn document_body_matches_python_order_and_optional_field_projection() {
    let body = AgentDefinitionBody::validate(
        json!({
            "name": "synthetic-document",
            "description": "Example",
            "prompts": {"agent": "Synthetic instructions"},
            "workflows": {
                "rule_selectors": {},
                "variables": {"keep_null": null, "nested": {"x": null}, "list": [null, 1]},
            },
        }),
        InputMode::IgnoreExtras,
    )
    .unwrap();
    // Python model_dump(mode="json", exclude_none=True), in model declaration order.
    let expected = json!({
        "name": "synthetic-document",
        "description": "Example",
        "surfaces": ["spawn"],
        "prompts": {"agent": "Synthetic instructions"},
        "execution_mode": "one_shot",
        "provider": "inherit",
        "fallbacks": [],
        "network": "none",
        "prewarm_pre_commit_store": true,
        "checkout_mode": "inherit",
        "base_branch": "inherit",
        "timeout": 0.0,
        "persistent_workspace": false,
        "read_all_agent_workspaces": false,
        "workflows": {
            "rules": [],
            "rule_selectors": {"include": ["*"], "exclude": []},
            "variables": {"keep_null": null, "nested": {"x": null}, "list": [null, 1]},
        },
        "enabled": true,
        "spawnable_agents": [],
        "resumable_team_agents": [],
        "reviews": [],
        "blocked_tools": [],
        "blocked_mcp_tools": [],
        "send_message_targets": ["parent"],
        "operator_messaging": false,
        "communications_admin": false,
        "capabilities": [],
        "direct_integration_commit_paths": [],
        "task_categories": [],
        "implementation_domains": [],
        "message_sender_capabilities": [],
        "spawner_capabilities": [],
        "monitor_report_recipients": [],
        "task_attestation_writes": [],
        "task_attestation_scope": {"own_claim_only": false, "assigned_only": false},
        "task_attestation_kinds": {},
        "task_close_scope": {"own_claim_only": false, "assigned_only": false},
        "task_land_scope": {"own_claim_only": false, "assigned_only": false},
        "task_claim_scope": {"own_claim_only": false, "assigned_only": false},
        "respect_task_protections": false,
        "supplemental_review": false,
    });
    let actual = body.document_body();
    assert_eq!(actual, expected);
    assert_eq!(
        serde_json::to_string(&actual).unwrap(),
        serde_json::to_string(&expected).unwrap(),
    );
    assert!(body.normalized()["version"].is_null());
    assert!(body.normalized()["prompts"].get("persona").is_some());
}

#[test]
fn document_body_projects_nested_typed_models_without_mutating_storage() {
    let body = AgentDefinitionBody::validate(
        definition(json!({
            "fallbacks": [{"provider": "synthetic-provider", "model": "synthetic-model"}],
            "step_workflow": {
                "variables": {"keep_null": null},
                "steps": [{"name": "synthetic-step", "description": "Example"}],
            },
        })),
        InputMode::IgnoreExtras,
    )
    .unwrap();
    let original = body.normalized().clone();
    let actual = body.document_body();
    assert_eq!(
        actual["fallbacks"],
        json!([{"provider": "synthetic-provider", "model": "synthetic-model"}]),
    );
    let expected = json!({
        "variables": {"keep_null": null},
        "steps": [{
            "name": "synthetic-step", "description": "Example", "idle": false,
            "on_enter": [], "allowed_tools": "all", "blocked_tools": [],
            "allowed_mcp_tools": "all", "blocked_mcp_tools": [], "transitions": [],
            "on_exit": [], "on_mcp_before": [], "on_mcp_success": [], "on_mcp_error": [],
        }],
    });
    assert_eq!(actual["step_workflow"], expected);
    assert_eq!(
        serde_json::to_string(&actual["step_workflow"]).unwrap(),
        serde_json::to_string(&expected).unwrap(),
    );
    assert_eq!(body.normalized(), &original);
}

#[test]
fn agent_export_yaml_preserves_document_type_values_and_key_order() {
    let body = AgentDefinitionBody::validate(
        definition(json!({
            "description": "Café — example\nsecond line",
            "workflows": {
                "rule_selectors": {},
                "variables": {"word": "yes", "number": "0123", "empty": null},
            },
        })),
        InputMode::IgnoreExtras,
    )
    .unwrap();
    let mut expected = json!({"type": "agent"});
    expected
        .as_object_mut()
        .unwrap()
        .extend(body.document_body().as_object().unwrap().clone());
    let yaml = body.export_yaml().unwrap();
    assert!(yaml.starts_with("type: agent\n"));
    assert!(yaml.contains("word: 'yes'"));
    assert!(yaml.contains("number: '0123'"));
    let actual: Value = serde_yaml::from_str(&yaml).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        serde_json::to_string(&actual).unwrap(),
        serde_json::to_string(&expected).unwrap(),
    );
}

#[test]
fn embedded_agent_document_matches_asset_and_defaults_missing_name() {
    let assets = gobby_assets::AssetTree::new(&[
        ("workflows/agents/synthetic-one.yaml", b"description: embedded example\nprompts: {agent: Synthetic example}\nworkflows: {rule_selectors: {}}\n"),
        ("workflows/agents/synthetic-two.yaml", b"name: synthetic-alias\ndescription: second example\nprompts: {agent: Synthetic example}\nworkflows: {rule_selectors: {}}\n"),
    ]);
    let first = embedded_document(&assets, "synthetic-one").unwrap();
    assert_eq!(first.normalized()["name"], "synthetic-one");
    assert_eq!(first.normalized()["description"], "embedded example");
    let second = embedded_document(&assets, "synthetic-two").unwrap();
    assert_eq!(second.normalized()["name"], "synthetic-alias");
    assert_eq!(second.normalized()["description"], "second example");
    assert!(matches!(
        embedded_document(&assets, "synthetic-missing"),
        Err(EmbeddedDocumentError::Missing)
    ));
}

#[test]
fn embedded_agent_document_reports_invalid_names_and_documents() {
    let assets = gobby_assets::AssetTree::new(&[
        (
            "workflows/agents/synthetic-null.yaml",
            b"name: null\nprompts: {agent: Synthetic example}\nworkflows: {rule_selectors: {}}\n",
        ),
        ("workflows/agents/synthetic-sequence.yaml", b"[one, two]\n"),
        ("workflows/agents/synthetic-invalid.yaml", b"name: [\n"),
    ]);
    assert!(matches!(
        embedded_document(&assets, ""),
        Err(EmbeddedDocumentError::InvalidName)
    ));
    assert!(matches!(
        embedded_document(&assets, "synthetic-null"),
        Err(EmbeddedDocumentError::Invalid(FileCheckError::Invalid(_)))
    ));
    assert!(matches!(
        embedded_document(&assets, "synthetic-sequence"),
        Err(EmbeddedDocumentError::Invalid(FileCheckError::Invalid(_)))
    ));
    assert!(matches!(
        embedded_document(&assets, "synthetic-invalid"),
        Err(EmbeddedDocumentError::Invalid(FileCheckError::Decode(_)))
    ));
}

#[test]
fn stored_body_ignores_extras_and_generic_crud_refuses_them() {
    let raw = definition(json!({"synthetic_unknown": 1}));
    let body = AgentDefinitionBody::validate(raw.clone(), InputMode::IgnoreExtras)
        .expect("stored bodies tolerate unknown fields");
    assert!(body.normalized().get("synthetic_unknown").is_none());
    assert_eq!(
        AgentDefinitionBody::validate(raw, InputMode::RejectExtras)
            .expect_err("generic CRUD must reject the unknown field"),
        [issue(
            &["synthetic_unknown"],
            "Extra inputs are not permitted"
        )],
    );
}

#[test]
fn removed_resumable_team_agents_field_is_not_declared() {
    let raw = definition(json!({"resumable_team_agents": ["synthetic-seat"]}));
    let body = AgentDefinitionBody::validate(raw.clone(), InputMode::IgnoreExtras)
        .expect("stored bodies drop the removed field");
    assert!(body.normalized().get("resumable_team_agents").is_none());
    let bare = AgentDefinitionBody::validate(definition(json!({})), InputMode::IgnoreExtras)
        .expect("bare body validates");
    assert!(bare.normalized().get("resumable_team_agents").is_none());
    assert_eq!(
        AgentDefinitionBody::validate(raw, InputMode::RejectExtras)
            .expect_err("generic CRUD must reject the removed field"),
        [issue(
            &["resumable_team_agents"],
            "Extra inputs are not permitted"
        )],
    );
}

#[test]
fn refuses_legacy_step_fields_before_dropping_extras() {
    let error = AgentDefinitionBody::validate(
        definition(json!({"exit_condition": "true", "step_variables": {}, "steps": []})),
        InputMode::IgnoreExtras,
    )
    .expect_err("legacy step fields are recognized and refused");
    assert_eq!(
        error,
        [issue(
            &[],
            "Value error, top-level step fields are no longer accepted: steps (use step_workflow.steps), step_variables (use step_workflow.variables), exit_condition (use step_workflow.exit_condition)",
        )],
    );
}

#[test]
fn multiple_field_diagnostics_follow_python_model_order() {
    let error = AgentDefinitionBody::validate(
        definition(json!({
            "send_message_targets": ["synthetic"],
            "prewarm_pre_commit_store": 0,
            "reasoning_required": "yes",
            "version": 3,
            "name": 7,
        })),
        InputMode::IgnoreExtras,
    )
    .expect_err("strict fields reject coercion");
    assert_eq!(
        error,
        [
            issue(&["name"], "Input should be a valid string"),
            issue(&["version"], "Input should be a valid string"),
            issue(&["reasoning_required"], "Input should be a valid boolean"),
            issue(
                &["prewarm_pre_commit_store"],
                "Input should be a valid boolean"
            ),
            issue(
                &["send_message_targets", "0"],
                "Input should be 'global', 'project', 'parent', 'session' or 'agent'",
            ),
        ],
    );
}

#[test]
fn validates_the_nested_step_workflow_and_keeps_its_body() {
    for (steps, expected) in [
        (
            json!([{}]),
            issue(&["step_workflow", "steps", "0", "name"], "Field required"),
        ),
        (
            json!([]),
            issue(
                &["step_workflow", "steps"],
                "List should have at least 1 item after validation, not 0",
            ),
        ),
    ] {
        assert_eq!(
            AgentDefinitionBody::validate(
                definition(json!({"step_workflow": {"steps": steps}})),
                InputMode::IgnoreExtras,
            )
            .expect_err("invalid nested step workflow"),
            [expected],
        );
    }
    let body = AgentDefinitionBody::validate(
        definition(json!({
            "step_workflow": {
                "variables": {"synthetic_setting": [true, 2]},
                "steps": [{"name": "synthetic_stage"}],
            },
        })),
        InputMode::IgnoreExtras,
    )
    .expect("valid nested workflow");
    let nested = &body.normalized()["step_workflow"];
    assert_eq!(nested["variables"], json!({"synthetic_setting": [true, 2]}));
    assert_eq!(nested["steps"][0]["name"], "synthetic_stage");
}

#[test]
fn file_check_uses_the_shared_body_and_reports_validation_issues() {
    let temp = tempfile::tempdir().expect("isolated agent definition");
    let path = temp.path().join("synthetic-seat.yaml");
    fs::write(
        &path,
        "name: synthetic-tpl-seat\nprompts:\n  agent: Synthetic instructions\nworkflows:\n  rule_selectors: {}\n",
    )
    .expect("write valid file");
    let checked = check_file(&path).expect("file check accepts a valid YAML body");
    let expected = AgentDefinitionBody::validate(definition(json!({})), InputMode::IgnoreExtras)
        .expect("the stored body has the same model");
    assert_eq!(checked.normalized(), expected.normalized());

    fs::write(
        &path,
        "name: synthetic-tpl-seat\nstep_workflow: {steps: []}\n",
    )
    .expect("write invalid body");
    assert!(
        matches!(check_file(&path), Err(FileCheckError::Invalid(issues)) if !issues.is_empty())
    );
}

#[test]
fn file_check_distinguishes_an_absent_path_from_an_invalid_body() {
    let temp = tempfile::tempdir().expect("isolated missing agent file");
    let error = check_file(&temp.path().join("missing.yaml")).expect_err("file is absent");
    assert!(matches!(error, FileCheckError::Read(source) if source.kind() == ErrorKind::NotFound));
}
