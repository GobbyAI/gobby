//! Response metadata enrichment, the metadata half of Python's `EventEnricher`.
//!
//! Dormant: nothing in production constructs it yet. The workflow-context merge
//! and inter-session message piggyback halves of the Python enricher are not
//! ported here.

use std::collections::HashSet;
use std::sync::Mutex;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};

use crate::pipeline::{DispatchError, ordering::ResponseObservers};

/// Reads a session's project-qualified reference when the session has a sequence number.
pub trait SessionRefRead: Send + Sync {
    fn session_ref<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<String>>;
}

/// Copies session identity into hook responses for adapter injection.
pub struct ResponseEnricher<'a> {
    refs: &'a dyn SessionRefRead,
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
        _event: &'a HookEvent,
        _response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        // RED stub: the seam compiles and writes nothing.
        let _ = (self.refs, &self.injected);
        Box::pin(async { Ok(()) })
    }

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
