//! The help-prompt rule bypass (H24, py hooks/rule_evaluator.py `_defer_help_housekeeping`):
//! a help turn leaves pending work, stop gates included, for the next work turn.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, merge_variables_in};
use gobby_sessions::model::SessionRow;
use gobby_sessions::variables::full_layered_variables;
use gobby_workflows::engine::observers::{HubObserverReads, ObserverRead};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::super::RuleBypass;
use crate::hook_deferred_activation::agent_instructions::truthy;
use crate::hook_handlers::agent::is_help_prompt;

const PROMPT: &str = "_current_user_prompt";
const INJECTED: &str = "_agent_context_injected";
const REHYDRATE: &str = "_agent_context_rehydrate_pending";
const DEFERRED: &str = "_help_deferred_activation";

pub(super) struct HelpBypass {
    pool: Arc<Pool>,
    reads: HubObserverReads,
}

impl HelpBypass {
    pub(super) fn new(pool: Arc<Pool>) -> Self {
        Self {
            reads: HubObserverReads::new(Arc::clone(&pool)),
            pool,
        }
    }

    /// Records the help prompt. Help itself becomes transcript activity, so before the first
    /// injection it also keeps that injection pending for the first work turn.
    async fn defer(&self, session: Uuid, prompt: &str) -> Result<(), SessionVariableError> {
        self.pool
            .transaction(None, async |txn| {
                let variables = full_layered_variables(txn, session).await?;
                let mut updates =
                    Map::from_iter([(PROMPT.to_owned(), Value::String(prompt.to_owned()))]);
                if !truthy(variables.get(INJECTED)) {
                    updates.insert(REHYDRATE.to_owned(), Value::Bool(true));
                    updates.insert(DEFERRED.to_owned(), Value::Bool(true));
                }
                merge_variables_in(txn, session, &updates).await
            })
            .await
    }
}

impl RuleBypass for HelpBypass {
    /// A failed read or write runs the rule pass.
    fn bypass<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Option<&'a SessionRow>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match event.event_type {
                HookEventType::BeforeAgent => {
                    let Some(prompt) = event
                        .data
                        .get("prompt")
                        .and_then(Value::as_str)
                        .filter(|prompt| is_help_prompt(prompt))
                    else {
                        return false;
                    };
                    let Some(session) = session else {
                        return true;
                    };
                    let deferred = self.defer(session.id, prompt).await.is_ok();
                    if !deferred {
                        // The error can carry SQL or stored text, so it is left out.
                        tracing::warn!(
                            session_id = %session.id,
                            "Help prompt could not be recorded; running the rule pass"
                        );
                    }
                    deferred
                }
                HookEventType::Stop | HookEventType::AfterAgent => {
                    let Some(session) = session else {
                        return false;
                    };
                    match self.reads.variable_subset(session.id, &[PROMPT]).await {
                        ObserverRead::Available(variables) => variables
                            .get(PROMPT)
                            .and_then(Value::as_str)
                            .is_some_and(is_help_prompt),
                        _ => false,
                    }
                }
                _ => false,
            }
        })
    }
}
