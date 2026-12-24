//! The observation lane: the native observation ports a delivery's handlers read, and the
//! response observers the dispatch pass calls after a handled hook.

use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::handlers::enrichment::{ResponseEnricher, SessionRefRead};
use gobby_ingress::pipeline::ordering::ResponseObservers;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

use super::LaneHandles;
use crate::hook_handlers::composer::observation_ports::{NativeObservation, UsageBroadcast};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_start::response::native::SessionStartRuntime;

mod lifecycle;

pub use lifecycle::DoorLifecycle;

/// The lane's bound observation services, built once per door.
pub struct ObservationLane {
    pool: Arc<Pool>,
    usage: Box<dyn UsageBroadcast + Send>,
    observers: Box<dyn ResponseObservers + Send + Sync>,
}

impl ObservationLane {
    /// The observation ports for one admitted delivery, over the pieces the door builds for it.
    pub fn ports<'a>(
        &'a self,
        rows: &'a HookRows<'a>,
        status: &'a StatusSink,
        binding: Option<WakeBinding<'a>>,
        models: &'a dyn SessionStartRuntime,
    ) -> NativeObservation<'a> {
        NativeObservation {
            pool: &self.pool,
            rows,
            status,
            binding,
            models,
            usage: &*self.usage,
        }
    }

    /// The response observers. They enrich only: the WebSocket feed is the broadcast lane's.
    pub fn observers(&self) -> &(dyn ResponseObservers + Send + Sync) {
        &*self.observers
    }
}

pub(super) fn bind(handles: &LaneHandles) -> ObservationLane {
    ObservationLane {
        pool: Arc::clone(&handles.pool),
        usage: Box::new(HubUsage {
            pool: Arc::clone(&handles.pool),
            publisher: Arc::clone(&handles.publisher),
        }),
        observers: Box::new(ResponseEnricher::new(HubSessionRefs {
            pool: Arc::clone(&handles.pool),
        })),
    }
}

/// Publishes a session's stored usage once a hook has updated it. The hook path carries no
/// context occupancy, so those keys are present and null.
struct HubUsage {
    pool: Arc<Pool>,
    publisher: Arc<dyn FramePublisher>,
}

impl HubUsage {
    /// The frame for the bound session's row, or nothing when the row cannot be read.
    async fn frame(&self, binding: WakeBinding<'_>, reported: Option<&str>) -> Option<Value> {
        let client = self.pool.get().await.ok()?;
        let row = client
            .query_opt(
                "SELECT project_id, model, context_window, usage_input_tokens,
                        usage_output_tokens, usage_cache_creation_tokens, usage_cache_read_tokens
                 FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3",
                &[
                    &binding.session,
                    &binding.scope.machine_id,
                    &binding.scope.project_id,
                ],
            )
            .await
            .ok()??;
        let project: Uuid = row.try_get(0).ok()?;
        let stored: Option<String> = row.try_get(1).ok()?;
        let window: Option<i32> = row.try_get(2).ok()?;
        let total = |index: usize| -> Option<i64> {
            Some(row.try_get::<_, Option<i64>>(index).ok()?.unwrap_or(0))
        };
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false);
        Some(json!({
            "type": "session_usage_updated",
            "session_id": binding.session,
            "project_id": project,
            "model": reported.map(str::to_owned).or(stored),
            "context_window": window,
            "context_used_tokens": null,
            "context_usage_ratio": null,
            "context_usage_source": null,
            "context_usage_confidence": null,
            "last_prompt_input_tokens": null,
            "last_prompt_uncached_input_tokens": null,
            "last_prompt_cache_read_tokens": null,
            "last_prompt_cache_creation_tokens": null,
            "last_completion_output_tokens": null,
            "usage_input_tokens": total(3)?,
            "usage_output_tokens": total(4)?,
            "usage_cache_creation_tokens": total(5)?,
            "usage_cache_read_tokens": total(6)?,
            "updated_at": now,
            "timestamp": now,
        }))
    }
}

impl UsageBroadcast for HubUsage {
    fn publish<'a>(&'a self, binding: WakeBinding<'a>, model: Option<&'a str>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Some(frame) = self.frame(binding, model).await else {
                tracing::debug!(session = %binding.session, "Session usage row was not read");
                return;
            };
            // The frame is its own filter, so only explicit usage subscribers receive it.
            if self
                .publisher
                .publish_frames(&frame, vec![frame.to_string()])
                .is_err()
            {
                tracing::debug!(session = %binding.session, "Session usage frame was refused");
            }
        })
    }
}

/// Reads a session's `project#seq` reference by its id: the project name, or the project id
/// when the name is blank, and the sequence number. It reads nothing else from the row.
pub(in crate::front_door::hook_execution) struct HubSessionRefs {
    pub(in crate::front_door::hook_execution) pool: Arc<Pool>,
}

impl SessionRefRead for HubSessionRefs {
    fn session_ref<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let session = Uuid::parse_str(session_id).ok()?;
            let Ok(client) = self.pool.get().await else {
                tracing::debug!(%session, "Session reference read had no connection");
                return None;
            };
            let read = client
                .query_opt(
                    "SELECT s.project_id, p.name, s.seq_num FROM sessions s
                     LEFT JOIN projects p ON p.id = s.project_id WHERE s.id = $1",
                    &[&session],
                )
                .await;
            let Ok(row) = read else {
                tracing::debug!(%session, "Session reference read failed");
                return None;
            };
            let row = row?;
            let project: Uuid = row.try_get(0).ok()?;
            let name: Option<String> = row.try_get(1).ok()?;
            // A zero sequence number is no number, as Python's truthiness guard reads it.
            let seq = row
                .try_get::<_, Option<i32>>(2)
                .ok()?
                .filter(|seq| *seq != 0)?;
            // A blank project name falls back to the project id.
            let project = match name.as_deref().map(str::trim) {
                Some(name) if !name.is_empty() => name.to_owned(),
                _ => project.to_string(),
            };
            Some(format!("{project}#{seq}"))
        })
    }
}

#[cfg(test)]
#[path = "observation/tests.rs"]
mod tests;
