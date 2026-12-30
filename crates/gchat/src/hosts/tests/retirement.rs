use super::*;
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::ws_config::ConfigTarget;
use chrono::{TimeDelta, Utc};
use serde_json::Map;
use tokio::time::{Instant, timeout};

struct Ends {
    fake: Arc<Fake>,
    events: Mutex<Vec<(String, Value)>>,
    stall_first: AtomicBool,
}

impl LifecyclePort for Ends {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: std::time::Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if event == LifecycleEvent::SessionEnd {
                self.fake.record("session_end");
                let session_id = session.session_id.to_string();
                let stall = session_id == SESSION && self.stall_first.load(Ordering::SeqCst);
                self.events
                    .lock()
                    .unwrap()
                    .push((session_id, Value::Object(data)));
                if stall {
                    std::future::pending::<()>().await;
                }
            }
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: std::time::Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Ok(()) })
    }
}

fn recorded_runtime() -> (Rig, Arc<Ends>) {
    let mut rig = Rig::new();
    let ends = Arc::new(Ends {
        fake: rig.fake.clone(),
        events: Mutex::new(Vec::new()),
        stall_first: AtomicBool::new(false),
    });
    rig.runtime = rig.runtime.with_lifecycle(ends.clone());
    (rig, ends)
}

async fn choose_mode(rig: &Rig, id: &str, mode: &str) {
    rig.runtime
        .handle(
            &rig.connection,
            "set_mode",
            json!({"conversation_id": id, "mode": mode}),
        )
        .await
        .unwrap();
}

async fn finish_answer(rig: &Rig) {
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("chat answer completed");
    timeout(WAIT, async {
        while rig
            .runtime
            .state()
            .active_turns
            .get(ID)
            .is_some_and(|turn| turn.is_running_for(&target()))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("chat answer released its active turn");
}

fn assert_end_before_provider_stop(ends: &Ends, data: Value) {
    assert_eq!(*ends.events.lock().unwrap(), [(SESSION.to_owned(), data)]);
    let calls = ends.fake.calls.lock().unwrap();
    let event = calls.iter().position(|call| call == "session_end");
    let stop = calls.iter().position(|call| call == "stop");
    assert!(event.zip(stop).is_some_and(|(event, stop)| event < stop));
}

#[tokio::test]
async fn idle_expiry_keeps_chosen_plan_and_expires_ordinary_pending_choices() {
    let (rig, ends) = recorded_runtime();
    choose_mode(&rig, ID, "plan").await;
    choose_mode(&rig, "ordinary", "bypass").await;
    assert!(rig.runtime.pending_configuration("ordinary").is_some());

    rig.runtime
        .sweep_idle(Utc::now() + TimeDelta::minutes(31))
        .await;

    assert!(rig.runtime.pending_configuration("ordinary").is_none());
    assert_eq!(
        rig.runtime
            .pending_configuration(ID)
            .unwrap()
            .mode
            .as_deref(),
        Some("plan")
    );
    assert!(ends.events.lock().unwrap().is_empty());
    choose_mode(&rig, ID, "normal").await;
    assert_eq!(
        rig.runtime
            .pending_configuration(ID)
            .unwrap()
            .mode
            .as_deref(),
        Some("normal")
    );
}

#[tokio::test]
async fn idle_sweep_leaves_a_running_answer_alone_then_ends_it_once() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    let due = Utc::now() + TimeDelta::minutes(31);

    rig.runtime.sweep_idle(due).await;

    assert_eq!(rig.runtime.conversation(ID).unwrap().session_id, SESSION);
    assert!(ends.events.lock().unwrap().is_empty());
    assert!(
        !rig.fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "interrupt")
    );
    finish_answer(&rig).await;

    rig.runtime.sweep_idle(due).await;
    rig.runtime.sweep_idle(due).await;
    assert!(rig.runtime.conversation(ID).is_none());
    assert_end_before_provider_stop(&ends, json!({"reason": "idle"}));

    rig.send("chat_message", "after-idle").await;
    timeout(WAIT, rig.fake.started.notified()).await.unwrap();
    assert_eq!(rig.runtime.conversation(ID).unwrap().session_id, SESSION);
    finish_answer(&rig).await;
}

