//! Client-side context attached to app-server notifications
//! (`client_notifications.py:57-131`).

use std::collections::HashMap;

use serde_json::{Map, Value};

type Fields = Map<String, Value>;

/// A `thread/start` or `turn/start` whose reply is not processed yet. Notifications
/// about the new thread or turn can arrive first.
struct Starting {
    id: u64,
    expected: Expected,
    /// Threads and turns that ended meanwhile, whose context must not be cached.
    retired: Vec<String>,
}

enum Expected {
    Thread {
        cwd: Option<String>,
        context: Option<Fields>,
    },
    Turn {
        thread_id: String,
        prompt: Option<String>,
    },
}

#[derive(Default)]
pub(super) struct NotificationContext {
    pub(super) cwds: HashMap<String, String>,
    pub(super) terminal_contexts: HashMap<String, Fields>,
    starting: Vec<Starting>,
    next_start: u64,
    /// The prompt of a running turn, by turn.
    pub(super) prompts: HashMap<String, String>,
}

pub(super) fn text<'a>(fields: &'a Fields, key: &str) -> Option<&'a str> {
    fields.get(key)?.as_str().filter(|text| !text.is_empty())
}

impl NotificationContext {
    /// Hold a terminal context for a `thread/started` that arrives before the
    /// `thread/start` reply names its thread.
    pub(super) fn expect_thread(&mut self, cwd: Option<String>, context: Option<Fields>) -> u64 {
        self.expect(Expected::Thread { cwd, context })
    }

    /// Hold a prompt for a `turn/started` that arrives before the `turn/start` reply
    /// names its turn.
    pub(super) fn expect_turn(&mut self, thread_id: String, prompt: String) -> u64 {
        self.expect(Expected::Turn {
            thread_id,
            prompt: Some(prompt),
        })
    }

    fn expect(&mut self, expected: Expected) -> u64 {
        let id = self.next_start;
        self.next_start += 1;
        self.starting.push(Starting {
            id,
            expected,
            retired: Vec::new(),
        });
        id
    }

    /// Whether the thread or turn that start `id` created has already ended.
    pub(super) fn retired(&self, id: u64, created: &str) -> bool {
        let start = self.starting.iter().find(|start| start.id == id);
        start.is_some_and(|start| start.retired.iter().any(|retired| retired == created))
    }

    pub(super) fn forget_start(&mut self, id: u64) {
        self.starting.retain(|start| start.id != id);
    }

    #[cfg(all(test, unix))]
    pub(super) fn starting(&self) -> bool {
        !self.starting.is_empty()
    }

    fn retire(&mut self, ended: &str) {
        for start in &mut self.starting {
            start.retired.push(ended.to_owned());
        }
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
                    self.retire(turn_id);
                }
            }
            ("thread/archive" | "thread/closed", Some(thread_id)) => {
                self.cwds.remove(&thread_id);
                self.terminal_contexts.remove(&thread_id);
                self.retire(&thread_id);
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
            let pending = self.starting.iter_mut().find_map(|start| {
                let Expected::Thread {
                    cwd: expected,
                    context,
                } = &mut start.expected
                else {
                    return None;
                };
                match (expected.as_deref(), cwd) {
                    (Some(expected), Some(cwd)) if expected != cwd => None,
                    _ => context.take(),
                }
            });
            let Some(context) = pending else { return };
            self.terminal_contexts.insert(thread_id.clone(), context);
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
            let pending = || self.pending_prompt(thread_id.as_deref()?);
            let prompt = started.filter(|prompt| !prompt.is_empty()).or_else(pending);
            if let Some(prompt) = prompt.filter(|prompt| !prompt.is_empty()) {
                params.insert("prompt".into(), prompt.clone().into());
            }
        }
        if let (Some(_), Some(thread_id)) = (turn_id, thread_id) {
            for start in &mut self.starting {
                if let Expected::Turn {
                    thread_id: expected,
                    prompt,
                } = &mut start.expected
                    && *expected == thread_id
                {
                    *prompt = None;
                }
            }
        }
    }

    /// The thread's newest unannounced prompt; Python keeps only that one.
    fn pending_prompt(&self, thread_id: &str) -> Option<&String> {
        self.starting
            .iter()
            .rev()
            .find_map(|start| match &start.expected {
                Expected::Turn {
                    thread_id: expected,
                    prompt,
                } if expected == thread_id => prompt.as_ref(),
                _ => None,
            })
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
        context.expect_thread(Some("/one".into()), Some(fields(json!({"pane": 1}))));
        let abandoned =
            context.expect_thread(Some("/two".into()), Some(fields(json!({"pane": 2}))));
        context.expect_thread(Some("/two".into()), Some(fields(json!({"pane": 3}))));
        context.forget_start(abandoned);

        let started = fields(json!({"thread": {"id": "t", "cwd": "/two"}}));
        let enriched = context.enrich("thread/started", started);
        assert_eq!(enriched["terminal_context"], json!({"pane": 3}));

        let other = fields(json!({"thread": {"id": "u", "cwd": "/three"}}));
        let enriched = context.enrich("thread/started", other);
        assert_eq!(enriched.get("terminal_context"), None);
    }
}
