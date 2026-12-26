use std::sync::Mutex;
use std::time::Instant;

use serde_json::{Map, Value};

use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};

#[derive(Default)]
pub(super) struct Observation {
    trace: Mutex<Vec<&'static str>>,
    gates: Mutex<Vec<Value>>,
    before_tool: Mutex<Option<Map<String, Value>>>,
}

impl Observation {
    pub(super) fn frame(&self, frame: &Value) {
        if frame["type"] == "chat_stream" {
            if frame["done"] == true {
                self.trace.lock().unwrap().push("done");
            } else if frame["content"] == "fixture answer" {
                self.trace.lock().unwrap().push("answer");
            }
        }
    }

    pub(super) fn trace(&self) -> Vec<&'static str> {
        self.trace.lock().unwrap().clone()
    }

    pub(super) fn gates(&self) -> Vec<Value> {
        self.gates.lock().unwrap().clone()
    }

    pub(super) fn answer_before_tool(&self, response: Map<String, Value>) {
        *self.before_tool.lock().unwrap() = Some(response);
    }
}

impl LifecyclePort for Observation {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            let decision = if event == LifecycleEvent::BeforeTool {
                self.gates.lock().unwrap().push(Value::Object(data));
                self.before_tool
                    .lock()
                    .unwrap()
                    .take()
                    .map_or(LifecycleDecision::NoDecision, LifecycleDecision::Response)
            } else {
                LifecycleDecision::NoDecision
            };
            LifecyclePass {
                decision,
                prompt_delivery: (event == LifecycleEvent::BeforeAgent)
                    .then(|| PromptDelivery::new(session.session_id, Map::new(), Vec::new())),
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            assert!(
                delivery.pending().is_some(),
                "duplicate delivery reservation"
            );
            self.trace.lock().unwrap().push("prompt delivered");
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}
