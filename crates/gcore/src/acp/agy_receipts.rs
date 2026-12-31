use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value};

use super::{PreToolCallback, PreToolDecision, PreToolRequest};

/// One launch's AGY hook receipts. Registration records an arrival without authorizing the tool.
#[derive(Default)]
pub struct AgyReceipts {
    active: Mutex<Option<ActiveTurn>>,
}

struct ActiveTurn {
    session_id: String,
    calls: HashMap<String, Option<Receipt>>,
}

struct Receipt {
    name: String,
    args: Map<String, Value>,
}

struct HookFields<'a> {
    root: Option<&'a str>,
    conversation: &'a str,
    id: &'a str,
    name: &'a str,
    args: &'a Map<String, Value>,
}

/// Discards pending and consumed receipts when the prompt ends or is cancelled.
pub struct AgyReceiptTurn(Arc<AgyReceipts>);

impl Drop for AgyReceiptTurn {
    fn drop(&mut self) {
        self.0.active().take();
    }
}

impl AgyReceipts {
    fn active(&self) -> MutexGuard<'_, Option<ActiveTurn>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Bind registrations to the session identity accepted by the ACP client.
    pub fn begin_turn(self: &Arc<Self>, session_id: &str) -> Option<AgyReceiptTurn> {
        let mut active = self.active();
        if active.is_some() || session_id.trim().is_empty() {
            return None;
        }
        *active = Some(ActiveTurn {
            session_id: session_id.into(),
            calls: HashMap::new(),
        });
        Some(AgyReceiptTurn(Arc::clone(self)))
    }

    /// Register a hook request in the active scope. A second registration invalidates the ID.
    pub fn register(&self, receipt: &Value) -> bool {
        let Some(HookFields {
            root,
            conversation,
            id,
            name,
            args,
        }) = hook_fields(receipt)
        else {
            return false;
        };
        let mut active = self.active();
        let Some(turn) = active
            .as_mut()
            .filter(|turn| root.is_none_or(|root| turn.session_id == root))
        else {
            return false;
        };
        let id = if turn.session_id == conversation {
            id.to_owned()
        } else {
            format!("{conversation}:{id}")
        };
        use std::collections::hash_map::Entry;
        match turn.calls.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(Some(Receipt {
                    name: name.into(),
                    args: args.clone(),
                }));
                true
            }
            Entry::Occupied(mut entry) => {
                entry.insert(None);
                false
            }
        }
    }

    fn take_match(&self, request: &PreToolRequest) -> bool {
        let (Some(id), Some(permission)) = (&request.tool_use_id, &request.permission) else {
            return false;
        };
        let mut active = self.active();
        let Some(turn) = active.as_mut().filter(|turn| {
            turn.session_id == permission.prompt_session_id
                && turn.session_id == permission.provider_session_id
        }) else {
            return false;
        };
        let Some(receipt) = turn.calls.entry(id.clone()).or_default().take() else {
            return false;
        };
        permission.tool_call["toolCallId"] == *id
            && permission.tool_call["name"] == receipt.name
            && permission.tool_call["rawInput"].as_object() == Some(&receipt.args)
    }

    /// Run policy once for a permission request with a matching, unused receipt.
    pub fn permission_callback(self: &Arc<Self>, policy: PreToolCallback) -> PreToolCallback {
        let receipts = Arc::clone(self);
        Arc::new(move |request| {
            if receipts.take_match(&request) {
                policy(request)
            } else {
                Box::pin(async { Ok(Some(PreToolDecision::Deny { reason: None })) })
            }
        })
    }
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

fn hook_fields(receipt: &Value) -> Option<HookFields<'_>> {
    if receipt["hookEventName"] != "PreToolUse" {
        return None;
    }
    let root = match receipt.get("rootConversationId") {
        None | Some(Value::Null) => None,
        Some(root) => Some(nonblank(root)?),
    };
    let conversation = nonblank(&receipt["conversationId"])?;
    let call = &receipt["toolCall"];
    let id = nonblank(&call["id"])?;
    if conversation.contains(':') || id.contains(':') {
        return None;
    }
    Some(HookFields {
        root,
        conversation,
        id,
        name: nonblank(&call["name"])?,
        args: call["args"].as_object()?,
    })
}
