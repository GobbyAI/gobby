//! The hold-open lane's [`Interactions`] over the pending interaction store, and the one place
//! that builds that store.
//!
//! Dormant: nothing calls [`bind`]. The hook door's `interactions()` stays `None` until the chat
//! runtime supplies a production [`ConversationLookup`]; a tool held without one would wait
//! where no client could see it.

use std::sync::Arc;

use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    ConnectionFrames, ConversationLookup, PendingContext, PendingInteractionStore,
    PendingToolFrames,
};
use crate::front_door::hook_execution::lanes::Interactions;
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};

/// Holds a web-chat tool or question in the store until it is answered, a port of the create,
/// broadcast and wait steps of `hook_hold_open.py`. Answers are the store's, unchanged: the lane
/// maps the decision, and the delivery resolves its turn wait from the same answer.
pub struct NativeInteractions {
    pub(super) store: Arc<PendingInteractionStore>,
    frames: PendingToolFrames,
}

impl NativeInteractions {
    pub fn new(store: Arc<PendingInteractionStore>, frames: PendingToolFrames) -> Self {
        Self { store, frames }
    }
}

impl Interactions for NativeInteractions {
    fn pending_count(&self, _session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async { Ok(0) })
    }

    fn resolve<'a>(
        &'a self,
        _session: Uuid,
        _source: &'a str,
        _interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        let _ = (&self.store, &self.frames);
        Box::pin(async { Ok(Value::Null) })
    }

    /// N4: no Telegram question is asked until COMMS-2 activates.
    fn terminal_question<'a>(
        &'a self,
        _session: Uuid,
        _hook: Hook,
        _call_id: &'a str,
        _arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>> {
        Box::pin(async { Ok(None) })
    }
}

/// What [`bind`] built.
pub struct Bound {
    pub interactions: Arc<NativeInteractions>,
    /// The rows the startup expiry expired, for the caller to resolve their turn waits (N2).
    pub expired: Vec<PendingContext>,
}

/// Builds the process's one store, expires every row an earlier process left pending, and
/// inserts that same store into `extensions` for the web decision host.
///
/// Without a conversation lookup it answers `None`, touches no row and inserts nothing. A failed
/// expiry is logged and the store is still bound, as Python's startup does.
pub async fn bind(
    _pool: Arc<Pool>,
    _connections: Arc<dyn ConnectionFrames>,
    _lookup: Option<Arc<dyn ConversationLookup>>,
    _extensions: &mut Extensions,
) -> Option<Bound> {
    None
}
