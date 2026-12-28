use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::codex::{CodexCallbacks, CodexNotificationObserver};
use gobby_sessions::approval_policy::approval_key_for_tool;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::approval_input::{self, COMMAND, ELICITATION, FILE_CHANGE, PERMISSIONS};
use super::{Authority, lock};
use crate::hosts::Callbacks;
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput};

const MAX_TRACKED_ITEMS: usize = 256;
const START_REPLY_GRACE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Approvals {
    current: Mutex<Option<Arc<Turn>>>,
}

pub(super) struct Active<'a> {
    approvals: &'a Approvals,
    turn: Arc<Turn>,
}

struct Turn {
    authority: Arc<Authority>,
    thread_id: String,
    turn_id: watch::Sender<Option<String>>,
    ended: watch::Sender<bool>,
    request_id: String,
    callbacks: Callbacks,
    records: Mutex<Records>,
}

#[derive(Default)]
struct Records {
    changes: HashMap<(String, String), Option<Value>>,
    ids: HashSet<(&'static str, String)>,
    allowed: HashMap<String, ToolCall>,
    allowed_mcp: Vec<ToolCall>,
}

impl Approvals {
    pub(super) fn callbacks(self: &Arc<Self>, allow_decisions: bool) -> CodexCallbacks {
        let mut callbacks = CodexCallbacks::default();
        for method in [COMMAND, FILE_CHANGE, ELICITATION, PERMISSIONS] {
            let approvals = self.clone();
            callbacks.requests.insert(
                method.into(),
                Arc::new(move |params| {
                    let approvals = approvals.clone();
                    Box::pin(
                        async move { Ok(approvals.answer(method, params, allow_decisions).await) },
                    )
                }),
            );
        }
        callbacks
    }

    pub(super) fn file_observer(self: &Arc<Self>) -> CodexNotificationObserver {
        let approvals = self.clone();
        Arc::new(move |params| {
            if let Some(turn) = lock(&approvals.current).as_ref() {
                turn.record_file_change(params);
            }
        })
    }

    pub(super) fn begin(
        &self,
        authority: Arc<Authority>,
        thread_id: String,
        request_id: String,
        callbacks: Callbacks,
    ) -> Option<Active<'_>> {
        let mut current = lock(&self.current);
        if current.is_some() {
            return None;
        }
        let turn = Arc::new(Turn {
            authority,
            thread_id,
            turn_id: watch::channel(None).0,
            ended: watch::channel(false).0,
            request_id,
            callbacks,
            records: Mutex::new(Records::default()),
        });
        *current = Some(turn.clone());
        Some(Active {
            approvals: self,
            turn,
        })
    }

    async fn answer(&self, method: &'static str, params: Value, allow_decisions: bool) -> Value {
        let turn = lock(&self.current).clone();
        let allowed = match turn {
            Some(turn) if allow_decisions && method != PERMISSIONS => {
                turn.approve(method, &params).await
            }
            _ => false,
        };
        match method {
            ELICITATION if !allow_decisions => json!({"action":"decline","content":null}),
            ELICITATION => json!({"action":if allowed {"accept"} else {"cancel"},"content":null}),
            PERMISSIONS => json!({"permissions":{},"scope":"turn"}),
            _ => json!({"decision":if allowed {"accept"} else {"decline"}}),
        }
    }
}

impl Active<'_> {
    pub(super) fn accept(&self, turn_id: &str) {
        self.turn.turn_id.send_replace(Some(turn_id.into()));
    }

    pub(super) fn allowed(&self, item_id: &str) -> Option<ToolCall> {
        lock(&self.turn.records).allowed.get(item_id).cloned()
    }

    pub(super) fn take_mcp_grant(&self, reported: &ToolCall) -> bool {
        let mut records = lock(&self.turn.records);
        let Some(index) = records
            .allowed_mcp
            .iter()
            .position(|call| call.name == reported.name && call.input == reported.input)
        else {
            return false;
        };
        // The elicitation has a request ID, while the report has a tool item ID.
        records.allowed_mcp.swap_remove(index);
        true
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.turn.ended.send_replace(true);
        lock(&self.approvals.current).take();
    }
}

impl Turn {
    fn valid(&self) -> bool {
        self.authority.valid() && !*self.ended.borrow()
    }

