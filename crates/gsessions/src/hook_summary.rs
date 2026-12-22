//! The summary a hook asks for on a session it may mutate: the persisted generation, run only
//! for a caller whose scope owns the row and only on the row's home machine.

use serde_json::Value;
use uuid::Uuid;

use crate::family::SessionServices;
use crate::hook_rows::HookMutationScope;
use crate::summaries::{SESSION_CHANGED, SummaryDeps, run_core};
use crate::transcript_store::literal_row;

/// What a hook's summary request did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookSummaryOutcome {
    /// The row holds a valid summary of its current source: this call's guarded write stored
    /// it, or the row already held it when this call read it in scope. In that second case
    /// nothing is written, so ownership is the one checked at the read; the only mutation
    /// left, the failure-record clear, applies only while the row still names the same
    /// machine and project.
    Stored,
    /// The row is unknown, outside the caller's scope or homed on another machine, or the
    /// guarded write found it changed (its scope included) since it was read; nothing was
    /// written.
    Refused,
    /// No summary model or transcript service is bound; nothing was read.
    Unavailable,
    /// The generation finished without a valid summary; nothing was written.
    Invalid,
    /// The row could not be read or the generation failed.
    Failed,
}

impl SessionServices {
    /// Generates and stores the summary of `session_id` for a hook acting in `scope`.
    ///
    /// The row is refused unless it lies in `scope` and names this machine as its home, before
    /// any transcript read or model call. The generation joins only a flight that read the row
    /// under the same machine and project, and its guarded writes apply only while the row
    /// still names them.
    pub async fn generate_hook_summary(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
    ) -> HookSummaryOutcome {
        self.hook_summary(session_id, scope, false).await
    }

    /// Generate a hook summary within the caller's future, without starting a shared flight.
    pub async fn generate_owned_hook_summary(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
    ) -> HookSummaryOutcome {
        self.hook_summary(session_id, scope, true).await
    }

    async fn hook_summary(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
        owned: bool,
    ) -> HookSummaryOutcome {
        let session = match literal_row(self.pool(), session_id).await {
            Ok(Some(session)) => session,
            Ok(None) => return HookSummaryOutcome::Refused,
            Err(_) => return HookSummaryOutcome::Failed,
        };
        if !scope.matches(&session) || self.local_machine() != Some(session.machine_id) {
            return HookSummaryOutcome::Refused;
        }
        let (Some(model), Some(transcripts)) = (self.summary_model(), self.transcripts()) else {
            return HookSummaryOutcome::Unavailable;
        };
        let deps = SummaryDeps {
            pool: self.pool_handle(),
            transcripts: Some(transcripts),
            config: self.config_epoch(),
            model,
            sink: self.sink(),
            persist: true,
        };
        let generated = if owned {
            run_core(&deps, &session).await
        } else {
            let join = self.summary_join();
            self.summary_flights()
                .generate(deps, session, join.as_deref())
                .await
        };
        let Ok(core) = generated else {
            return HookSummaryOutcome::Failed;
        };
        let changed = core.result.get("generation_error").and_then(Value::as_str);
        if changed == Some(SESSION_CHANGED) {
            HookSummaryOutcome::Refused
        } else if core.result.get("success") == Some(&Value::Bool(true)) {
            HookSummaryOutcome::Stored
        } else {
            HookSummaryOutcome::Invalid
        }
    }
}
