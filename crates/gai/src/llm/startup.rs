//! The embedding check at daemon start (src/gobby/runner_lifecycle_subsystems.py:91–128). The AI
//! family's start hook calls `schedule` only when the native daemon owns startup; the check runs
//! on its own task, off the admission path.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use tokio::task::JoinHandle;

use crate::AiState;
use crate::registry::display_api_base;

use super::readiness::ensure_ready;

const FAMILY: &str = "ai";
const STEP: &str = "embedding_check";
const UNRESOLVED_KEY: &str = "embedding API key could not be resolved";

/// Starts the one embedding check of this startup. The step is recorded when the check ends;
/// the recorder's warning line for a failed step carries the same redacted outcome text.
pub fn schedule(ctx: &FamilyContext, state: Arc<AiState>) -> Option<JoinHandle<()>> {
    let recorder = ctx.startup();
    Some(tokio::spawn(async move {
        let Some(outcome) = check(&state).await else {
            return;
        };
        if let Some(recorder) = recorder {
            recorder.record_step(FAMILY, STEP, &outcome);
        }
    }))
}

/// The step outcome: `completed`, the readiness reason, or the generic unreachable text. `None`
/// when no API base is configured, where Python returns before reading the key or recording.
async fn check(state: &AiState) -> Option<String> {
    let config = state.config()?;
    let (_, api_base, _) = config.embedding_status_fields()?;
    if !api_base {
        return None;
    }
    let Ok(binding) = config.embedding_binding(state.secrets()).await else {
        return Some(UNRESOLVED_KEY.into());
    };
    let readiness = ensure_ready(state, &binding).await;
    if readiness.healthy {
        return Some("completed".into());
    }
    Some(readiness.reason.unwrap_or_else(|| {
        let base = binding.api_base.as_deref().unwrap_or_default().trim();
        format!("unreachable at {}", display_api_base(base))
    }))
}
