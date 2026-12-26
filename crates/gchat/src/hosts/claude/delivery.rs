//! When context sent in hook answers counts as delivered to Claude.
//!
//! Events are buffered, so one read after an answer can be older than the answer.
//! Each answer therefore waits for an event that follows it in Claude's own order,
//! and then for the next request of the main agent. Until then its context stays owed.
use gobby_core::acp::claude::ClaudeEvent;

/// What must be read before a request can prove that an answer arrived.
pub(super) enum Anchor {
    /// The turn's prompt. The previous turn is drained before it is sent.
    Prompt,
    /// The tool use the hook answered for.
    Tool(String),
    /// The compaction the hook answered for.
    Compaction,
}

/// One turn's unsettled answers. `R` is the context still queued after an answer.
pub(super) struct Delivery<R> {
    latest: Option<R>,
}

/// All answers so far reached Claude.
pub(super) struct Settled<R> {
    pub rest: R,
    pub prompt: bool,
}

impl<R> Delivery<R> {
    pub fn new() -> Self {
        Self { latest: None }
    }

    /// Record a written answer and what is left after it.
    pub fn answered(&mut self, _anchor: Anchor, _rest: R) {}

    /// The queue the next answer continues from, unless the stored one still counts.
    pub fn latest(&self) -> Option<&R> {
        self.latest.as_ref()
    }

    /// Read one event in order. Settles every answer at once or none.
    pub fn observe(&mut self, _event: &ClaudeEvent) -> Option<Settled<R>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn stream(kind: &str, parent: Value) -> ClaudeEvent {
        ClaudeEvent::Partial(json!({
            "type": "stream_event", "parent_tool_use_id": parent, "event": {"type": kind},
        }))
    }

    fn request() -> ClaudeEvent {
        stream("message_start", Value::Null)
    }

    fn tool_use(id: &str) -> ClaudeEvent {
        ClaudeEvent::Assistant(json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": id, "name": "Read", "input": {}}]},
        }))
    }

    fn compacted() -> ClaudeEvent {
        ClaudeEvent::System(json!({"type": "system", "subtype": "compact_boundary"}))
    }

    /// What `event` settles: the queue left and whether the prompt was among it.
    fn settles(delivery: &mut Delivery<u8>, event: &ClaudeEvent) -> Option<(u8, bool)> {
        delivery
            .observe(event)
            .map(|settled| (settled.rest, settled.prompt))
    }

    #[test]
    fn the_first_request_after_the_prompt_settles_it_once() {
        let mut delivery = Delivery::new();
        assert_eq!(settles(&mut delivery, &request()), None);
        delivery.answered(Anchor::Prompt, 1);
        assert_eq!(delivery.latest(), Some(&1));
        assert_eq!(settles(&mut delivery, &request()), Some((1, true)));
        assert_eq!(delivery.latest(), None);
        assert_eq!(settles(&mut delivery, &request()), None);
    }

    #[test]
    fn only_a_request_of_the_main_agent_settles() {
        let mut delivery = Delivery::new();
        delivery.answered(Anchor::Prompt, 1);
        let others = [
            ClaudeEvent::System(json!({"type": "system", "subtype": "init"})),
            stream("content_block_delta", Value::Null),
            stream("message_start", json!("subagent")),
            ClaudeEvent::Result(json!({"type": "result"})),
        ];
        for event in &others {
            assert_eq!(settles(&mut delivery, event), None, "{event:?}");
        }
        assert_eq!(settles(&mut delivery, &request()), Some((1, true)));
    }

    #[test]
    fn a_request_buffered_before_the_answer_settles_nothing() {
        let mut delivery = Delivery::new();
        delivery.answered(Anchor::Tool("t1".into()), 1);
        // This request led to the tool use, so it cannot carry the tool's answer.
        assert_eq!(settles(&mut delivery, &request()), None);
        assert_eq!(settles(&mut delivery, &tool_use("t1")), None);
        assert_eq!(settles(&mut delivery, &request()), Some((1, false)));

        delivery.answered(Anchor::Compaction, 2);
        assert_eq!(settles(&mut delivery, &request()), None);
        assert_eq!(settles(&mut delivery, &compacted()), None);
        assert_eq!(settles(&mut delivery, &request()), Some((2, false)));
    }

    #[test]
    fn a_tool_use_read_before_the_answer_counts() {
        let mut delivery = Delivery::new();
        assert_eq!(settles(&mut delivery, &tool_use("t1")), None);
        delivery.answered(Anchor::Tool("t1".into()), 1);
        assert_eq!(settles(&mut delivery, &request()), Some((1, false)));
    }

    #[test]
    fn overlapping_answers_settle_together_with_the_last_queue() {
        let mut delivery = Delivery::new();
        delivery.answered(Anchor::Tool("t1".into()), 2);
        delivery.answered(Anchor::Tool("t2".into()), 1);
        assert_eq!(delivery.latest(), Some(&1));
        assert_eq!(settles(&mut delivery, &tool_use("t1")), None);
        assert_eq!(settles(&mut delivery, &request()), None);
        assert_eq!(settles(&mut delivery, &tool_use("t2")), None);
        assert_eq!(settles(&mut delivery, &request()), Some((1, false)));
    }
}
