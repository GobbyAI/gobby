use serde_json::{Map, Value, json};

use super::{HookEventType, LifecycleContext, PassProject, PassRunner, State, truthy};
use crate::engine::facts::stop_analysis::{
    CACHE_KEY, CACHED_FAILURES, SHIRK, SHIRK_CONFIRMED, StopAnalysis, StopAnalysisUnavailable,
    TRANSCRIPT_BOUNDARY, analyze_stop,
};

pub(super) async fn supply(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    state: &mut State,
    facts: &mut Map<String, Value>,
) {
    if context.event.event_type != HookEventType::Stop {
        return;
    }
    let (Some(session_id), Some(host)) = (context.session_id, pass.stop_analysis_host()) else {
        return;
    };
    // hooks.py applies these exemptions to the post-observer state.
    if context.is_spawned_agent
        || truthy(state.get("is_spawned_agent"))
        || truthy(state.get("plan_mode"))
    {
        write_facts(facts, false, false, &[]);
        return;
    }
    let project_id = match context.project {
        PassProject::Project(id) => Some(id.to_string()),
        _ => None,
    };
    let analysis = analyze_stop(
        host.reads,
        &session_id.to_string(),
        &Value::Object(data.clone()),
        &state.vars,
        host.project_path,
        project_id.as_deref(),
        host.execution_home,
        host.boot_at,
    )
    .await;
    match analysis {
        StopAnalysis::Cached {
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
        } => {
            write_facts(facts, shirk, shirk_confirmed, &terminal_validation_failures);
        }
        StopAnalysis::Fresh {
            cache_key,
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
            boundary,
            releases,
        } => {
            state.set(CACHE_KEY, cache_key.into());
            state.set(SHIRK, shirk.into());
            state.set(SHIRK_CONFIRMED, shirk_confirmed.into());
            state.set(CACHED_FAILURES, json!(&terminal_validation_failures));
            if let Some(boundary) = boundary {
                state.set(TRANSCRIPT_BOUNDARY, json!(boundary));
            }
            if !releases.is_empty()
                && let Err(error) = pass.release_clean_ledger(&releases).await
            {
                tracing::warn!("Could not release stale clean ledger entries: {error:?}");
            }
            write_facts(facts, shirk, shirk_confirmed, &terminal_validation_failures);
        }
        StopAnalysis::Unavailable(reason) => {
            // Keep the fact names unknown so the rule pass applies its conservative policy. The
            // daemon log takes this target, not the crate's own.
            match reason {
                StopAnalysisUnavailable::MetadataReadRefused => {
                    tracing::warn!(
                        target: "gobby.workflows",
                        "Stop analysis project metadata read refused"
                    );
                }
                StopAnalysisUnavailable::InvalidDetectionField(field) => {
                    tracing::warn!(
                        target: "gobby.workflows",
                        field,
                        "Stop analysis validation settings are invalid"
                    );
                }
            }
        }
    }
}

fn write_facts(facts: &mut Map<String, Value>, shirk: bool, confirmed: bool, failures: &[String]) {
    facts.insert("found_work_shirk".into(), shirk.into());
    facts.insert("found_work_shirk_confirmed".into(), confirmed.into());
    facts.insert(
        "terminal_validation_failure".into(),
        json!(!failures.is_empty()),
    );
    facts.insert(
        "terminal_validation_failure_commands".into(),
        json!(failures),
    );
}
