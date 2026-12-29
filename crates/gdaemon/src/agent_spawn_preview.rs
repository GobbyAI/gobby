//! Composition of the Agents dry-run response from read-only spawn facts.

use gobby_agents::spawn_capability_facts::{SpawnCatalogFacts, read_spawn_catalog_facts};
use gobby_agents::spawn_evaluation::{
    DiagnosticLevel, LaunchModelEvaluation, LaunchModelFallback, ResolvedSpawnEvaluation,
    SpawnDiagnostic, SpawnEvaluationInput, SpawnWorkflowEvaluation, evaluate_spawn,
};
use gobby_agents::spawn_launch_model::{
    LaunchChainError, LaunchChainInput, LaunchFallback, LaunchModelAgent, LaunchModelError,
    LaunchModelInput, LaunchModelPolicy, LaunchReasoning, agent_provider_for_spawn,
    build_launch_model_chain, launch_reasoning_request, select_launch_model,
};
use gobby_agents::spawn_model_compatibility::{
    ModelCapabilityFacts, SpawnModelIncompatibility, check_spawn_model_compatibility,
};
use gobby_agents::spawn_provider::{SpawnProviderInput, resolve_spawn_provider};
use gobby_agents::spawn_reasoning::{
    CatalogReasoning, MetadataReasoning, SpawnReasoningInput, resolve_spawn_reasoning,
};
use gobby_ai::providers::capabilities::{
    CapabilityCoordinator, ProviderCatalogReadError, ReasoningSupport,
};
use gobby_ai::providers::model_metadata::{ReasoningMetadata, read_reasoning_metadata};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_projects::projects::model_policy::{
    ProjectModelChoice, ProjectModelDefault, ProjectModelPolicy, ProjectModelPolicyError,
    read_model_policy,
};
use gobby_runtime::pystr::{repr, strip};
use serde_json::{Number, Value, json};
use uuid::Uuid;

pub(crate) const SPAWN_PROVIDERS: &[&str] = &["agy", "claude", "codex", "droid", "grok"];

/// The request and facts collected after project and parent resolution.
pub struct SpawnPreviewInput<'a> {
    pub agent_name: &'a str,
    pub explicit_provider: Option<&'a str>,
    pub explicit_model: Option<&'a str>,
    pub parent_source: Option<&'a str>,
    pub agent: Option<SpawnPreviewAgent<'a>>,
}

/// Definition settings and read-only workflow, isolation and runtime observations.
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

/// Evaluate using the installed policy and persisted provider catalogs. The caller
/// supplies the admitted scope and remaining observations. A refused model gets one
/// new collection from `capabilities` before the refusal stands.
pub async fn read_spawn_preview(
    pool: &Pool,
    capabilities: Option<&CapabilityCoordinator>,
    project_id: Option<Uuid>,
    input: SpawnPreviewInput<'_>,
) -> Result<Value, ProviderCatalogReadError> {
    let policy = if input.agent.is_some() {
        read_model_policy(pool, project_id).await
    } else {
        Ok(ProjectModelPolicy::default())
    };
    evaluate_spawn_preview(input, policy.as_ref(), HubReaders { pool, capabilities }).await
}

/// Catalog facts for one model, read again when a refusal caused a new collection.
pub(crate) struct ModelCatalog {
    pub(crate) initial: SpawnCatalogFacts<'static>,
    pub(crate) refreshed: Option<SpawnCatalogFacts<'static>>,
}

impl ModelCatalog {
    pub(crate) fn check<'a>(
        &'a self,
        provider: &'a str,
        model: &'a str,
    ) -> Result<(), SpawnModelIncompatibility<'a>> {
        check_spawn_model_compatibility(
            provider,
            Some(model),
            capability_facts(&self.initial),
            self.refreshed.as_ref().map(capability_facts),
        )
    }

    fn current(&self) -> &SpawnCatalogFacts<'static> {
        self.refreshed.as_ref().unwrap_or(&self.initial)
    }
}

fn capability_facts<'a>(facts: &'a SpawnCatalogFacts<'static>) -> ModelCapabilityFacts<'a> {
    ModelCapabilityFacts {
        target: facts.target,
        serving_providers: &facts.serving_providers,
    }
}