    fn record_file_change(&self, params: &Value) {
        let item = &params["item"];
        if !self.valid()
            || params["threadId"].as_str() != Some(&self.thread_id)
            || item["type"] != "fileChange"
        {
            return;
        }
        let (Some(turn), Some(id)) = (
            approval_input::identifier(&params["turnId"]),
            approval_input::identifier(&item["id"]),
        ) else {
            return;
        };
        if self
            .turn_id
            .borrow()
            .as_deref()
            .is_some_and(|active| active != turn)
        {
            return;
        }
        let mut records = lock(&self.records);
        let key = (turn.into(), id.into());
        if records.changes.len() < MAX_TRACKED_ITEMS || records.changes.contains_key(&key) {
            records
                .changes
                .entry(key)
                .and_modify(|previous| {
                    if previous.as_ref() != Some(item) {
                        *previous = None;
                    }
                })
                .or_insert_with(|| Some(item.clone()));
        }
    }

    async fn approve(&self, method: &'static str, params: &Value) -> bool {
        if !self.valid() || params["threadId"].as_str() != Some(&self.thread_id) {
            return false;
        }
        let Some(turn_id) = approval_input::identifier(&params["turnId"]) else {
            return false;
        };
        let mut accepted = self.turn_id.subscribe();
        let mut revoked = self.authority.revocations();
        let mut ended = self.ended.subscribe();
        let ready = tokio::select! {
            biased;
            _ = revoked.wait_for(|value| *value) => false,
            _ = ended.wait_for(|value| *value) => false,
            result = tokio::time::timeout(START_REPLY_GRACE, async {
                accepted.wait_for(Option::is_some).await.is_ok()
            }) => result.unwrap_or(false),
        };
        if !ready || accepted.borrow().as_deref() != Some(turn_id) || !self.valid() {
            return false;
        }
        let approval = match method {
            COMMAND => approval_input::command(params),
            ELICITATION => approval_input::elicitation(params),
            FILE_CHANGE => Self::file_change(&lock(&self.records), turn_id, params),
            _ => None,
        };
        let Some(approval) = approval else {
            return false;
        };
        {
            let mut records = lock(&self.records);
            if records.ids.len() >= MAX_TRACKED_ITEMS
                || !records.ids.insert((method, approval.id.clone()))
            {
                return false;
            }
        }
        let allowed = tokio::select! {
            biased;
            _ = revoked.wait_for(|value| *value) => false,
            _ = ended.wait_for(|value| *value) => false,
            allowed = self.decide(&approval) => allowed,
        };
        if !allowed || !self.valid() {
            return false;
        }
        let mut records = lock(&self.records);
        if method == FILE_CHANGE
            && Self::file_change(&records, turn_id, params)
                .is_none_or(|latest| latest.call != approval.call)
        {
            return false;
        }
        if method == ELICITATION {
            records.allowed_mcp.push(approval.call);
        } else if let Some(item_id) = approval.call.tool_use_id.clone() {
            records.allowed.insert(item_id, approval.call);
        }
        self.valid()
    }

    fn file_change(
        records: &Records,
        turn_id: &str,
        params: &Value,
    ) -> Option<approval_input::Approval> {
        let id = approval_input::identifier(&params["itemId"])?;
        let item = records
            .changes
            .get(&(turn_id.into(), id.into()))?
            .as_ref()?;
        approval_input::file_change(params, item)
    }

    async fn decide(&self, approval: &approval_input::Approval) -> bool {
        let Ok(hooks) = self.callbacks.hooks(&self.request_id) else {
            return false;
        };
        let answer = hooks.before_tool(approval.call.clone()).await;
        match answer.gate {
            ToolGate::Allow(ToolInput::Unchanged(input)) => input == approval.call.input,
            ToolGate::Ask(pending) if pending.input() == &approval.call.input => {
                let Some(arguments) = approval.call.input.as_object().cloned() else {
                    return false;
                };
                let key = approval_key_for_tool(&approval.call.name, &arguments);
                if self
                    .callbacks
                    .approval_without_call(&self.request_id, &approval.id, &key, arguments)
                    .await
                    .is_err()
                {
                    return false;
                }
                matches!(pending.confirm().await, Ok(ToolInput::Unchanged(input)) if input == approval.call.input)
            }
            _ => false,
        }
    }
}