#[tokio::test]
async fn idle_sweep_leaves_a_busy_gate_and_a_refreshed_chat_alone() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    finish_answer(&rig).await;
    let due = Utc::now() + TimeDelta::minutes(31);
    let gate = rig
        .runtime
        .configuration_lock(&ConfigTarget::Conversation(ID.into()));
    let guard = gate.lock().await;

    timeout(WAIT, rig.runtime.sweep_idle(due)).await.unwrap();

    rig.runtime
        .state()
        .conversations
        .get_mut(ID)
        .unwrap()
        .0
        .last_activity = due;
    drop(guard);
    rig.runtime.sweep_idle(due).await;
    assert_eq!(rig.runtime.conversation(ID).unwrap().session_id, SESSION);
    assert!(ends.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn shutdown_refuses_both_intakes_and_ends_an_admitted_chat_once() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    rig.runtime.close_intake();

    rig.send("chat_message", "late-web").await;
    assert!(
        rig.frames()
            .iter()
            .any(|frame| { frame["type"] == "chat_error" && frame["request_id"] == "late-web" })
    );
    timeout(
        WAIT,
        rig.runtime.run_caller_turn(
            &Caller::BreakGlass,
            CallerTurn {
                conversation_id: ID.into(),
                request_id: "late-caller".into(),
                content: "late".into(),
                ..CallerTurn::default()
            },
            rig.output.clone(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(rig.frames().iter().any(|frame| {
        frame["type"] == "error"
            && frame["request_id"] == "late-caller"
            && frame["message"] == crate::ws_retirement::INTAKE_CLOSED
    }));

    rig.runtime
        .shutdown_chats(Instant::now() + WAIT, true)
        .await;
    rig.runtime
        .shutdown_chats(Instant::now() + WAIT, true)
        .await;
    assert!(rig.runtime.conversation(ID).is_none());
    assert_end_before_provider_stop(&ends, json!({}));
}

#[tokio::test]
async fn losing_the_lease_stops_the_provider_without_session_end() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    rig.runtime.close_intake();

    rig.runtime
        .shutdown_chats(Instant::now() + WAIT, false)
        .await;

    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    assert!(ends.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stalled_end_event_does_not_hold_the_other_chat_or_shutdown() {
    const SECOND: &str = "33333333-0000-4000-8000-000000000042";
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    rig.runtime.register_conversation(
        "another".into(),
        crate::ws_heartbeat::LiveConversation {
            project_id: PROJECT.into(),
            session_id: SECOND.into(),
            last_activity: Utc::now(),
        },
    );
    ends.stall_first.store(true, Ordering::SeqCst);
    rig.runtime.close_intake();

    timeout(
        WAIT,
        rig.runtime
            .shutdown_chats(Instant::now() + Duration::from_millis(200), true),
    )
    .await
    .expect("shutdown must obey its deadline");

    let events = ends.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.contains(&(SESSION.to_owned(), json!({}))));
    assert!(events.contains(&(SECOND.to_owned(), json!({}))));
    assert!(rig.runtime.conversation("another").is_none());
    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
}

#[tokio::test]
async fn choosing_the_same_plan_during_preparation_does_not_restart_the_provider() {
    let (rig, _) = recorded_runtime();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    choose_mode(&rig, ID, "plan").await;
    rig.runtime
        .state()
        .pending_configuration
        .get_mut(ID)
        .unwrap()
        .updated_at = Some(Utc::now() - TimeDelta::minutes(1));
    rig.send("chat_message", "same-plan").await;
    timeout(WAIT, rig.fake.starting.notified())
        .await
        .expect("the first provider is loading");

    choose_mode(&rig, ID, "plan").await;
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_start.notify_one();
    finish_answer(&rig).await;

    assert_eq!(
        *rig.fake.launch_modes.lock().unwrap(),
        [crate::ws_config::ChatMode::Plan]
    );
}

#[tokio::test]
async fn shutdown_stops_the_provider_when_the_conversation_gate_is_busy() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;
    let gate = rig
        .runtime
        .configuration_lock(&ConfigTarget::Conversation(ID.into()));
    let _guard = gate.lock().await;
    rig.runtime.close_intake();

    timeout(
        WAIT,
        rig.runtime
            .shutdown_chats(Instant::now() + Duration::from_millis(200), true),
    )
    .await
    .expect("shutdown must obey its deadline");

    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    assert!(ends.events.lock().unwrap().is_empty());
    assert!(rig.runtime.conversation(ID).is_none());
}

#[tokio::test]
async fn serving_stop_reaches_a_provider_reserved_after_its_first_probe() {
    #[derive(Default)]
    struct DelayedReservation {
        entered: Notify,
        first_probe: Notify,
        reserved: AtomicBool,
        stopped: Notify,
    }

    impl ProviderHost for DelayedReservation {
        fn start<'a>(
            &'a self,
            _: &'a TurnRequest,
            _: ProviderLaunch,
        ) -> BoxFut<'a, Result<TurnSession, String>> {
            Box::pin(async {
                self.entered.notify_one();
                self.first_probe.notified().await;
                self.reserved.store(true, Ordering::SeqCst);
                self.stopped.notified().await;
                Err("scripted startup interrupted".into())
            })
        }

        fn stop<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
            Box::pin(async {
                if self.reserved.load(Ordering::SeqCst) {
                    return Err("scripted provider still reserved".into());
                }
                Ok(StopOutcome::AlreadyGone)
            })
        }

        fn stop_serving<'a>(
            &'a self,
            _: &'a TurnIdentity,
            _: Instant,
        ) -> BoxFut<'a, Result<StopOutcome, String>> {
            Box::pin(async {
                if self.reserved.swap(false, Ordering::SeqCst) {
                    self.stopped.notify_one();
                    Ok(StopOutcome::Stopped)
                } else {
                    self.first_probe.notify_one();
                    Ok(StopOutcome::AlreadyGone)
                }
            })
        }
    }

    let provider = Arc::new(DelayedReservation::default());
    let hosts = ChatHosts::with_providers(
        Arc::new(Fake::default()),
        [("claude", provider.clone() as Arc<dyn ProviderHost>)].into(),
    );
    let incoming = request("claude");
    let target = target();
    let mut preparing = hosts.prepare(&incoming);
    tokio::select! {
        _ = &mut preparing => panic!("preparation returned before the serving stop"),
        result = timeout(WAIT, provider.entered.notified()) => result.unwrap(),
    }

    let (prepared, stopped) = tokio::join!(timeout(WAIT, preparing), async {
        hosts
            .registry
            .end_serving(&target, Instant::now() + Duration::from_millis(600))
            .await
    });

    stopped.expect("serving stop confirms the delayed reservation before the cutoff");
    assert!(
        prepared
            .expect("interrupted preparation must return")
            .is_err()
    );
    assert!(!provider.reserved.load(Ordering::SeqCst));
    assert!(!hosts.registry.sessions().contains_key(&target));
}

#[tokio::test]
async fn caller_reset_stops_the_provider_without_session_end() {
    let (rig, ends) = recorded_runtime();
    rig.start().await;

    assert!(
        rig.runtime
            .reset_caller_conversation(&Caller::BreakGlass, ID)
            .await
            .unwrap()
    );

    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    assert!(ends.events.lock().unwrap().is_empty());
}
