//! Dormant composition of the Agents dry-run response.

use gobby_agents::spawn_capability_facts::SpawnCatalogFacts;
use gobby_agents::spawn_evaluation::{
    SpawnDiagnostic, SpawnEvaluationInput, SpawnWorkflowEvaluation,
};
use gobby_agents::spawn_launch_model::LaunchFallback;
use gobby_projects::projects::model_policy::{ProjectModelPolicy, ProjectModelPolicyError};
use serde_json::{Number, Value};

pub struct SpawnPreviewInput<'a> {
    pub agent_name: &'a str,
    pub explicit_provider: Option<&'a str>,
    pub explicit_model: Option<&'a str>,
    pub parent_source: Option<&'a str>,
    pub agent: Option<SpawnPreviewAgent<'a>>,
}

pub struct SpawnPreviewAgent<'a> {
    pub name: &'a str,
    pub supports_spawn: bool,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub reasoning_required: bool,
    pub fallbacks: &'a [LaunchFallback<'a>],
    pub checkout_mode: &'a str,
    pub timeout: Number,
    pub workflow: Option<SpawnWorkflowEvaluation<'a>>,
    pub branch_name: Option<&'a str>,
    pub isolation_diagnostics: Vec<SpawnDiagnostic<'a>>,
    pub depth: Option<Result<&'a str, &'a str>>,
    pub terminal_available: bool,
}

