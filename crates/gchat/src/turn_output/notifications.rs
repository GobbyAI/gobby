use std::sync::Arc;

use gobby_core::family::websocket::{WsFrame, WsSender};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ws_config::ChatMode;
use crate::ws_reconnect::{ReconnectPlan, plan_frame};
use crate::ws_turn::TurnRequest;

struct ApprovalNotice {
    id: String,
    token: Arc<()>,
    allowed: bool,
}

pub(crate) struct TurnNotifications {
    sender: Arc<dyn WsSender>,
    conversation_id: String,
    request_id: String,
    pub(crate) message_id: String,
    pub(crate) split: bool,
    approvals: Vec<ApprovalNotice>,
}

impl TurnNotifications {
    pub(crate) fn new(
        sender: Arc<dyn WsSender>,
        request: &TurnRequest,
        message_id: String,
    ) -> Self {
        Self {
            sender,
            conversation_id: request.target.conversation_id.clone(),
            request_id: request.request_id.clone(),
            message_id,
            split: false,
            approvals: Vec::new(),
        }
    }

    pub(crate) fn frame(&self, kind: &str, mut fields: Value) -> Value {
        fields["type"] = json!(kind);
        fields["conversation_id"] = json!(self.conversation_id);
        fields["request_id"] = json!(self.request_id);
        fields["message_id"] = json!(self.message_id);
        fields
    }

    fn notify(&self, frame: Value) {
        // The sender queues the frame synchronously; the provider never waits on its receipt.
        drop(self.sender.send(WsFrame::Text(frame.to_string())));
    }

    pub(crate) fn pending_approval(&mut self, id: &str, tool: &str, token: Arc<()>) {
        self.approvals.retain(|notice| notice.id != id);
        self.approvals.push(ApprovalNotice {
            id: id.into(),
            token,
            allowed: false,
        });
        self.notify(self.frame("tool_status", json!({
            "tool_call_id": id, "status": "pending_approval", "tool_name": tool, "arguments": {},
        })));
    }

    pub(crate) fn mode_changed(&self, mode: ChatMode, provider_mode_id: &str) {
        self.notify(self.frame(
            "mode_changed",
            json!({
                "mode": mode.as_str(), "reason": "acp_current_mode_update",
                "provider_current_mode_id": provider_mode_id,
            }),
        ));
    }

    pub(crate) fn pending_plan(&self, plan: &ReconnectPlan) {
        self.notify(plan_frame(&self.conversation_id, plan));
    }

    pub(crate) fn remove_approval(&mut self, token: &Arc<()>) {
        self.approvals
            .retain(|notice| !Arc::ptr_eq(&notice.token, token));
    }

    pub(crate) fn allow(&mut self, token: &Arc<()>) {
        if let Some(notice) = self
            .approvals
            .iter_mut()
            .find(|notice| Arc::ptr_eq(&notice.token, token))
        {
            notice.allowed = true;
        }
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
