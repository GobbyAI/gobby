//! One streamed turn (`client_api.py:309-457`).

use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::super::ClientError;
use super::super::content::truthy;
use super::super::diagnostics::{redact, redacted_repr};
use super::rpc::Shared;
use super::{CodexClock, CodexNotification, CodexTurn, wait_for};

const RUN_METHODS: [&str; 8] = [
    "turn/started",
    "turn/completed",
    "turn/failed",
    "thread/closed",
    "item/started",
    "item/completed",
    "item/agentMessage/delta",
    "rawResponse/completed",
];

/// A running turn's events. Dropping it before a terminal event interrupts the turn.
pub struct CodexRun {
    shared: Arc<Shared>,
    turn: CodexTurn,
    events: mpsc::UnboundedReceiver<CodexNotification>,
    finished: bool,
    failure: Option<ClientError>,
}

/// `params[key]` when it is a string, else `params.turn[nested]`; null is absent.
fn event_field<'a>(params: &'a Map<String, Value>, key: &str, nested: &str) -> Option<&'a Value> {
    let direct = params.get(key);
    match params.get("turn") {
        Some(Value::Object(turn)) if !direct.is_some_and(Value::is_string) => turn.get(nested),
        _ => direct,
    }
    .filter(|value| !value.is_null())
}

/// Whether a thread's run sees this event. Turns are told apart by the run itself,
/// since events can arrive before the `turn/start` reply names the turn.
pub(super) fn queued_for_thread(event: &CodexNotification, thread_id: &str) -> bool {
    let Value::Object(params) = &event.params else {
        return false;
    };
    if !RUN_METHODS.contains(&event.method.as_str()) {
        return false;
    }
    if event.method == "thread/closed" {
        let direct = params.get("threadId").and_then(Value::as_str);
        let nested = || params.get("thread")?.get("id")?.as_str();
        return direct.or_else(nested) == Some(thread_id);
    }
    event_field(params, "threadId", "threadId").is_none_or(|id| id.as_str() == Some(thread_id))
}

impl CodexRun {
    pub(super) fn new(
        shared: Arc<Shared>,
        turn: CodexTurn,
        events: mpsc::UnboundedReceiver<CodexNotification>,
    ) -> Self {
        Self {
            shared,
            turn,
            events,
            finished: false,
            failure: None,
        }
    }

    pub fn turn(&self) -> &CodexTurn {
        &self.turn
    }

    /// The next event of this turn, ending with its terminal event. A failed turn
    /// yields that event and then the error. If the app-server exits first, the
    /// buffered events come first and then `UnexpectedEof`.
    pub async fn next(&mut self) -> Option<Result<CodexNotification, ClientError>> {
        if let Some(failure) = self.failure.take() {
            return Some(Err(failure));
        }
        while !self.finished {
            // Read before draining: the reader queues every event before it retires.
            let live = self.shared.live();
            let event = match self.events.try_recv() {
                Ok(event) => Some(event),
                Err(_) if live => wait_for(CodexClock::EventPoll, self.events.recv())
                    .await
                    .ok()
                    .flatten(),
                Err(_) => {
                    self.finish();
                    return Some(Err(ClientError::UnexpectedEof(
                        "Codex app-server stopped before the turn completed".into(),
                    )));
                }
            };
            if let Some(event) = event.filter(|event| self.owns(event)) {
                self.observe(&event);
                return Some(Ok(event));
            }
        }
        None
    }

    /// Interrupt the turn within Python's 2 s and end the run. A turn that already
    /// reached its terminal event is left alone.
    pub async fn cancel(&mut self) -> Result<(), ClientError> {
        let running = self.running();
        self.finish();
        self.failure = None;
        if running {
            interrupt_abandoned(&self.shared, &self.turn.thread_id.0, &self.turn.id).await?;
        }
        Ok(())
    }

    fn finish(&mut self) {
        self.finished = true;
        self.events.close();
    }

    fn owns(&self, event: &CodexNotification) -> bool {
        let Value::Object(params) = &event.params else {
            return false;
        };
        event.method == "thread/closed"
            || self.turn.id.is_empty()
            || event_field(params, "turnId", "id")
                .is_none_or(|id| id.as_str() == Some(&self.turn.id))
    }

    fn observe(&mut self, event: &CodexNotification) {
        if matches!(
            event.method.as_str(),
            "turn/completed" | "turn/failed" | "thread/closed"
        ) {
            self.failure = self.terminal_failure(event);
            self.finish();
        }
    }

