//! Dormant web-chat compaction dispatch for the Sessions handoff host.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use gobby_sessions::handoff_stage::WebChatHandoff;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ws_heartbeat::{ChatRuntime, ChatState},
    ws_turn::TurnIdentity,
};

const TARGET_UNAVAILABLE: &str = "Live web-chat handoff target is unavailable";

/// The exact staged attempt passed to the fixture compactor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffCompaction {
    pub predecessor: TurnIdentity,
    pub session_id: Uuid,
    pub attempt_id: String,
    pub handoff_id: Uuid,
}

/// Performs a fixture compaction against the supplied predecessor identity.
pub trait HandoffCompactor: Send + Sync {
    fn compact(&self, request: &HandoffCompaction) -> Result<(), String>;
}

/// Outcome of an explicit turn-finished notification for a queued attempt.
#[derive(Debug, PartialEq, Eq)]
pub struct FinishedHandoff {
    pub request: HandoffCompaction,
    pub result: Result<(), String>,
}

struct Target {
    predecessor: TurnIdentity,
    session_id: Uuid,
    pending: Option<HandoffCompaction>,
}

impl Target {
    fn is_current(&self, chat: &ChatState) -> bool {
        chat.conversations
            .get(&self.predecessor.conversation_id)
            .is_some_and(|(live, _)| {
                live.session_id == self.predecessor.session_id
                    && live.project_id == self.predecessor.project_id
            })
    }
}

/// Resolves and dispatches the Sessions host's opaque targets against one ChatRuntime.
pub struct WebChatHandoffDispatcher<'a> {
    runtime: &'a ChatRuntime,
    compactor: &'a dyn HandoffCompactor,
    targets: Mutex<HashMap<Uuid, Target>>,
}

impl<'a> WebChatHandoffDispatcher<'a> {
    pub fn new(runtime: &'a ChatRuntime, compactor: &'a dyn HandoffCompactor) -> Self {
        Self {
            runtime,
            compactor,
            targets: Mutex::default(),
        }
    }

    pub fn web_chat_target(&self, session_id: Uuid) -> Option<WebChatHandoff> {
        let chat = self.runtime.state();
        let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        targets.retain(|_, target| target.pending.is_some() || target.is_current(&chat));

        let mut matches = chat
            .conversations
            .iter()
            .filter(|(_, (live, _))| Uuid::parse_str(&live.session_id).ok() == Some(session_id));
        let (id, (live, _)) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let predecessor = TurnIdentity {
            conversation_id: id.clone(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        };
        let queued = is_active(&chat, &predecessor);
        // Conversation keys can be arbitrary strings. Keep the exact key behind
        // an opaque UUID so dispatch cannot re-resolve a different conversation.
        let target = targets
            .iter()
            .find_map(|(token, known)| (known.predecessor == predecessor).then_some(*token))
            .unwrap_or_else(|| {
                let token = Uuid::new_v4();
                targets.insert(
                    token,
                    Target {
                        predecessor,
                        session_id,
                        pending: None,
                    },
                );
                token
            });
        Some(WebChatHandoff { target, queued })
    }

    pub fn dispatch_web_chat(
        &self,
        target: Uuid,
        session_id: Uuid,
        attempt_id: &str,
        handoff_id: Uuid,
    ) -> Result<Value, String> {
        let request = {
            let chat = self.runtime.state();
            let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = targets
                .get_mut(&target)
                .filter(|entry| entry.session_id == session_id && entry.is_current(&chat))
                .ok_or(TARGET_UNAVAILABLE)?;
            let request = HandoffCompaction {
                predecessor: entry.predecessor.clone(),
                session_id,
                attempt_id: attempt_id.into(),
                handoff_id,
            };
            if let Some(pending) = &entry.pending {
                return if *pending == request {
                    Ok(compacted(true))
                } else {
                    Err("A different web-chat handoff is already queued for this target".into())
                };
            }
            if is_active(&chat, &request.predecessor) {
                entry.pending = Some(request);
                return Ok(compacted(true));
            }
            targets.remove(&target);
            request
        };
        self.compactor.compact(&request)?;
        Ok(compacted(false))
    }

    /// Drains the queued request once. The Sessions owner handles its outcome.
    pub fn turn_finished(&self, target: Uuid, session_id: Uuid) -> Option<FinishedHandoff> {
        let (request, current) = {
            let chat = self.runtime.state();
            let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = targets
                .get_mut(&target)
                .filter(|entry| entry.session_id == session_id)?;
            let current = entry.is_current(&chat);
            if current && is_active(&chat, &entry.predecessor) {
                return None;
            }
            let request = entry.pending.take()?;
            targets.remove(&target);
            (request, current)
        };
        let result = if current {
            self.compactor.compact(&request)
        } else {
            Err(TARGET_UNAVAILABLE.into())
        };
        Some(FinishedHandoff { request, result })
    }
}

fn is_active(chat: &ChatState, predecessor: &TurnIdentity) -> bool {
    chat.active_turns
        .get(&predecessor.conversation_id)
        .is_some_and(|turn| turn.is_running_for(predecessor))
}

fn compacted(queued: bool) -> Value {
    json!({
        "compacted": true,
        "command": "/compact",
        "via": "web_chat",
        "queued": queued,
        "handoff_delivered": false,
    })
}
