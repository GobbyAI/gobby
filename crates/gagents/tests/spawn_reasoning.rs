use gobby_agents::spawn_reasoning::{
    CatalogReasoning, MetadataReasoning, SpawnReasoningInput, SpawnReasoningResolution,
    SpawnReasoningStatus, resolve_spawn_reasoning,
};

fn terminal_request<'a>(provider: &'a str, effort: &'a str) -> SpawnReasoningInput<'a> {
    SpawnReasoningInput {
        provider,
        model: Some("synthetic-model"),
        requested_effort: Some(effort),
        transport_supports_effort: true,
        ..Default::default()
    }
}

#[test]
fn absent_reasoning_clears_the_required_flag() {
    for requested_effort in [None, Some("  "), Some("\u{1c}\u{1f}")] {
        let result = resolve_spawn_reasoning(SpawnReasoningInput {
            requested_effort,
            reasoning_required: true,
            ..terminal_request("codex", "medium")
        });
        assert_eq!(
            result,
            SpawnReasoningResolution {
                requested_effort: None,
                effective_effort: None,
                reasoning_required: false,
                status: SpawnReasoningStatus::NotRequested,
                message: None,
            }
        );
    }
}

#[test]
fn ordinary_auto_omits_effort_even_without_transport_or_model_support() {
    let result = resolve_spawn_reasoning(SpawnReasoningInput {
        reasoning_required: true,
        transport_supports_effort: false,
        catalog: CatalogReasoning::Unsupported,
        ..terminal_request("claude", " AuTo ")
    });
    assert_eq!(
        result,
        SpawnReasoningResolution {
            requested_effort: Some("auto".into()),
            effective_effort: None,
            reasoning_required: true,
            status: SpawnReasoningStatus::Applied,
            message: None,
        }
    );
}

#[test]
fn codex_auto_uses_the_advertised_default_or_medium() {
    for (catalog_default_effort, effective) in [
        (Some(" HIGH "), "high"),
        (Some(" AUTO "), "medium"),
        (Some("  "), "medium"),
        (None, "medium"),
    ] {
        let result = resolve_spawn_reasoning(SpawnReasoningInput {
            catalog_default_effort,
            catalog: CatalogReasoning::SupportedEfforts(&["high", "medium"]),
            ..terminal_request("codex", " AUTO ")
        });
        assert_eq!(
            result,
            SpawnReasoningResolution {
                requested_effort: Some("auto".into()),
                effective_effort: Some(effective.into()),
                reasoning_required: false,
                status: SpawnReasoningStatus::Applied,
                message: None,
            }
        );
    }
}

#[test]
fn transport_rejection_reports_the_original_normalized_effort() {
    let result = resolve_spawn_reasoning(SpawnReasoningInput {
        transport_supports_effort: false,
        reasoning_required: true,
        ..terminal_request("synthetic-provider", " HIGH ")
    });
    assert_eq!(result, SpawnReasoningResolution {
        requested_effort: Some("high".into()),
        effective_effort: None,
        reasoning_required: true,
        status: SpawnReasoningStatus::UnsupportedProvider,
        message: Some("Requested reasoning 'high' was not applied because spawned-terminal reasoning is not wired for provider 'synthetic-provider'.".into()),
    });
}

#[test]
fn catalog_model_rejection_has_precedence_over_metadata() {
    let result = resolve_spawn_reasoning(SpawnReasoningInput {
        catalog: CatalogReasoning::Unsupported,
        metadata: MetadataReasoning::Supported {
            mandatory: false,
            efforts: None,
        },
        ..terminal_request("codex", "low")
    });
    assert_eq!(result.status, SpawnReasoningStatus::UnsupportedModel);
    assert_eq!(result.effective_effort, None);
    assert_eq!(
        result.message.as_deref(),
        Some(
            "Requested reasoning 'low' is not supported for codex model 'synthetic-model': model does not support reasoning effort."
        )
    );
}

#[test]
fn codex_auto_rejection_mentions_requested_and_resolved_efforts() {
    let result = resolve_spawn_reasoning(SpawnReasoningInput {
        model: None,
        catalog: CatalogReasoning::SupportedEfforts(&["high"]),
        ..terminal_request("codex", "auto")
    });
    assert_eq!(result.status, SpawnReasoningStatus::UnsupportedModel);
    assert_eq!(
        result.message.as_deref(),
        Some(
            "Requested reasoning 'auto' is not supported for codex: unsupported reasoning effort: medium."
        )
    );
}

#[test]
fn metadata_distinguishes_unverified_verified_and_rejected_effort() {
    let requested = " High ";
    let unresolved = resolve_spawn_reasoning(terminal_request("codex", requested));
    assert_eq!(unresolved.status, SpawnReasoningStatus::Unverified);
    assert_eq!(unresolved.effective_effort.as_deref(), Some("high"));
    let supported = MetadataReasoning::Supported {
        mandatory: true,
        efforts: Some(&["high"]),
    };
    let verified = resolve_spawn_reasoning(SpawnReasoningInput {
        metadata: supported,
        ..terminal_request("codex", requested)
    });
    assert_eq!(verified.status, SpawnReasoningStatus::Applied);
    assert_eq!(verified.effective_effort.as_deref(), Some("high"));
    for (effort, metadata, reason) in [
        ("none", supported, "model requires reasoning"),
        ("low", supported, "unsupported reasoning effort: low"),
        (
            "high",
            MetadataReasoning::Unsupported,
            "model does not support reasoning effort",
        ),
    ] {
        let result = resolve_spawn_reasoning(SpawnReasoningInput {
            metadata,
            ..terminal_request("codex", effort)
        });
        assert_eq!(result.status, SpawnReasoningStatus::UnsupportedModel);
        assert_eq!(result.effective_effort, None);
        assert_eq!(
            result.message,
            Some(format!(
                "Requested reasoning '{effort}' is not supported for codex model 'synthetic-model': {reason}."
            ))
        );
    }
}
