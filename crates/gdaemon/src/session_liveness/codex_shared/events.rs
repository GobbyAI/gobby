use std::collections::HashMap;

use serde_json::Value;

use super::{CodexConnectionGeneration, CodexThreadState};

#[derive(Clone, Copy)]
struct ReadStamp<'a> {
    generation: CodexConnectionGeneration,
    thread: &'a str,
    release_revision: Option<u64>,
}

struct ThreadEvents {
    generation: CodexConnectionGeneration,
    revision: u64,
    watched: HashMap<String, Option<u64>>,
}

impl ThreadEvents {
    fn new(generation: CodexConnectionGeneration) -> Self {
        Self {
            generation,
            revision: 0,
            watched: HashMap::new(),
        }
    }

    fn watch(&mut self, thread: &str) {
        if !thread.is_empty() && !self.watched.contains_key(thread) {
            self.watched.insert(thread.to_owned(), None);
        }
    }

    fn notify(&mut self, method: &str, params: &Value) {
        let Some(thread) = params.get("threadId").and_then(Value::as_str) else {
            return;
        };
        match method {
            "thread/closed" => self.notify_closed(thread),
            "thread/status/changed" => {
                let status = params.pointer("/status/type").and_then(Value::as_str);
                self.notify_status(thread, status == Some("notLoaded"));
            }
            _ => {}
        }
    }

    fn notify_closed(&mut self, thread: &str) {
        self.notify_status(thread, true);
    }

    fn notify_status(&mut self, thread: &str, not_loaded: bool) {
        let Some(pending) = self.watched.get_mut(thread) else {
            return;
        };
        self.revision = self.revision.wrapping_add(1);
        *pending = not_loaded.then_some(self.revision);
    }

    fn before_read<'a>(&self, thread: &'a str) -> ReadStamp<'a> {
        ReadStamp {
            generation: self.generation,
            thread,
            release_revision: self.watched.get(thread).copied().flatten(),
        }
    }

    fn confirms_release(&self, stamp: ReadStamp<'_>, state: &CodexThreadState) -> bool {
        stamp.generation == self.generation
            && *state == CodexThreadState::NotLoaded
            && stamp.release_revision.is_some()
            && self.watched.get(stamp.thread) == Some(&stamp.release_revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    const THREAD: &str = "first-thread";
    const SIBLING: &str = "second-thread";

    fn events(generation: u128) -> ThreadEvents {
        let mut events = ThreadEvents::new(CodexConnectionGeneration(Uuid::from_u128(generation)));
        events.watch(THREAD);
        events.watch(SIBLING);
        events
    }

    #[test]
    fn release_requires_exact_close_then_fresh_not_loaded_read() {
        let mut events = events(1);
        let initial = events.before_read(THREAD);
        assert!(!events.confirms_release(initial, &CodexThreadState::NotLoaded));

        events.notify_closed(SIBLING);
        let sibling_closed = events.before_read(THREAD);
        assert!(!events.confirms_release(sibling_closed, &CodexThreadState::NotLoaded));

        events.notify_closed(THREAD);
        assert!(!events.confirms_release(sibling_closed, &CodexThreadState::NotLoaded));
        let closed = events.before_read(THREAD);
        assert!(!events.confirms_release(closed, &CodexThreadState::Idle));
        assert!(
            events.confirms_release(closed, &CodexThreadState::NotLoaded),
            "a current close and matching fresh read prove release"
        );

        events.notify_status(THREAD, false);
        assert!(!events.confirms_release(closed, &CodexThreadState::NotLoaded));
        let reloaded = events.before_read(THREAD);
        assert!(!events.confirms_release(reloaded, &CodexThreadState::NotLoaded));
    }

    #[test]
    fn provider_notifications_become_evidence_only_when_they_name_an_unload() {
        let unload = |method: &str, params: Value| {
            let mut events = events(1);
            events.notify(method, &params);
            let read = events.before_read(THREAD);
            events.confirms_release(read, &CodexThreadState::NotLoaded)
        };
        assert!(
            unload("thread/closed", json!({"threadId": THREAD})),
            "a close notification is release evidence"
        );
        assert!(
            unload(
                "thread/status/changed",
                json!({"threadId": THREAD, "status": {"type": "notLoaded"}}),
            ),
            "a not-loaded status is release evidence"
        );
        for (method, params) in [
            (
                "thread/status/changed",
                json!({"threadId": THREAD, "status": {"type": "idle"}}),
            ),
            ("thread/status/changed", json!({"threadId": THREAD})),
            ("thread/closed", json!({"threadId": SIBLING})),
            ("thread/closed", json!({})),
            ("turn/completed", json!({"threadId": THREAD})),
        ] {
            assert!(!unload(method, params), "{method} is not an unload");
        }
    }

    #[test]
    fn release_evidence_cannot_cross_connection_generations() {
        let mut previous = events(1);
        previous.notify_status(THREAD, true);
        let read = previous.before_read(THREAD);
        assert!(
            previous.confirms_release(read, &CodexThreadState::NotLoaded),
            "a current not-loaded event and matching read prove release"
        );

        let mut replacement = events(2);
        replacement.notify_status(THREAD, true);
        assert!(!replacement.confirms_release(read, &CodexThreadState::NotLoaded));
    }
}
