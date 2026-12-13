use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse};

use super::{manager_cases, ready};
use crate::pipeline::{
    DispatchError,
    health::{HealthMonitor, HealthStatus, ensure_daemon_ready},
};
use serde_json::{Value, json};

#[derive(Debug)]
enum Step {
    Cached(HealthStatus),
    Sleep(Duration),
    Check(bool),
    Restart {
        max_age: Duration,
        source: Option<String>,
    },
}

struct HealthScript(Mutex<VecDeque<Step>>);

impl HealthScript {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self(Mutex::new(steps.into_iter().collect()))
    }

    fn consume<T>(&self, check: impl FnOnce(&Step) -> T) -> T {
        let mut queue = self.0.lock().unwrap();
        let result = check(queue.front().expect("unexpected readiness call"));
        queue.pop_front();
        result
    }

    fn finished(&self) {
        assert!(
            self.0.lock().unwrap().is_empty(),
            "unconsumed readiness steps"
        );
    }
}

impl HealthMonitor for HealthScript {
    fn cached_status(&self) -> Result<HealthStatus, DispatchError> {
        self.consume(|step| match step {
            Step::Cached(status) => Ok(status.clone()),
            other => panic!("expected cached status call, recorded {other:?}"),
        })
    }

    fn check_now(&self) -> BoxFut<'_, Result<bool, DispatchError>> {
        Box::pin(async {
            self.consume(|step| match step {
                Step::Check(ready) => Ok(*ready),
                other => panic!("expected refresh call, recorded {other:?}"),
            })
        })
    }

    fn sleep(&self, duration: Duration) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.consume(|step| match step {
                Step::Sleep(expected) => assert_eq!(duration, *expected),
                other => panic!("expected delay call, recorded {other:?}"),
            })
        })
    }

    fn restart_source(&self, max_age: Duration) -> Result<Option<String>, DispatchError> {
        self.consume(|step| match step {
            Step::Restart {
                max_age: expected,
                source,
            } => {
                assert_eq!(max_age, *expected);
                Ok(source.clone())
            }
            other => panic!("expected restart check, recorded {other:?}"),
        })
    }
}

fn status(ready: bool, status: &str, reason: Option<&str>) -> Step {
    Step::Cached(HealthStatus {
        ready,
        status: status.into(),
        reason: reason.map(str::to_owned),
    })
}

fn unavailable_steps(critical: bool, restart: Option<&str>) -> Vec<Step> {
    let mut steps = vec![status(false, "starting", None)];
    if critical {
        for millis in [500, 1000, 2000] {
            steps.push(Step::Sleep(Duration::from_millis(millis)));
            steps.push(Step::Check(false));
        }
    } else {
        steps.push(Step::Check(false));
    }
    steps.push(status(false, "unhealthy", Some("storage offline")));
    steps.push(Step::Restart {
        max_age: Duration::from_secs(120),
        source: restart.map(str::to_owned),
    });
    steps
}

#[test]
fn health_gate_preserves_python_retry_schedule() {
    let (script, kind, expected) = recorded_health("critical-recovers-on-second-check");
    assert_eq!(
        observed_response(ready(ensure_daemon_ready(&script, kind))),
        expected
    );
    script.finished();
    for event_type in [
        HookEventType::SessionEnd,
        HookEventType::PreCompact,
        HookEventType::AfterAgent,
        HookEventType::Stop,
    ] {
        let script = HealthScript::new([
            status(false, "starting", None),
            Step::Sleep(Duration::from_millis(500)),
            Step::Check(false),
            Step::Sleep(Duration::from_secs(1)),
            Step::Check(true),
        ]);
        assert_eq!(
            ready(ensure_daemon_ready(&script, event_type)),
            Ok(None),
            "{event_type:?}"
        );
        script.finished();
    }
}

#[test]
fn health_gate_ordinary_refresh_once_and_cached_ready_skips_refresh() {
    let (script, kind, expected) = recorded_health("ordinary-refresh-once");
    assert_eq!(
        observed_response(ready(ensure_daemon_ready(&script, kind))),
        expected
    );
    script.finished();

    let script = HealthScript::new([status(true, "healthy", None)]);
    assert_eq!(
        ready(ensure_daemon_ready(&script, HookEventType::Stop)),
        Ok(None)
    );
    script.finished();
}

