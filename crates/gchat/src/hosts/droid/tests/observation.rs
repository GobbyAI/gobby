use std::sync::Mutex;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};

#[derive(Default)]
pub(super) struct Observation {
    trace: Mutex<Vec<&'static str>>,
    gates: Mutex<Vec<Value>>,
    before_tool: Mutex<Option<Map<String, Value>>>,
    pending_context: Mutex<Option<String>>,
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

    pub(super) fn stage_context(&self, text: &str) {
        *self.pending_context.lock().unwrap() = Some(text.into());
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
            if event == LifecycleEvent::BeforeAgent {
                let context: Map<String, Value> = self
                    .pending_context
                    .lock()
                    .unwrap()
                    .as_deref()
                    .map(|text| ("context".into(), json!(text)))
                    .into_iter()
                    .collect();
                return LifecyclePass {
                    decision: LifecycleDecision::Response(context.clone()),
                    prompt_delivery: Some(PromptDelivery::new(
                        session.session_id,
                        context,
                        Vec::new(),
                    )),
                    plan_write: None,
                };
            }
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
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let pending = delivery.pending().expect("duplicate delivery reservation");
            if let Some(delivered) = pending.staged.get("context").and_then(Value::as_str) {
                let mut context = self.pending_context.lock().unwrap();
                assert_eq!(context.as_deref(), Some(delivered));
                *context = None;
            }
            self.trace.lock().unwrap().push("prompt delivered");
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}