    /// `raise_for_terminal_error`.
    fn terminal_failure(&self, event: &CodexNotification) -> Option<ClientError> {
        if event.method == "thread/closed" {
            return Some(ClientError::UnexpectedEof(format!(
                "Codex thread {} closed before turn completed",
                self.turn.thread_id.0
            )));
        }
        let payload = event
            .params
            .get("turn")
            .filter(|turn| turn.is_object())
            .unwrap_or(&event.params);
        let credentials = &self.shared.credentials;
        let error = [payload, &event.params]
            .into_iter()
            .filter_map(|fields| fields.get("error"))
            .find(|error| truthy(error));
        if let Some(error) = error {
            let detail = match error {
                Value::String(text) => redact(text, credentials),
                other => redacted_repr(other, credentials),
            };
            return Some(ClientError::Refused(format!("Codex turn failed: {detail}")));
        }
        let status = payload.get("status")?.as_str()?;
        matches!(status.to_lowercase().as_str(), "error" | "failed")
            .then(|| ClientError::Refused(format!("Codex turn failed with status {status}")))
    }

    /// Whether the app-server may still be working on the turn, counting a terminal
    /// event that is buffered but unread.
    fn running(&mut self) -> bool {
        while !self.finished
            && let Ok(event) = self.events.try_recv()
        {
            if self.owns(&event) {
                self.observe(&event);
            }
        }
        !self.finished && !self.turn.id.is_empty() && self.shared.live()
    }
}

impl Drop for CodexRun {
    fn drop(&mut self) {
        if !self.running() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let shared = self.shared.clone();
        let (thread_id, turn_id) = (self.turn.thread_id.0.clone(), self.turn.id.clone());
        self.shared.spawn(async move {
            if let Err(error) = interrupt_abandoned(&shared, &thread_id, &turn_id).await {
                log::warn!("Codex turn {turn_id} was abandoned but not interrupted: {error}");
            }
        });
    }
}

pub(super) async fn interrupt(
    shared: &Arc<Shared>,
    thread_id: &str,
    turn_id: &str,
) -> Result<(), ClientError> {
    let params = json!({"threadId": thread_id, "turnId": turn_id});
    shared.request("turn/interrupt", params).await?;
    Ok(())
}

/// `_interrupt_cancelled_turn`.
async fn interrupt_abandoned(
    shared: &Arc<Shared>,
    thread_id: &str,
    turn_id: &str,
) -> Result<(), ClientError> {
    wait_for(
        CodexClock::CancelledTurn,
        interrupt(shared, thread_id, turn_id),
    )
    .await
    .unwrap_or_else(|_| {
        Err(ClientError::Timeout(format!(
            "Codex turn {turn_id} did not interrupt in time"
        )))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader, Lines};
    use tokio::process::{Child, ChildStdout, Command};

    use super::super::super::SessionId;
    use super::super::super::transport::Writer;
    use super::super::CodexCallbacks;
    use super::*;

    /// `cat` echoes every frame the client writes.
    fn echo() -> (Child, Lines<BufReader<ChildStdout>>, Arc<Shared>) {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let writer = Writer::new(child.stdin.take().unwrap());
        let frames = BufReader::new(child.stdout.take().unwrap()).lines();
        let shared = Shared::new(writer, CodexCallbacks::default(), Vec::new());
        (child, frames, Arc::new(shared))
    }

    fn run(shared: &Arc<Shared>) -> (mpsc::UnboundedSender<CodexNotification>, CodexRun) {
        let (sender, events) = mpsc::unbounded_channel();
        let turn = CodexTurn {
            id: "turn-1".into(),
            thread_id: SessionId("thread-1".into()),
            status: "inProgress".into(),
            items: Vec::new(),
            error: None,
        };
        (sender, CodexRun::new(shared.clone(), turn, events))
    }

    fn completed(turn_id: &str) -> CodexNotification {
        CodexNotification {
            method: "turn/completed".into(),
            params: json!({"threadId": "thread-1", "turn": {"id": turn_id}}),
        }
    }

    #[tokio::test]
    async fn only_an_unfinished_run_interrupts_its_turn_when_dropped() {
        let (_child, mut frames, shared) = echo();
        let (events, finished) = run(&shared);
        events.send(completed("turn-1")).unwrap();
        drop(finished);
        let (events, unfinished) = run(&shared);
        events.send(completed("other")).unwrap();
        drop(unfinished);
        let frame = frames.next_line().await.unwrap().unwrap();
        // Request 1 belongs to the second run, so the finished run sent nothing.
        assert_eq!(
            serde_json::from_str::<Value>(&frame).unwrap(),
            json!({"jsonrpc": "2.0", "id": 1, "method": "turn/interrupt",
                   "params": {"threadId": "thread-1", "turnId": "turn-1"}})
        );
    }

    #[tokio::test]
    async fn run_skips_a_terminal_event_of_another_turn() {
        let (_child, _frames, shared) = echo();
        let (events, mut run) = run(&shared);
        events.send(completed("other")).unwrap();
        events.send(completed("turn-1")).unwrap();
        assert_eq!(run.next().await.unwrap().unwrap(), completed("turn-1"));
        assert!(run.next().await.is_none());
    }
}