trait PreviewReaders: Send {
    fn catalog<'a>(
        &'a mut self,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<SpawnCatalogFacts<'static>, ProviderCatalogReadError>>;

    fn metadata<'a>(
        &'a mut self,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<Option<ReasoningMetadata>, ProviderCatalogReadError>>;

    /// Collect the provider's catalog again. Returns whether a collection ran.
    fn recollect<'a>(&'a mut self, provider: &'a str) -> BoxFut<'a, bool>;
}

struct HubReaders<'a> {
    pool: &'a Pool,
    capabilities: Option<&'a CapabilityCoordinator>,
}

impl PreviewReaders for HubReaders<'_> {
    fn catalog<'a>(
        &'a mut self,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<SpawnCatalogFacts<'static>, ProviderCatalogReadError>> {
        Box::pin(read_spawn_catalog_facts(
            self.pool,
            provider,
            model,
            SPAWN_PROVIDERS,
        ))
    }

    fn metadata<'a>(
        &'a mut self,
        provider: &'a str,
        model: &'a str,
    ) -> BoxFut<'a, Result<Option<ReasoningMetadata>, ProviderCatalogReadError>> {
        Box::pin(read_reasoning_metadata(self.pool, provider, model))
    }

    fn recollect<'a>(&'a mut self, provider: &'a str) -> BoxFut<'a, bool> {
        let capabilities = self.capabilities;
        Box::pin(async move {
            match capabilities {
                Some(capabilities) => capabilities.refresh_provider(provider).await,
                None => false,
            }
        })
    }
}

async fn read_model_catalog(
    provider: &str,
    model: &str,
    readers: &mut impl PreviewReaders,
) -> Result<ModelCatalog, ProviderCatalogReadError> {
    let mut catalog = ModelCatalog {
        initial: readers.catalog(provider, model).await?,
        refreshed: None,
    };
    if catalog.check(provider, model).is_err() && readers.recollect(provider).await {
        catalog.refreshed = Some(readers.catalog(provider, model).await?);
    }
    Ok(catalog)
}

