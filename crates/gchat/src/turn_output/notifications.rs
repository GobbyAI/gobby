use std::sync::Arc;

use gobby_core::family::websocket::{WsConnectionId, WsSender};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::recipients::{enqueue, recipients};
use crate::ws_config::ChatMode;
use crate::ws_heartbeat::ChatState;
use crate::ws_reconnect::{ReconnectPlan, plan_frame};
use crate::ws_turn::{TurnIdentity, TurnRequest};

struct ApprovalNotice {
    id: String,
    token: Arc<()>,
    allowed: bool,
    tool_without_call: Option<String>,
}

pub(crate) struct TurnNotifications {
    caller_sink: Option<Arc<dyn WsSender>>,
    target: TurnIdentity,
    token: Arc<()>,
    request_id: String,
    pub(crate) message_id: String,
    pub(crate) split: bool,
    approvals: Vec<ApprovalNotice>,
}

impl TurnNotifications {
    pub(crate) fn new(
        caller_sink: Option<Arc<dyn WsSender>>,
        request: &TurnRequest,
        message_id: String,
        token: Arc<()>,
    ) -> Self {
        Self {
            caller_sink,
            target: request.target.clone(),
            token,
            request_id: request.request_id.clone(),
            message_id,
            split: false,
            approvals: Vec::new(),
        }
    }

    pub(crate) fn frame(&self, kind: &str, mut fields: Value) -> Value {
        fields["type"] = json!(kind);
        fields["conversation_id"] = json!(self.target.conversation_id);
        fields["request_id"] = json!(self.request_id);
        fields["message_id"] = json!(self.message_id);
        fields
    }

    pub(crate) fn notify(&self, state: Option<&ChatState>, frame: impl FnOnce() -> Value) -> bool {
        if let Some(sink) = &self.caller_sink {
            enqueue(std::iter::once(sink.as_ref()), frame)
        } else {
            let senders = recipients(state, &self.target, &self.token).map(|(_, sender)| sender);
            enqueue(senders, frame)
        }
    }

    pub(crate) fn notify_owner(
        &self,
        state: Option<&ChatState>,
        owner: WsConnectionId,
        frame: Value,
    ) {
        let sender = recipients(state, &self.target, &self.token)
            .find_map(|(id, sender)| (id == owner).then_some(sender));
        enqueue(sender.into_iter(), || frame);
    }

    pub(crate) fn has_recipients(&self, state: Option<&ChatState>) -> bool {
        self.caller_sink.is_some()
            || recipients(state, &self.target, &self.token)
                .next()
                .is_some()
    }

    pub(crate) fn pending_approval(
        &mut self,
        state: Option<&ChatState>,
        id: &str,
        tool: &str,
        token: Arc<()>,
        arguments: Option<&Map<String, Value>>,
        without_call: bool,
    ) {
        self.approvals.retain(|notice| notice.id != id);
        self.approvals.push(ApprovalNotice {
            id: id.into(),
            token,
            allowed: false,
            tool_without_call: without_call.then(|| tool.to_owned()),
        });
        let empty = Map::new();
        self.notify(state, || {
            self.frame(
                "tool_status",
                json!({
                    "tool_call_id": id, "status": "pending_approval", "tool_name": tool,
                    "arguments": arguments.unwrap_or(&empty),
                }),
            )
        });
    }

    pub(crate) fn mode_changed(&self, state: &ChatState, mode: ChatMode, provider_mode_id: &str) {
        self.notify(Some(state), || {
            self.frame(
                "mode_changed",
                json!({
                    "mode": mode.as_str(), "reason": "acp_current_mode_update",
                    "provider_current_mode_id": provider_mode_id,
                }),
            )
        });
    }

    pub(crate) fn pending_plan(&self, state: Option<&ChatState>, plan: &ReconnectPlan) {
        self.notify(state, || plan_frame(&self.target.conversation_id, plan));
    }

    pub(crate) fn remove_approval(&mut self, state: Option<&ChatState>, token: &Arc<()>) {
        self.settle_approval(state, token, false);
    }

    pub(crate) fn allow(&mut self, state: Option<&ChatState>, token: &Arc<()>) {
        self.settle_approval(state, token, true);
    }

    fn settle_approval(&mut self, state: Option<&ChatState>, token: &Arc<()>, allowed: bool) {
        let Some(index) = self
            .approvals
            .iter()
            .position(|notice| Arc::ptr_eq(&notice.token, token))
        else {
            return;
        };
        if allowed && self.approvals[index].tool_without_call.is_none() {
            self.approvals[index].allowed = true;
        } else {
            let notice = self.approvals.remove(index);
            self.close_without_call(state, notice, allowed);
        }
    }

    pub(crate) fn close_pending_without_call(&mut self, state: Option<&ChatState>) {
        let notices: Vec<_> = self
            .approvals
            .extract_if(.., |notice| notice.tool_without_call.is_some())
            .collect();
        for notice in notices {
            self.close_without_call(state, notice, false);
        }
    }

    fn close_without_call(&self, state: Option<&ChatState>, notice: ApprovalNotice, allowed: bool) {
        let Some(tool) = notice.tool_without_call else {
            return;
        };
        let (status, field) = if allowed {
            ("completed", "result")
        } else {
            ("error", "error")
        };
        let mut fields = json!({"tool_call_id": notice.id, "status": status, "tool_name": tool});
        fields[field] = json!("Subagent tool approval closed. This chat omits the tool result.");
        self.notify(state, || self.frame("tool_status", fields));
    }

    pub(crate) fn take_approval(&mut self, id: &str) -> Option<String> {
        let position = self
            .approvals
            .iter()
            .position(|notice| notice.allowed && notice.id == id)
            .or_else(|| self.approvals.iter().position(|notice| notice.allowed))?;
        Some(self.approvals.remove(position).id)
    }

    pub(crate) fn split_if_approved(&mut self) -> bool {
        if !std::mem::take(&mut self.split) {
            return false;
        }
        let id = Uuid::new_v4().simple().to_string();
        self.message_id = format!("assistant-{}", &id[..12]);
        true
    }
}
