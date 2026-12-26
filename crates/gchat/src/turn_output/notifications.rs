use std::sync::Arc;

use gobby_core::family::websocket::{WsFrame, WsSender};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::ws_config::ChatMode;
use crate::ws_reconnect::{ReconnectPlan, plan_frame};
use crate::ws_turn::TurnRequest;

struct ApprovalNotice {
    id: String,
    token: Arc<()>,
    allowed: bool,
    tool_without_call: Option<String>,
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

    pub(crate) fn pending_approval(
        &mut self,
        id: &str,
        tool: &str,
        token: Arc<()>,
        arguments_without_call: Option<&Map<String, Value>>,
    ) {
        self.approvals.retain(|notice| notice.id != id);
        self.approvals.push(ApprovalNotice {
            id: id.into(),
            token,
            allowed: false,
            tool_without_call: arguments_without_call.map(|_| tool.to_owned()),
        });
        let empty = Map::new();
        self.notify(self.frame(
            "tool_status",
            json!({
                "tool_call_id": id, "status": "pending_approval", "tool_name": tool,
                "arguments": arguments_without_call.unwrap_or(&empty),
            }),
        ));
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
        self.settle_approval(token, false);
    }

    pub(crate) fn allow(&mut self, token: &Arc<()>) {
        self.settle_approval(token, true);
    }

    fn settle_approval(&mut self, token: &Arc<()>, allowed: bool) {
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
            self.close_without_call(notice, allowed);
        }
    }

    pub(crate) fn close_pending_without_call(&mut self) {
        let notices: Vec<_> = self
            .approvals
            .extract_if(.., |notice| notice.tool_without_call.is_some())
            .collect();
        for notice in notices {
            self.close_without_call(notice, false);
        }
    }

    fn close_without_call(&self, notice: ApprovalNotice, allowed: bool) {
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
        self.notify(self.frame("tool_status", fields));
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
