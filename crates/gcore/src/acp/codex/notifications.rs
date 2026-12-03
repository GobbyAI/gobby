//! Client-side context attached to app-server notifications
//! (`client_notifications.py:57-131`).

use std::collections::HashMap;

use serde_json::{Map, Value};

type Fields = Map<String, Value>;

struct PendingTerminalContext {
    id: u64,
    cwd: Option<String>,
    context: Fields,
}

#[derive(Default)]
pub(super) struct NotificationContext {
    pub(super) cwds: HashMap<String, String>,
    pub(super) terminal_contexts: HashMap<String, Fields>,
    pending_terminal_contexts: Vec<PendingTerminalContext>,
    next_pending: u64,
    /// The prompt of a turn whose id the app-server has not announced, by thread.
    pub(super) pending_prompts: HashMap<String, String>,
    /// The prompt of a running turn, by turn.
    pub(super) prompts: HashMap<String, String>,
}

pub(super) fn text<'a>(fields: &'a Fields, key: &str) -> Option<&'a str> {
    fields.get(key)?.as_str().filter(|text| !text.is_empty())
}

impl NotificationContext {
    /// Hold a terminal context for a `thread/started` that arrives before the
    /// `thread/start` reply names its thread.
    pub(super) fn expect_thread(&mut self, cwd: Option<String>, context: Fields) -> u64 {
        let id = self.next_pending;
        self.next_pending += 1;
        self.pending_terminal_contexts
            .push(PendingTerminalContext { id, cwd, context });
        id
    }

    pub(super) fn forget_expected_thread(&mut self, id: u64) {
        self.pending_terminal_contexts
            .retain(|pending| pending.id != id);
    }

    /// `enrich_notification`.
    pub(super) fn enrich(&mut self, method: &str, mut params: Fields) -> Fields {
        let thread = params.get("thread").and_then(Value::as_object);
        let thread_id = text(&params, "threadId")
            .or_else(|| text(thread?, "id"))
            .map(str::to_owned);
        let cwd = match params.get("cwd").and_then(Value::as_str) {
            Some(cwd) => Some(cwd).filter(|cwd| !cwd.is_empty()),
            None => thread.and_then(|thread| text(thread, "cwd")),
        }
        .map(str::to_owned);
        if let Some(thread_id) = &thread_id {
            if let Some(cwd) = &cwd {
                self.cwds.insert(thread_id.clone(), cwd.clone());
            } else if let Some(cached) = self.cwds.get(thread_id) {
                params.insert("cwd".into(), cached.clone().into());
            }
        }
        match (method, thread_id) {
            ("thread/started", Some(thread_id)) => {
                self.attach_terminal_context(thread_id, cwd.as_deref(), &mut params);
            }
            ("turn/started", _) => self.attach_prompt(&mut params),
            ("turn/completed", _) => {
                if let Some(turn_id) = turn_id(&params) {
                    self.prompts.remove(turn_id);
                }
            }
            ("thread/archive" | "thread/closed", Some(thread_id)) => {
                self.cwds.remove(&thread_id);
                self.terminal_contexts.remove(&thread_id);
            }
            _ => {}
        }
        params
    }

    fn attach_terminal_context(
        &mut self,
        thread_id: String,
        cwd: Option<&str>,
        params: &mut Fields,
    ) {
        if !self.terminal_contexts.contains_key(&thread_id) {
            let expected = self.pending_terminal_contexts.iter().position(|pending| {
                match (pending.cwd.as_deref(), cwd) {
                    (Some(pending), Some(cwd)) => pending == cwd,
                    _ => true,
                }
            });
            let Some(expected) = expected else { return };
            let pending = self.pending_terminal_contexts.remove(expected);
            self.terminal_contexts
                .insert(thread_id.clone(), pending.context);
        }
        if !params.get("terminal_context").is_some_and(Value::is_object) {
            let context = self.terminal_contexts[&thread_id].clone();
            params.insert("terminal_context".into(), context.into());
        }
    }

    fn attach_prompt(&mut self, params: &mut Fields) {
        let turn_id = turn_id(params).map(str::to_owned);
        let thread_id = text(params, "threadId").map(str::to_owned);
        if text(params, "prompt").is_none() {
            let started = turn_id.as_ref().and_then(|id| self.prompts.get(id));
            let pending = || self.pending_prompts.get(thread_id.as_ref()?);
            let prompt = started.filter(|prompt| !prompt.is_empty()).or_else(pending);
            if let Some(prompt) = prompt.filter(|prompt| !prompt.is_empty()) {
                params.insert("prompt".into(), prompt.clone().into());
            }
        }
        if let (Some(_), Some(thread_id)) = (turn_id, thread_id) {
            self.pending_prompts.remove(&thread_id);
        }
    }
}

fn turn_id(params: &Fields) -> Option<&str> {
    text(params.get("turn")?.as_object()?, "id")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields(value: Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn pending_terminal_context_matches_its_cwd() {
        let mut context = NotificationContext::default();
        context.expect_thread(Some("/one".into()), fields(json!({"pane": 1})));
        let abandoned = context.expect_thread(Some("/two".into()), fields(json!({"pane": 2})));
        context.expect_thread(Some("/two".into()), fields(json!({"pane": 3})));
        context.forget_expected_thread(abandoned);

        let started = fields(json!({"thread": {"id": "t", "cwd": "/two"}}));
        let enriched = context.enrich("thread/started", started);
        assert_eq!(enriched["terminal_context"], json!({"pane": 3}));

        let other = fields(json!({"thread": {"id": "u", "cwd": "/three"}}));
        let enriched = context.enrich("thread/started", other);
        assert_eq!(enriched.get("terminal_context"), None);
    }
}
