use gobby_agents::spawn_evaluation::{
    DiagnosticLevel, LaunchModelEvaluation, PipelineEvaluation, ResolvedSpawnEvaluation,
    SpawnDiagnostic, SpawnEvaluationInput, SpawnWorkflowEvaluation, WorkflowValidation,
    evaluate_spawn,
};
use serde_json::{Map, Value, json};

fn resolved_agent() -> ResolvedSpawnEvaluation<'static> {
    ResolvedSpawnEvaluation {
        surface_refusal: None,
        policy_error: None,
        provider_error: None,
        provider: Some("claude"),
        checkout_mode: "inherit",
        definition_model: Some("claude-sonnet-4-5"),
        timeout: 0.into(),
        model: LaunchModelEvaluation::Resolved {
            model: "claude-sonnet-4-5",
            reasoning_effort: Some("medium"),
            fallbacks: &[],
        },
        workflow: None,
        branch_name: None,
        isolation_diagnostics: Vec::new(),
        depth: Some(Ok("OK")),
        terminal_available: true,
    }
}

fn recorded_result(fixture: &str) -> Value {
    serde_json::from_str::<Value>(fixture).unwrap()["response"]["result"].clone()
}

#[test]
fn explicit_model_matches_recorded_spawn_evaluation() {
    let expected = recorded_result(include_str!(
        "../../../tests/contracts/v3/agents_mcp_ag1_evaluate_spawn_explicit.json"
    ));
    let result = evaluate_spawn(SpawnEvaluationInput {
        agent_name: "synthetic-ag1-model",
        argument_diagnostics: Vec::new(),
        agent: Some(resolved_agent()),
    });
    assert_eq!(result, expected);
}

fn model_diagnostic(model: &str) -> Value {
    let result = evaluate_spawn(SpawnEvaluationInput {
        agent_name: "synthetic-agent",
        argument_diagnostics: Vec::new(),
        agent: Some(ResolvedSpawnEvaluation {
            model: LaunchModelEvaluation::Resolved {
                model,
                reasoning_effort: None,
                fallbacks: &[],
            },
            ..resolved_agent()
        }),
    });
    result["items"]
        .as_array()
        .expect("diagnostic items")
        .iter()
        .find(|item| item["code"] == "MODEL_RESOLVED")
        .expect("resolved model diagnostic")
        .clone()
}

#[test]
fn model_diagnostic_uses_double_quotes_for_an_apostrophe() {
    let model = "owner's/model";
    let item = model_diagnostic(model);
    assert_eq!(item["detail"]["model"], model);
    assert_eq!(
        item["message"],
        r#"Model resolved to "owner's/model" for provider claude"#
    );
}

#[test]
fn model_diagnostic_escapes_mixed_quotes_and_backslashes() {
    let model = r#"a'b"c\d"#;
    let item = model_diagnostic(model);
    assert_eq!(item["detail"]["model"], model);
    assert_eq!(
        item["message"],
        r#"Model resolved to 'a\'b"c\\d' for provider claude"#
    );
}

#[test]
fn model_diagnostic_escapes_nonprintable_characters() {
    let model = "é\n\t\r\u{1f}\u{a0}\u{2028}\u{f0000}";
    let item = model_diagnostic(model);
    assert_eq!(item["detail"]["model"], model);
    assert_eq!(
        item["message"],
        r"Model resolved to 'é\n\t\r\x1f\xa0\u2028\U000f0000' for provider claude"
    );
}

#[test]
fn suggested_model_matches_recorded_spawn_evaluation() {
    let expected = recorded_result(include_str!(
        "../../../tests/contracts/v3/agents_mcp_ag1_evaluate_spawn_suggested.json"
    ));
    // The provider/model resolver has selected the same model from the definition.
    let result = evaluate_spawn(SpawnEvaluationInput {
        agent_name: "synthetic-ag1-model",
        argument_diagnostics: Vec::new(),
        agent: Some(resolved_agent()),
    });
    assert_eq!(result, expected);
}

#[test]
fn missing_agent_matches_recorded_spawn_evaluation() {
    let expected = recorded_result(include_str!(
        "../../../tests/contracts/v3/agents_mcp_ag1_evaluate_spawn_missing.json"
    ));
    let result = evaluate_spawn(SpawnEvaluationInput {
        agent_name: "synthetic-missing-agent",
        argument_diagnostics: Vec::new(),
        agent: None,
    });
    assert_eq!(result, expected);
}

#[test]
fn refusal_keeps_layer_order_and_embeds_pipeline_report() {
    let agent = ResolvedSpawnEvaluation {
        surface_refusal: Some("spawn surface refused by the agent definition"),
        model: LaunchModelEvaluation::Refused("no launch model available"),
        workflow: Some(SpawnWorkflowEvaluation {
            name: "synthetic-pipeline",
            validation: WorkflowValidation::Invalid(None),
            pipeline: Some(PipelineEvaluation {
                valid: false,
                workflow_name: Some("synthetic-pipeline"),
                items: vec![SpawnDiagnostic {
                    layer: "structure",
                    level: DiagnosticLevel::Error,
                    code: "SYNTHETIC_PIPELINE_ERROR",
                    message: "pipeline cannot be evaluated",
                    detail: Map::new(),
                }],
                step_trace: Vec::new(),
                lifecycle_path: Vec::new(),
                variables_declared: Vec::new(),
            }),
        }),
        depth: Some(Err("Max agent depth (3) exceeded. Current depth: 3")),
        terminal_available: false,
        ..resolved_agent()
    };
    let result = evaluate_spawn(SpawnEvaluationInput {
        agent_name: "synthetic-agent",
        argument_diagnostics: vec![SpawnDiagnostic {
            layer: "provider",
            level: DiagnosticLevel::Error,
            code: "SYNTHETIC_ARGUMENT_ERROR",
            message: "provider arguments refused",
            detail: Map::new(),
        }],
        agent: Some(agent),
    });
    assert_eq!(result["can_spawn"], false);
    let items = result["items"]
        .as_array()
        .expect("ordered diagnostic items");
    let codes: Vec<_> = items.iter().map(|item| item["code"].as_str()).collect();
    assert_eq!(
        codes,
        [
            "SYNTHETIC_ARGUMENT_ERROR",
            "SURFACE_UNSUPPORTED",
            "AGENT_RESOLVED",
            "MODEL_UNRESOLVED",
            "WORKFLOW_RESOLVED",
            "WORKFLOW_INVALID_FOR_AGENT",
            "SPAWN_DEPTH_EXCEEDED",
            "NO_TERMINALS_AVAILABLE",
            "SYNTHETIC_PIPELINE_ERROR",
        ]
        .map(Some)
    );
    assert_eq!(items[7]["level"], "warning");
    assert_eq!(
        result["workflow_evaluation"],
        json!({
            "valid": false,
            "items": [items[8]],
            "workflow_name": "synthetic-pipeline",
            "step_trace": [],
            "lifecycle_path": [],
            "variables_declared": []
        })
    );
}