async fn evaluate_spawn_preview(
    input: SpawnPreviewInput<'_>,
    policy: Result<&ProjectModelPolicy, &ProjectModelPolicyError>,
    mut readers: impl PreviewReaders,
) -> Result<Value, ProviderCatalogReadError> {
    let requested = input.explicit_model.map(strip);
    let explicit_provider = resolve_spawn_provider(SpawnProviderInput {
        explicit_provider: input.explicit_provider.map(strip),
        ..Default::default()
    })
    .ok();
    let supplied = requested.filter(|model| {
        !(model.is_empty()
            || model.eq_ignore_ascii_case("inherit")
            || model.starts_with('<') && model.ends_with('>'))
    });
    // Keep the argument diagnostics ahead of agent lookup, including a missing definition.
    let argument_error = if let Some(model) = supplied {
        if let Some(provider) = explicit_provider.as_deref() {
            if matches!(model, "local" | "endpoint") || model.starts_with("endpoint:") {
                None
            } else {
                let catalog = read_model_catalog(provider, model, &mut readers).await?;
                catalog.check(provider, model).err().map(|failure| {
                    (
                        "INCOMPATIBLE_MODEL_PROVIDER",
                        incompatibility_message(&failure),
                        incompatibility_detail(&failure),
                    )
                })
            }
        } else {
            let message = format!(
                "spawn_agent requires an explicit provider when model is supplied; got model={} with no provider. Pass provider with model so the pair is not bound to an agent definition or session default.",
                repr(model),
            );
            Some((
                "PROVIDER_REQUIRED_FOR_MODEL",
                message,
                json!({
                    "error_code": "provider_required_for_model", "model": model
                }),
            ))
        }
    } else {
        None
    };
    let arguments = argument_error
        .as_ref()
        .map(|(code, message, detail)| argument(code, message, detail.clone()))
        .into_iter()
        .collect();
    let Some(agent) = input.agent else {
        return Ok(evaluate_spawn(SpawnEvaluationInput {
            agent_name: input.agent_name,
            argument_diagnostics: arguments,
            agent: None,
        }));
    };

    let policy_error = policy.as_ref().err().map(|error| match error {
        ProjectModelPolicyError::InvalidPolicy => {
            "project_policy cannot be read: its installed writers conflict or are malformed"
        }
        ProjectModelPolicyError::Unavailable => "project policy is unavailable",
        ProjectModelPolicyError::InvalidModelDefaults(message) => message.as_str(),
    });
    let policy = policy.ok();
    let defaults = policy.and_then(|policy| policy.defaults.get(agent.name));
    let launch_agent = LaunchModelAgent {
        name: agent.name,
        provider: agent.provider.map(strip),
        model: agent.model.map(strip),
        policy: defaults.map(|entry| LaunchModelPolicy {
            provider: &entry.primary.provider,
            model: &entry.primary.model,
        }),
    };
    // The Python preview suppresses inherited provider resolution for any nonblank
    // model argument other than "inherit", even a placeholder the launch resolver skips.
    let (provider, provider_error) = if requested
        .is_some_and(|model| !model.is_empty() && !model.eq_ignore_ascii_case("inherit"))
    {
        (explicit_provider, None)
    } else {
        match resolve_spawn_provider(SpawnProviderInput {
            explicit_provider: input.explicit_provider.map(strip),
            agent_provider: agent_provider_for_spawn(Some(launch_agent), supplied),
            parent_source: input.parent_source.map(strip),
            ..Default::default()
        }) {
            Ok(provider) => (Some(provider), None),
            Err(_) => (
                None,
                Some(
                    "Unable to resolve a provider for spawn_agent. Set the provider argument, configure a concrete provider on the agent definition, or configure a default provider for the spawning session.",
                ),
            ),
        }
    };
    let model = match (provider.as_deref(), policy) {
        (Some(provider), Some(policy)) => Some(
            preview_model(
                provider,
                supplied,
                launch_agent,
                &agent,
                defaults,
                policy,
                &mut readers,
            )
            .await?,
        ),
        _ => None,
    };
    let fallbacks = model
        .as_ref()
        .and_then(|model| model.as_ref().ok())
        .map(|model| {
            model
                .fallbacks
                .iter()
                .map(|choice| LaunchModelFallback {
                    provider: &choice.provider,
                    model: &choice.model,
                    reasoning_effort: choice.reasoning_effort.as_deref(),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let model = match model.as_ref() {
        Some(Ok(model)) => LaunchModelEvaluation::Resolved {
            model: &model.model,
            reasoning_effort: Some(&model.requested_effort),
            fallbacks: &fallbacks,
        },
        Some(Err(reason)) => LaunchModelEvaluation::Refused(reason),
        None => LaunchModelEvaluation::Skipped,
    };
    let surface_refusal = (!agent.supports_spawn).then(|| format!(
        "Agent {} does not support the 'spawn' surface; it runs only in an operator-opened pane via apply_agent_definition",
        repr(agent.name),
    ));
    Ok(evaluate_spawn(SpawnEvaluationInput {
        agent_name: input.agent_name,
        argument_diagnostics: arguments,
        agent: Some(ResolvedSpawnEvaluation {
            surface_refusal: surface_refusal.as_deref(),
            policy_error,
            provider_error,
            provider: provider.as_deref(),
            checkout_mode: agent.checkout_mode,
            definition_model: agent.model,
            timeout: agent.timeout,
            model,
            workflow: agent.workflow,
            branch_name: provider.as_ref().and(agent.branch_name),
            isolation_diagnostics: agent
                .isolation_diagnostics
                .into_iter()
                .filter(|item| {
                    provider.is_some()
                        || !matches!(item.code, "EXISTING_WORKTREE" | "EXISTING_CLONE")
                })
                .collect(),
            depth: agent.depth,
            terminal_available: agent.terminal_available,
        }),
    }))
}

fn argument<'a>(code: &'a str, message: &'a str, detail: Value) -> SpawnDiagnostic<'a> {
    SpawnDiagnostic {
        layer: "provider",
        level: DiagnosticLevel::Error,
        code,
        message,
        detail: match detail {
            Value::Object(detail) => detail,
            _ => Default::default(),
        },
    }
}

pub(crate) fn incompatibility_detail(failure: &SpawnModelIncompatibility<'_>) -> Value {
    let mut detail = json!({
        "error_code": "incompatible_model_provider",
        "model": failure.model,
        "provider": failure.provider,
    });
    if !failure.compatible_providers.is_empty() {
        detail["compatible_providers"] = json!(failure.compatible_providers);
    }
    detail
}

pub(crate) fn incompatibility_message(failure: &SpawnModelIncompatibility<'_>) -> String {
    let mut message = format!(
        "Model {} is not supported by provider {}.",
        repr(failure.model),
        repr(failure.provider)
    );
    if !failure.compatible_providers.is_empty() {
        message.push_str(" Providers that serve this model: ");
        message.push_str(&failure.compatible_providers.join(", "));
        message.push('.');
    }
    message
}

struct PreviewModel {
    model: String,
    requested_effort: String,
    fallbacks: Vec<ProjectModelChoice>,
}

async fn preview_model<'a>(
    provider: &'a str,
    explicit_model: Option<&'a str>,
    launch_agent: LaunchModelAgent<'a>,
    agent: &SpawnPreviewAgent<'a>,
    defaults: Option<&'a ProjectModelDefault>,
    policy: &'a ProjectModelPolicy,
    readers: &mut impl PreviewReaders,
) -> Result<Result<PreviewModel, String>, ProviderCatalogReadError> {
    let denylist: Vec<_> = policy.denylist.iter().map(String::as_str).collect();
    let primary = match select_launch_model(LaunchModelInput {
        provider,
        explicit_model,
        agent: Some(launch_agent),
        denylist: &denylist,
    }) {
        Ok(primary) => primary,
        Err(error) => return Ok(Err(selection_message(error, provider, agent.name))),
    };
    let catalog = read_model_catalog(provider, primary.model, readers).await?;
    if let Err(failure) = catalog.check(provider, primary.model) {
        return Ok(Err(incompatibility_message(&failure)));
    }
    let requested = launch_reasoning_request(
        &primary.source,
        LaunchReasoning {
            effort: None,
            required: None,
        },
        defaults.and_then(|entry| entry.primary.reasoning_effort.as_deref()),
        LaunchReasoning {
            effort: agent.reasoning_effort,
            required: Some(agent.reasoning_required),
        },
    );
    let requested_effort = requested.effort.unwrap_or("medium");
    let model = catalog.current().matched_model.as_ref();
    let supported_efforts = model
        .and_then(|model| model.supported_efforts.as_ref())
        .map(|efforts| efforts.iter().map(String::as_str).collect::<Vec<_>>());
    let catalog_reasoning = match model.map(|model| model.reasoning) {
        Some(ReasoningSupport::Unsupported) => CatalogReasoning::Unsupported,
        Some(ReasoningSupport::Known) => supported_efforts.as_deref().map_or(
            CatalogReasoning::Unknown,
            CatalogReasoning::SupportedEfforts,
        ),
        _ => CatalogReasoning::Unknown,
    };
    let transport_supports_effort = SPAWN_PROVIDERS.contains(&provider);
    let effort = strip(requested_effort);
    let metadata = if matches!(catalog_reasoning, CatalogReasoning::Unknown)
        && transport_supports_effort
        && !effort.is_empty()
        && (provider == "codex" || !effort.eq_ignore_ascii_case("auto"))
    {
        readers.metadata(provider, primary.model).await?
    } else {
        None
    };
    let metadata_efforts = metadata
        .as_ref()
        .and_then(|facts| facts.efforts.as_ref())
        .map(|efforts| efforts.iter().map(String::as_str).collect::<Vec<_>>());
    let metadata = match metadata.as_ref() {
        Some(facts) if facts.present == Some(true) => MetadataReasoning::Supported {
            mandatory: facts.mandatory,
            efforts: metadata_efforts.as_deref(),
        },
        Some(facts) if facts.present == Some(false) => MetadataReasoning::Unsupported,
        _ => MetadataReasoning::Unknown,
    };
    let reasoning = resolve_spawn_reasoning(SpawnReasoningInput {
        provider,
        model: Some(primary.model),
        requested_effort: Some(requested_effort),
        reasoning_required: requested.required.unwrap_or(false),
        transport_supports_effort,
        catalog_default_effort: model.and_then(|model| model.default_effort.as_deref()),
        catalog: catalog_reasoning,
        metadata,
    });
    let policy_fallbacks: Vec<_> = defaults
        .into_iter()
        .flat_map(|entry| &entry.fallbacks)
        .map(|choice| LaunchFallback {
            provider: &choice.provider,
            model: &choice.model,
            effort: choice.reasoning_effort.as_deref(),
        })
        .collect();
    let model = primary.model;
    let chain = build_launch_model_chain(LaunchChainInput {
        provider,
        primary,
        requested_effort,
        reasoning_required: reasoning.reasoning_required,
        effective_effort: reasoning.effective_effort.as_deref(),
        policy_fallbacks: &policy_fallbacks,
        definition_fallbacks: agent.fallbacks,
        denylist: &denylist,
    });
    Ok(match chain {
        Ok(chain) => Ok(PreviewModel {
            model: model.to_owned(),
            requested_effort: requested_effort.to_owned(),
            fallbacks: chain
                .into_iter()
                .skip(1)
                .map(|choice| ProjectModelChoice {
                    provider: choice.provider.to_owned(),
                    model: choice.model.to_owned(),
                    reasoning_effort: Some(choice.effort.to_owned()),
                })
                .collect(),
        }),
        Err(LaunchChainError::RequiredReasoningUnavailable) => Err(reasoning
            .message
            .unwrap_or_else(|| "Requested reasoning is not supported".to_owned())),
        Err(LaunchChainError::FallbackModelDenied { model }) => Err(format!(
            "Fallback model {} for agent {} is on the default_model_denylist. Remove it from the agent's map entry.",
            repr(model),
            repr(agent.name),
        )),
    })
}

fn selection_message(error: LaunchModelError<'_>, provider: &str, agent: &str) -> String {
    let agent = repr(agent);
    match error {
        LaunchModelError::UnpinnedDefaultAgent => "The default agent has no model by design. Pass provider=, model= and reasoning_effort= on the spawn; an unpinned spawn of default is refused.".to_owned(),
        LaunchModelError::ModelRequired => format!(
            "No model for the {provider} launch of agent {agent}. Pass model= on the spawn, add an agent_model_defaults entry for it in project policy, or set model: on the agent definition. A launch without a model would run the CLI's default model, so it is refused."
        ),
        LaunchModelError::DefaultModelDenied { model } => format!(
            "Model {} is on the default_model_denylist, so it cannot be the default for the {provider} launch of agent {agent}. Pass model= on the spawn to run it explicitly.",
            repr(model),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_agents::spawn_capability_facts::SpawnCatalogModel;
    use gobby_agents::spawn_evaluation::{PipelineEvaluation, WorkflowValidation};
    use gobby_agents::spawn_model_compatibility::TargetCatalogMatch;
    use gobby_ai::providers::capabilities::CatalogMatchKind;

    struct FixtureReaders<C, M> {
        catalog: C,
        metadata: M,
    }

    impl<C, M> PreviewReaders for FixtureReaders<C, M>
    where
        C: FnMut(&str, &str) -> SpawnCatalogFacts<'static> + Send,
        M: FnMut(&str, &str) -> Option<ReasoningMetadata> + Send,
    {
        fn catalog<'a>(
            &'a mut self,
            provider: &'a str,
            model: &'a str,
        ) -> BoxFut<'a, Result<SpawnCatalogFacts<'static>, ProviderCatalogReadError>> {
            Box::pin(std::future::ready(Ok((self.catalog)(provider, model))))
        }

        fn metadata<'a>(
            &'a mut self,
            provider: &'a str,
            model: &'a str,
        ) -> BoxFut<'a, Result<Option<ReasoningMetadata>, ProviderCatalogReadError>> {
            Box::pin(std::future::ready(Ok((self.metadata)(provider, model))))
        }

        fn recollect<'a>(&'a mut self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(std::future::ready(false))
        }
    }

    async fn evaluate_spawn_preview(
        input: SpawnPreviewInput<'static>,
        policy: Result<&ProjectModelPolicy, ProjectModelPolicyError>,
        catalog: impl FnMut(&str, &str) -> SpawnCatalogFacts<'static> + Send,
    ) -> Value {
        super::evaluate_spawn_preview(
            input,
            policy.as_ref().copied(),
            FixtureReaders {
                catalog,
                metadata: |_: &str, _: &str| None,
            },
        )
        .await
        .expect("fixture catalog is readable")
    }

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

    fn unknown_catalog(_: &str, _: &str) -> SpawnCatalogFacts<'static> {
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
    async fn required_reasoning_refusal_preserves_workflow_isolation_and_runtime_fields() {
        let mut request = input();
        let agent = request.agent.as_mut().expect("fixture definition");
        agent.reasoning_required = true;
        agent.checkout_mode = "worktree";
        agent.branch_name = Some("preview-fixture-branch");
        agent.terminal_available = false;
        agent.depth = Some(Ok("Depth 1/5"));
        agent.workflow = Some(SpawnWorkflowEvaluation {
            name: "preview-fixture-pipeline",
            validation: WorkflowValidation::Valid,
            pipeline: Some(PipelineEvaluation {
                valid: true,
                workflow_name: Some("preview-fixture-pipeline"),
                items: Vec::new(),
                step_trace: vec![json!("fixture-step")],
                lifecycle_path: vec!["fixture-step".into()],
                variables_declared: vec!["fixture_variable".into()],
            }),
        });
        let answer = evaluate_spawn_preview(
            request,
            Ok(&ProjectModelPolicy::default()),
            |provider, model| {
                assert_eq!((provider, model), ("claude", "definition-model"));
                SpawnCatalogFacts {
                    target: TargetCatalogMatch::Served,
                    matched_model: Some(SpawnCatalogModel {
                        kind: CatalogMatchKind::Canonical,
                        canonical_model: model.to_owned(),
                        available: true,
                        reasoning: ReasoningSupport::Unsupported,
                        supported_efforts: None,
                        default_effort: None,
                    }),
                    serving_providers: Vec::new(),
                }
            },
        )
        .await;
        assert_eq!(
            answer,
            json!({
                "can_spawn": false, "agent_name": "preview-fixture", "agent_found": true,
                "effective_workflow": "preview-fixture-pipeline", "effective_checkout_mode": "worktree",
                "effective_provider": "claude", "branch_name": "preview-fixture-branch",
                "workflow_evaluation": {
                    "valid": true, "items": [], "workflow_name": "preview-fixture-pipeline",
                    "step_trace": ["fixture-step"], "lifecycle_path": ["fixture-step"],
                    "variables_declared": ["fixture_variable"]
                },
                "items": [
                    {"layer":"agent", "level":"info", "code":"AGENT_RESOLVED", "message":"Agent 'preview-fixture' found: provider=claude, checkout_mode=worktree",
                     "detail":{"provider":"claude","checkout_mode":"worktree","model":"definition-model","timeout":60}},
                    {"layer":"model", "level":"error", "code":"MODEL_UNRESOLVED",
                     "message":"Requested reasoning 'medium' is not supported for claude model 'definition-model': model does not support reasoning effort."},
                    {"layer":"workflow_resolution","level":"info","code":"WORKFLOW_RESOLVED","message":"Workflow resolved to 'preview-fixture-pipeline'",
                     "detail":{"workflow":"preview-fixture-pipeline"}},
                    {"layer":"runtime","level":"info","code":"SPAWN_DEPTH_OK","message":"Spawn depth check passed: Depth 1/5"},
                    {"layer":"runtime","level":"warning","code":"NO_TERMINALS_AVAILABLE","message":"Native terminal runtime is unavailable — agent may fail to spawn"}
                ]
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
    async fn model_metadata_refuses_required_reasoning_on_a_catalog_miss() {
        let mut request = input();
        let agent = request.agent.as_mut().expect("fixture definition");
        agent.reasoning_required = true;
        agent.reasoning_effort = Some("none");
        let policy = ProjectModelPolicy::default();
        let answer = super::evaluate_spawn_preview(
            request,
            Ok(&policy),
            FixtureReaders {
                catalog: unknown_catalog,
                metadata: |provider: &str, model: &str| {
                    assert_eq!((provider, model), ("claude", "definition-model"));
                    Some(ReasoningMetadata {
                        present: Some(true),
                        mandatory: true,
                        efforts: None,
                    })
                },
            },
        )
        .await
        .expect("fixture catalog is readable");
        assert_eq!(answer["can_spawn"], false);
        assert_eq!(
            answer["items"][1],
            json!({"layer":"model", "level":"error", "code":"MODEL_UNRESOLVED",
                   "message":"Requested reasoning 'none' is not supported for claude model 'definition-model': model requires reasoning."})
        );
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
            |provider, model| {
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
