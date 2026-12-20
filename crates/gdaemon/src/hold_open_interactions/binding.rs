//! The hold-open lane's [`Interactions`] over the pending interaction store, and the one place
//! that builds that store.
//!
//! Dormant: nothing calls [`bind`]. The hook door's `interactions()` stays `None` until the chat
//! runtime supplies a production [`ConversationLookup`]; a tool held without one would wait
//! where no client could see it.

use std::sync::Arc;

use anyhow::anyhow;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use gobby_agents::turn::TurnReducer;

use super::{
    ConnectionFrames, ConversationLookup, Held, NewInteraction, PendingContext,
    PendingInteractionStore, PendingToolFrames, pending_tool_frame,
};
use crate::front_door::hook_execution::lanes::Interactions;
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};

/// Python's default `timeout_seconds`; the hook route passes no other.
const TIMEOUT_SECONDS: u32 = 300;

/// Holds a web-chat tool or question in the store until it is answered, a port of the create,
/// broadcast and wait steps of `hook_hold_open.py`. Answers are the store's, unchanged, and the
/// lane maps the decision. The store enters and resolves the session's turn wait itself.
///
/// An error is fixed text. The store's cause stays out of it, because the lane's caller may
/// log or return it.
///
/// Publishing is best effort, as in Python: a refused publish leaves the tool held until it is
/// answered or times out.
pub struct NativeInteractions {
    pub(super) store: Arc<PendingInteractionStore>,
    frames: PendingToolFrames,
}

impl NativeInteractions {
    pub fn new(store: Arc<PendingInteractionStore>, frames: PendingToolFrames) -> Self {
        Self { store, frames }
    }

    async fn create(&self, request: NewInteraction<'_>) -> anyhow::Result<Held> {
        self.store
            .create(request)
            .await
            .map_err(|_| anyhow!("pending interaction could not be stored"))
    }
}

impl Interactions for NativeInteractions {
    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async move {
            let count = self
                .store
                .count_pending(session)
                .await
                .map_err(|_| anyhow!("pending interactions could not be counted"))?;
            Ok(usize::try_from(count)?)
        })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            let held = match interaction {
                Interaction::Tool { name, arguments } => {
                    let payload = json!({"tool_name": name, "arguments": arguments});
                    let held = self
                        .create(NewInteraction {
                            session_id: session,
                            kind: "tool",
                            provider: source,
                            tool_name: Some(name),
                            payload: &payload,
                            timeout_seconds: TIMEOUT_SECONDS,
                        })
                        .await?;
                    let frame = pending_tool_frame(session, held.id(), name, arguments);
                    self.frames.publish(session, &frame);
                    held
                }
                Interaction::Question { question } => {
                    let payload = json!({"question": question});
                    self.create(NewInteraction {
                        session_id: session,
                        kind: "ask_user",
                        provider: source,
                        tool_name: None,
                        payload: &payload,
                        timeout_seconds: TIMEOUT_SECONDS,
                    })
                    .await?
                }
            };
            Ok(held.wait().await)
        })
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
    /// The rows the startup expiry expired. The store has already abandoned their turn waits.
    pub expired: Vec<PendingContext>,
}

/// Builds the process's one store, expires every row an earlier process left pending, and
/// inserts that same store into `extensions` for the web decision host.
///
/// Without a conversation lookup it answers `None`, touches no row and inserts nothing. A failed
/// expiry is logged and answers [`StartupExpiryFailed`] before anything is inserted or bound, so
/// no store serves a hold an earlier process left behind. Python's startup still binds after a
/// failed expiry; this is named difference N-27031-1 (#26936 item 13).
///
/// The expiry covers every pending row in the hub, so exactly one owner may run it: the
/// `pending_interaction_expire` startup work belongs to this call or to a pre-spawn slot, never
/// both. Never call this while a Python worker still serves `pending_interactions`; it would
/// expire the holds that worker's clients are waiting on.
pub async fn bind(
    pool: Arc<Pool>,
    connections: Arc<dyn ConnectionFrames>,
    lookup: Option<Arc<dyn ConversationLookup>>,
    turns: Arc<dyn TurnReducer>,
    extensions: &mut Extensions,
) -> Result<Option<Bound>, StartupExpiryFailed> {
    let Some(lookup) = lookup else {
        return Ok(None);
    };
    let store = PendingInteractionStore::new(pool, turns);
    let expired = store.expire_all_pending().await.map_err(|_| {
        tracing::warn!("pending interactions could not be expired at startup");
        StartupExpiryFailed
    })?;
    extensions.insert_shared(Arc::clone(&store));
    let frames = PendingToolFrames::new(connections, Some(lookup));
    Ok(Some(Bound {
        interactions: Arc::new(NativeInteractions::new(store, frames)),
        expired,
    }))
}

/// The startup expiry failed, so nothing was bound or published. Fixed text: the store's cause
/// stays out of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupExpiryFailed;

impl std::fmt::Display for StartupExpiryFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("pending interactions could not be expired at startup")
    }
}

impl std::error::Error for StartupExpiryFailed {}
