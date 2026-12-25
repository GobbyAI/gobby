//! What a rendered answer still goes through: a person's decision, the end of a question its
//! tool call settled, and the hook feed.

use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AnswerHold, InteractionAuthority};
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, BoundSession, bind_lookup_row};
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::failed;
use super::lanes::{HoldInput, Lanes};
use super::steps::Translator;

/// The hold-open lane over one delivery's bound session.
pub(super) struct LaneHold {
    pub lanes: Arc<Lanes>,
    pub scope: EpochScope,
    pub row: SessionRow,
    pub translator: Arc<Translator>,
    pub authority: Option<InteractionAuthority>,
    pub write_timeout: std::time::Duration,
}

impl AnswerHold for LaneHold {
    fn hold<'a>(
        &'a self,
        response: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<Map<String, Value>>, AdapterExecutionError>> {
        Box::pin(async move {
            let envelope = &self.translator.envelope;
            let payload = json!({"input_data": envelope.input_data});
            // The lane takes no error from a translation, so a failed one is kept here.
            let unrendered = Mutex::new(None);
            let held = self
                .lanes
                .hold_open()
                .hold(HoldInput {
                    scope: &self.scope,
                    session: Some(&self.row),
                    hook_type: &envelope.hook_type,
                    source: &envelope.source,
                    payload: &payload,
                    result: response,
                    authority: self.authority.as_ref(),
                    write_timeout: self.write_timeout,
                    translate: &|answer| {
                        self.translator
                            .render_answer(answer)
                            .unwrap_or_else(|error| {
                                *unrendered.lock().unwrap_or_else(PoisonError::into_inner) =
                                    Some(error);
                                Map::new()
                            })
                    },
                })
                .await
                .map_err(|_| failed("the answer could not be held"))?;
            match unrendered
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
            {
                Some(error) => Err(error),
                None => Ok(held),
            }
        })
    }
}

/// `row` as the session admitted for this delivery, or `None` when another machine owns it.
/// The event keeps the metadata the dispatcher gave it.
pub(super) fn bound_session(
    scope: EpochScope,
    hub: Uuid,
    row: Option<&SessionRow>,
    event: &HookEvent,
) -> Option<BoundSession> {
    let binding = row.map(|row| BindingRow {
        id: row.id.to_string(),
        machine_id: Some(row.machine_id.to_string()),
        project_id: row.project_id.to_string(),
        source: row.source.clone(),
        external_id: row.external_id.clone(),
        session_type: row.session_type.clone(),
        terminal_context: row.terminal_context.clone(),
    });
    bind_lookup_row(
        &mut event.clone(),
        scope,
        &hub.to_string(),
        binding,
        BindingOrigin::Ordinary,
    )
}

/// Sends a hook that ran to its end to the feed, within its session's admission.
pub(super) async fn broadcast(
    lanes: &Lanes,
    scope: EpochScope,
    hub: Uuid,
    row: Option<&SessionRow>,
    event: &HookEvent,
    exported: &HookResponse,
) {
    let bound = bound_session(scope, hub, row, event);
    lanes
        .broadcast()
        .broadcast(&scope, bound.as_ref().zip(row), event, exported)
        .await;
}