#[test]
fn health_gate_stop_and_after_agent_block_after_all_retries() {
    let (script, kind, expected) = recorded_health("unavailable-stop-blocks");
    assert_eq!(
        observed_response(ready(ensure_daemon_ready(&script, kind))),
        expected
    );
    script.finished();
    let script = HealthScript::new(unavailable_steps(true, None));
    assert_eq!(
        ready(ensure_daemon_ready(&script, HookEventType::AfterAgent)),
        Ok(Some(HookResponse {
            decision: HookDecision::Block,
            reason: Some("Daemon unhealthy: storage offline".into()),
            ..Default::default()
        }))
    );
    script.finished();
}

#[test]
fn health_gate_other_unavailable_hooks_retain_delivery() {
    for (event_type, critical) in [
        (HookEventType::SessionStart, true),
        (HookEventType::SessionEnd, true),
        (HookEventType::PreCompact, true),
        (HookEventType::AfterTool, false),
    ] {
        let script = HealthScript::new(unavailable_steps(critical, None));
        assert_eq!(
            ready(ensure_daemon_ready(&script, event_type)),
            Err(DispatchError::DaemonNotReady {
                status: "unhealthy".into(),
                reason: Some("storage offline".into()),
            }),
            "{event_type:?}"
        );
        script.finished();
    }
}

#[test]
fn health_gate_restart_intent_retains_even_stop_and_after_agent() {
    let (script, kind, expected) = recorded_health("restart-retains-stop");
    assert_eq!(
        observed_response(ready(ensure_daemon_ready(&script, kind))),
        expected
    );
    script.finished();
    for (event_type, critical) in [
        (HookEventType::AfterAgent, true),
        (HookEventType::SessionStart, true),
        (HookEventType::BeforeTool, false),
    ] {
        let script = HealthScript::new(unavailable_steps(critical, Some("cutover")));
        assert_eq!(
            ready(ensure_daemon_ready(&script, event_type)),
            Err(DispatchError::DaemonNotReady {
                status: "restarting (cutover)".into(),
                reason: Some("storage offline".into()),
            }),
            "{event_type:?}"
        );
        script.finished();
    }
}

fn recorded_health(id: &str) -> (HealthScript, HookEventType, Value) {
    let cases = manager_cases();
    let row = cases["health"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .expect("recorded health row");
    let mut refresh = row["refresh"].as_array().unwrap().iter();
    let calls = row["expect"]["calls"].as_array().unwrap();
    let steps = calls
        .iter()
        .map(|call| match call.as_str() {
            Some("cached") => status(false, "unhealthy", row["reason"].as_str()),
            Some("check") => Step::Check(refresh.next().unwrap().as_bool().unwrap()),
            Some("restart") => Step::Restart {
                max_age: Duration::from_secs(120),
                source: row["restart"].as_str().map(str::to_owned),
            },
            None => Step::Sleep(Duration::from_secs_f64(
                call.as_f64().expect("recorded wait"),
            )),
            other => panic!("unknown recorded health call {other:?}"),
        })
        .collect::<Vec<_>>();
    assert!(
        refresh.next().is_none(),
        "unconsumed recorded refresh inputs"
    );
    let kind = HookEventType::from_wire(row["event_type"].as_str().unwrap()).unwrap();
    let mut expected = row["expect"].as_object().unwrap().clone();
    expected.remove("calls");
    (HealthScript::new(steps), kind, Value::Object(expected))
}

fn observed_response(result: Result<Option<HookResponse>, DispatchError>) -> Value {
    match result {
        Ok(Some(response)) => {
            json!({"decision":response.decision.as_str(), "reason":response.reason, "raised":null})
        }
        Ok(None) => json!({"decision":null, "reason":null, "raised":null}),
        Err(error) => json!({"decision":null, "reason":null, "raised":error.to_string()}),
    }
}

#[test]
fn health_gate_empty_reason_blocks_with_unknown() {
    let (script, kind, expected) = recorded_health("empty-health-reason-blocks-with-unknown");
    assert_eq!(
        observed_response(ready(ensure_daemon_ready(&script, kind))),
        expected
    );
    script.finished();
}
