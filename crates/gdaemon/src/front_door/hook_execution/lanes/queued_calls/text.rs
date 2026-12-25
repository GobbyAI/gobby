//! The text the queued rule calls inject (`format_discovery_result`, rule_evaluator.py:58-112)
//! and the record of the skills a session was already suggested (`dedup_skill_results`,
//! rule_evaluator.py:349-379).
//!
//! The record is read for the session the calls run as, never for one a call names (C1, C2). A
//! hook that calls as no session, or whose read failed, filters nothing and stages nothing, as
//! Python's failed read does.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::postgres_pool::Pool;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::rules::{CapturedResult, DiscoveryResults};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::injected_text::discovery_text;
use gobby_workflows::engine::observers::{HubObserverReads, ObserverRead};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::{Value, json};
use uuid::Uuid;

/// The skills already suggested to a session, set-appended on acknowledgment.
const SUGGESTED_SKILL_NAMES: &str = "suggested_skill_names";

/// One delivery's queued-result text and its suggestion record.
pub(super) struct QueuedText {
    /// The bound session and the names it was already suggested, committed or staged.
    record: Option<(Uuid, HashSet<String>)>,
    /// The names the suggestions of this queue staged, in order.
    staged: Mutex<Vec<String>>,
}

impl QueuedText {
    /// The record of `session`, seeded with what the pass already staged.
    pub(super) async fn read(
        pool: &Arc<Pool>,
        session: Option<Uuid>,
        staged: &StagedEffects,
    ) -> Self {
        let record = match session {
            None => None,
            Some(session) => {
                let reads = HubObserverReads::new(Arc::clone(pool));
                let committed = match reads
                    .variable_subset(session, &[SUGGESTED_SKILL_NAMES])
                    .await
                {
                    ObserverRead::Available(variables) => {
                        Some(names(variables.get(SUGGESTED_SKILL_NAMES)))
                    }
                    ObserverRead::Missing => Some(HashSet::new()),
                    ObserverRead::Unavailable | ObserverRead::Deadline => {
                        tracing::debug!(target: "gobby.hooks", "the suggestion record could not be read");
                        None
                    }
                };
                let pending = staged
                    .append_set_variables
                    .as_ref()
                    .and_then(|appends| appends.get(SUGGESTED_SKILL_NAMES));
                committed.map(|mut known| {
                    known.extend(names(pending));
                    (session, known)
                })
            }
        };
        Self {
            record,
            staged: Mutex::new(Vec::new()),
        }
    }

    /// What this queue's suggestions staged, for the bound session; empty without a record.
    pub(super) fn into_staged(self) -> StagedEffects {
        let names = self
            .staged
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        match self.record {
            Some((session, _)) if !names.is_empty() => StagedEffects {
                session_id: Some(json!(session.to_string())),
                append_set_variables: Some(json!({ SUGGESTED_SKILL_NAMES: names })),
                ..StagedEffects::default()
            },
            _ => StagedEffects::default(),
        }
    }

    fn known(&self) -> Result<&HashSet<String>, DispatchError> {
        self.record
            .as_ref()
            .map(|(_, known)| known)
            .ok_or(DispatchError::CallerScopeRefused)
    }
}

impl DiscoveryResults for QueuedText {
    /// The error names neither the result nor its text; no caller reads its kind.
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
        discovery_text(&result.tool, &result.result).map_err(|_| {
            tracing::warn!(
                target: "gobby.hooks",
                server = %result.server,
                tool = %result.tool,
                "queued tool result could not be formatted"
            );
            DispatchError::Rule(DriverError::InputUnavailable)
        })
    }

    /// The bound session's names; the session a call named is never read (C2).
    fn suggested_names(&self, _: &str) -> Result<HashSet<String>, DispatchError> {
        let staged = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(self.known()?.iter().chain(staged.iter()).cloned().collect())
    }

    fn stage_suggested_names(&self, _: &str, names: &[String]) -> Result<(), DispatchError> {
        self.known()?;
        let mut staged = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        for name in names {
            if !name.is_empty() && !staged.contains(name) {
                staged.push(name.clone());
            }
        }
        Ok(())
    }
}

/// `{str(value) for value in existing if str(value)}` for a list; anything else is empty.
fn names(value: Option<&Value>) -> HashSet<String> {
    let Some(Value::Array(values)) = value else {
        return HashSet::new();
    };
    values
        .iter()
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .filter(|name| !name.is_empty())
        .collect()
}
