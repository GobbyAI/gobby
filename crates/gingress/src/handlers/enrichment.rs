//! Response metadata enrichment, the metadata half of Python's `EventEnricher`.
//!
//! Dormant: nothing in production constructs it yet. The workflow-context merge
//! and inter-session message piggyback halves of the Python enricher are not
//! ported here.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{ContextPart, HookEvent, HookEventType, HookResponse};
use serde_json::{Value, json};

use crate::envelope::truthy;
use crate::pipeline::{DispatchError, ordering::ResponseObservers};

/// Terminal context copied from the event when present.
const TERMINAL_CONTEXT_KEYS: [&str; 3] = [
    "terminal_term_program",
    "terminal_tty",
    "terminal_parent_pid",
];

/// Reads a session's project-qualified reference when the session has a sequence number.
pub trait SessionRefRead: Send + Sync {
    fn session_ref<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<String>>;
}

/// Copies session identity into hook responses for adapter injection.
pub struct ResponseEnricher<'a> {
    refs: &'a dyn SessionRefRead,
    /// `<platform session>:<source>` keys whose first context-building hook has passed.
    injected: Mutex<HashSet<String>>,
}

impl<'a> ResponseEnricher<'a> {
    pub fn new(refs: &'a dyn SessionRefRead) -> Self {
        Self {
            refs,
            injected: Mutex::default(),
        }
    }
}

impl ResponseObservers for ResponseEnricher<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let metadata = &mut response.metadata;
            if let Some(platform) = event
                .metadata
                .get("_platform_session_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                metadata.insert("session_id".into(), json!(platform));
                if let Some(reference) = self.refs.session_ref(platform).await {
                    metadata.insert("session_ref".into(), json!(reference));
                }
                // Adapters inject full identity only on a session's first
                // context-building hook from each source.
                let key = format!("{platform}:{}", event.source.as_str());
                let eligible = matches!(
                    event.event_type,
                    HookEventType::SessionStart | HookEventType::BeforeAgent
                );
                let mut injected = self.injected.lock().unwrap_or_else(PoisonError::into_inner);
                let first = eligible && injected.insert(key.clone());
                if event.event_type == HookEventType::SessionEnd {
                    injected.remove(&key);
                }
                metadata.insert("_first_hook_for_session".into(), json!(first));
            }
            if !event.session_id.is_empty() {
                metadata.insert("external_id".into(), json!(event.session_id));
            }
            for (key, value) in [
                ("machine_id", &event.machine_id),
                ("project_id", &event.project_id),
            ] {
                if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                    metadata.insert(key.into(), json!(value));
                }
            }
            for key in TERMINAL_CONTEXT_KEYS {
                if let Some(value) = event.metadata.get(key).filter(|value| truthy(value)) {
                    metadata.insert(key.into(), value.clone());
                }
            }
            Ok(())
        })
    }

    /// Broadcasting belongs to the outer response observer.
    fn broadcast<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
