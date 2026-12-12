//! Native terminal hosting (workflows/observer_terminal_hosting.py:6-20), refreshed at session
//! start and each turn start (observer_dispatch.py:91-98).

use serde_json::{Map, Value};

use super::ObserverResult;
use super::reads::{ObserverReads, Read};
use super::values::Scratch;
use crate::event::{HookEvent, HookEventType};
use uuid::Uuid;

const HOSTED_VARIABLE: &str = "native_terminal_hosted";

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    if !matches!(
        event.event_type,
        HookEventType::SessionStart | HookEventType::BeforeAgent
    ) {
        return ObserverResult::Unchanged;
    }
    // `variables.pop("native_terminal_hosted", None)` comes first (:10). The lifecycle removes
    // the key from the view before dispatching this kind (ruling 98321e8a); a top-level pop is
    // never persisted (workflows/hooks.py:838-852), so the early returns write nothing.
    // `session_manager.get(session_id)` is not guarded (:16): a failed read fails the observer.
    let session = match reads.session(session_id).await {
        Read::Available(session) => session,
        Read::Missing => return ObserverResult::Unchanged,
        Read::Unavailable => return ObserverResult::Failed,
    };
    if session.session_type != "terminal" {
        return ObserverResult::Unchanged;
    }
    let mut scratch = Scratch::new(variables);
    // `resolve_live_for_session(session) is not None` (:18-20).
    let live = match reads.terminal_live(session_id).await {
        Read::Available(live) => live,
        Read::Missing => false,
        Read::Unavailable => return ObserverResult::Failed,
    };
    scratch.set(HOSTED_VARIABLE, live);
    scratch.finish()
}