pub async fn evaluate_spawn_preview<'a>(
    input: SpawnPreviewInput<'a>,
    _policy: Result<&ProjectModelPolicy, ProjectModelPolicyError>,
    _catalog: impl AsyncFnMut(&str, &str) -> SpawnCatalogFacts<'a>,
) -> Value {
    gobby_agents::spawn_evaluation::evaluate_spawn(SpawnEvaluationInput {
        agent_name: input.agent_name,
        argument_diagnostics: Vec::new(),
        agent: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_agents::spawn_model_compatibility::TargetCatalogMatch;
    use gobby_projects::projects::model_policy::{ProjectModelChoice, ProjectModelDefault};
    use serde_json::json;

    fn input() -> SpawnPreviewInput<'static> {
        SpawnPreviewInput {
            agent_name: "preview-fixture",
            explicit_provider: None,
            explicit_model: None,
            parent_source: Some("claude"),
            agent: Some(SpawnPreviewAgent {
                name: "preview-fixture",
                supports_spawn: true,
                provider: Some("claude"),
                model: Some("definition-model"),
                reasoning_effort: None,
                reasoning_required: false,
                fallbacks: &[],
                checkout_mode: "none",
                timeout: 60.into(),
                workflow: None,
                branch_name: None,
                isolation_diagnostics: Vec::new(),
                depth: None,
                terminal_available: true,
            }),
        }
    }

    async fn unknown_catalog(_: &str, _: &str) -> SpawnCatalogFacts<'static> {
        SpawnCatalogFacts {
            target: TargetCatalogMatch::Unknown,
            matched_model: None,
            serving_providers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn project_choice_and_ordered_fallbacks_match_python_answer() {
        let mut policy = ProjectModelPolicy::default();
        policy.defaults.insert(
            "preview-fixture".into(),
            ProjectModelDefault {
                primary: ProjectModelChoice {
                    provider: "codex".into(),
                    model: "policy-model".into(),
                    reasoning_effort: Some("high".into()),
                },
                fallbacks: vec![
                    ProjectModelChoice {
                        provider: "claude".into(),
                        model: "fallback-one".into(),
                        reasoning_effort: None,
                    },
                    ProjectModelChoice {
                        provider: "grok".into(),
                        model: "fallback-two".into(),
                        reasoning_effort: Some("low".into()),
                    },
                ],
            },
        );
        let result = evaluate_spawn_preview(input(), Ok(&policy), unknown_catalog).await;
        assert_eq!(
            result,
            json!({
                "can_spawn": true,
                "agent_name": "preview-fixture", "agent_found": true,
                "effective_workflow": null, "effective_checkout_mode": "none", "effective_provider": "codex",
                "branch_name": null, "workflow_evaluation": null,
                "items": [
                    {"layer": "agent", "level": "info", "code": "AGENT_RESOLVED", "message": "Agent 'preview-fixture' found: provider=codex, checkout_mode=none",
                     "detail": {"provider": "codex", "checkout_mode": "none", "model": "definition-model", "timeout": 60}},
                    {"layer": "model", "level": "info", "code": "MODEL_RESOLVED", "message": "Model resolved to 'policy-model' for provider codex",
                     "detail": {"model": "policy-model", "reasoning_effort": "high", "fallbacks": [
                        {"provider": "claude", "model": "fallback-one", "reasoning_effort": "high"},
                        {"provider": "grok", "model": "fallback-two", "reasoning_effort": "low"}
                     ]}},
                    {"layer": "workflow_resolution", "level": "info", "code": "NO_WORKFLOW", "message": "No workflow configured — agent will run without workflow enforcement"},
                    {"layer": "runtime", "level": "info", "code": "TERMINALS_AVAILABLE", "message": "Native terminal runtime is configured"}
                ]
            })
        );
    }

    #[tokio::test]
    async fn missing_definition_stops_before_model_and_runtime() {
        let mut request = input();
        request.agent = None;
        let result =
            evaluate_spawn_preview(request, Ok(&ProjectModelPolicy::default()), unknown_catalog)
                .await;
        assert_eq!(
            result,
            json!({
                "can_spawn": false, "agent_name": "preview-fixture", "agent_found": false,
                "effective_workflow": null, "effective_checkout_mode": null, "effective_provider": null,
                "branch_name": null, "workflow_evaluation": null,
                "items": [{"layer": "agent", "level": "error", "code": "AGENT_NOT_FOUND", "message": "Agent definition 'preview-fixture' not found"}]
            })
        );
    }

    #[tokio::test]
    async fn unreadable_policy_refuses_before_model_resolution() {
        let result = evaluate_spawn_preview(
            input(),
            Err(ProjectModelPolicyError::InvalidPolicy),
            unknown_catalog,
        )
        .await;
        assert_eq!(result["can_spawn"], false);
        assert_eq!(result["effective_provider"], "claude");
        assert_eq!(result["items"][0]["code"], "PROJECT_POLICY_UNREADABLE");
        assert_eq!(result["items"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn explicit_model_without_provider_does_not_inherit() {
        let mut request = input();
        request.explicit_model = Some("explicit-model");
        let result =
            evaluate_spawn_preview(request, Ok(&ProjectModelPolicy::default()), unknown_catalog)
                .await;
        assert_eq!(result["can_spawn"], false);
        assert!(result["effective_provider"].is_null());
        assert_eq!(result["items"][0]["code"], "PROVIDER_REQUIRED_FOR_MODEL");
        assert_eq!(result["items"][0]["detail"]["model"], "explicit-model");
        assert_eq!(result["items"][1]["code"], "AGENT_RESOLVED");
    }

    #[tokio::test]
    async fn incompatible_explicit_model_reports_argument_then_model_refusal() {
        let mut request = input();
        request.explicit_provider = Some("codex");
        request.explicit_model = Some("peer-model");
        let result = evaluate_spawn_preview(
            request,
            Ok(&ProjectModelPolicy::default()),
            async |provider, model| {
                assert_eq!((provider, model), ("codex", "peer-model"));
                SpawnCatalogFacts {
                    target: TargetCatalogMatch::AuthoritativeMiss,
                    matched_model: None,
                    serving_providers: vec!["claude"],
                }
            },
        )
        .await;
        assert_eq!(result["can_spawn"], false);
        assert_eq!(result["items"][0]["code"], "INCOMPATIBLE_MODEL_PROVIDER");
        assert_eq!(
            result["items"][0]["detail"]["compatible_providers"],
            json!(["claude"])
        );
        assert_eq!(result["items"][2]["code"], "MODEL_UNRESOLVED");
        assert_eq!(result["items"][0]["message"], result["items"][2]["message"]);
    }
}
