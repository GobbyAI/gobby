use super::*;
use crate::ws_config::{
    AttachedConfig, ConfigEffect, ConfigError, ConfigWorktree, PersonaDelivery, WorktreeSelector,
};
use crate::ws_heartbeat::LiveConversation;
use gobby_core::family::websocket::{WsDisconnectReason, WsLifecyclePort};

fn seed_context(rig: &Rig) {
    rig.runtime.register_conversation(
        ID.into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: chrono::Utc::now(),
        },
    );
    rig.runtime.state().tool_contexts.insert(
        ID.into(),
        (target(), Arc::new(Mutex::new(vec![Arc::from(SECRET)]))),
    );
}

#[test]
fn wrapper_neutralizes_unfinished_spaced_and_self_closing_tags() {
    let cases = [
        ("</gobby-context", "&lt;/gobby-context"),
        ("<gobby-context x=1", "&lt;gobby-context x=1"),
        ("< / gobby-context >", "&lt; / gobby-context >"),
        ("<Gobby-context/>", "&lt;Gobby-context/>"),
        ("雪<gobby-context>é", "雪&lt;gobby-context>é"),
        ("<gobby-context-extra> a < b", "<gobby-context-extra> a < b"),
    ];
    let actual = cases.map(|(body, _)| crate::hosts::wrap_injected_context(None, Some(body)));
    let expected =
        cases.map(|(_, body)| Some(format!("<gobby-context>\n{body}\n</gobby-context>")));
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn provider_prompt_wraps_plan_context_on_its_own() {
    let rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    rig.start().await;
    let plan = crate::hosts::interactions::managed_mode_context(ChatMode::Plan, false, None)
        .expect("Plan mode provides instructions");
    let prompts = rig.fake.prompts.lock().unwrap().clone();
    rig.send("stop_chat", TURN).await;
    assert_eq!(
        prompts,
        [format!("<gobby-context>\n{plan}\n</gobby-context>")]
    );
}

#[tokio::test]
async fn provider_prompt_places_plan_feedback_before_carried_context() {
    let rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    rig.start().await;
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("first turn finishes");
    seed_context(&rig);
    let feedback = "Revise the previous plan";
    let host = rig.hosts.session(&target()).expect("live host");
    host.state().plan.request_changes(Some(feedback));
    rig.start().await;
    rig.fake.finish.notify_one();
    frames.clear();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("next turn finishes");

    let plan =
        crate::hosts::interactions::managed_mode_context(ChatMode::Plan, false, Some(feedback))
            .expect("Plan mode provides instructions");
    assert_eq!(
        rig.fake.prompts.lock().unwrap().last(),
        Some(&format!(
            "<gobby-context>\n{plan}\n\n{SECRET}\n</gobby-context>"
        ))
    );
}

#[test]
fn runtime_shutdown_releases_waiters_without_spawning_an_interrupt() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rig = Rig::new();
    let callbacks = runtime.block_on(rig.start());
    let mut approval = Box::pin(callbacks.approval(TURN, "a", "Write"));
    runtime.block_on(async {
        tokio::select! {
            _ = &mut approval => panic!("provider returned early"),
            result = super::interactions::wait_for_prompt(&rig) => result.unwrap(),
        }
    });
    drop(runtime);
    assert!(callbacks.hooks(TURN).is_err());
    let replacement = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert!(
        replacement
            .block_on(async { tokio::time::timeout(WAIT, approval).await.unwrap().is_err() })
    );
    assert!(!rig.fake.calls().iter().any(|call| call == "interrupt"));
}

#[tokio::test]
async fn clear_delete_and_reset_drop_context_before_identity_reuse() {
    for operation in ["clear_chat", "delete_chat", "reset"] {
        let rig = Rig::new();
        rig.hosts
            .prepare(&request("claude"))
            .await
            .expect("live chat");
        seed_context(&rig);
        if operation == "reset" {
            assert!(
                rig.runtime
                    .reset_caller_conversation(&Caller::BreakGlass, ID)
                    .await
                    .unwrap()
            );
        } else {
            rig.send(operation, TURN).await;
        }
        assert!(rig.runtime.conversation(ID).is_none());
        assert!(!rig.runtime.state().tool_contexts.contains_key(ID));
    }
}

#[tokio::test]
async fn callbacks_follow_only_the_current_turn() {
    for fail in [false, true] {
        let rig = Rig::new();
        rig.hosts
            .prepare(&request("claude"))
            .await
            .expect("session before turn");
        assert!(rig.hosts.callbacks(&target()).is_none());
        let callbacks = rig.start().await;
        assert!(callbacks.hooks(TURN).is_ok());
        assert!(callbacks.hooks("other").is_err());
        rig.fake.stream_failed.store(fail, Ordering::SeqCst);
        rig.fake.finish.notify_one();
        tokio::time::timeout(WAIT, async {
            while callbacks.hooks(TURN).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("finished stream must revoke callbacks");
        assert!(callbacks.hooks(TURN).is_err());
        rig.send("chat_message", "second").await;
        tokio::time::timeout(WAIT, rig.fake.started.notified())
            .await
            .unwrap();
        assert!(callbacks.hooks(TURN).is_err());
        let second = rig.hosts.callbacks(&target()).unwrap();
        assert!(second.hooks("second").is_ok());
    }
}

#[tokio::test]
async fn disconnect_and_configuration_cancel_interrupt_once_and_revoke_hooks() {
    for disconnect in [false, true] {
        let rig = Rig::new();
        let callbacks = rig.start().await;
        if disconnect {
            rig.runtime.disconnect_turns(rig.connection.id).await;
        } else {
            let live = rig.runtime.conversation(ID).unwrap();
            rig.runtime
                .cancel_configured_turn(ID, &live)
                .await
                .expect("cancel configured turn");
        }
        tokio::time::timeout(WAIT, rig.fake.interrupted.notified())
            .await
            .unwrap();
        assert!(callbacks.hooks(TURN).is_err());
        assert_eq!(
            rig.fake
                .calls()
                .iter()
                .filter(|call| *call == "interrupt")
                .count(),
            1
        );
        assert!(rig.pending().await.is_none());
    }
}

async fn assert_successor_waits(rig: &Rig, mut next: std::pin::Pin<&mut impl Future<Output = ()>>) {
    for _ in 0..20 {
        tokio::select! {
            biased;
            () = &mut next => panic!("successor returned while interrupt was held"),
            () = tokio::task::yield_now() => {}
        }
        assert!(!rig.fake.calls().iter().any(|call| call == "stream second"));
    }
}

#[tokio::test]
async fn stop_and_supersede_join_the_guard_interrupt_before_a_successor() {
    for stop in [false, true] {
        let rig = Rig::new();
        let callbacks = rig.start().await;
        rig.fake.hold_interrupt.store(true, Ordering::SeqCst);
        let mut next = Box::pin(async {
            if stop {
                rig.send("stop_chat", TURN).await;
            }
            rig.send("chat_message", "second").await;
        });
        tokio::select! {
            () = &mut next => panic!("successor returned while interrupt was held"),
            result = tokio::time::timeout(WAIT, rig.fake.interrupted.notified()) => result.unwrap(),
        }
        assert!(callbacks.hooks(TURN).is_err());
        assert_successor_waits(&rig, next.as_mut()).await;
        rig.fake.resume_interrupt.notify_one();
        tokio::time::timeout(WAIT, next).await.unwrap();
        tokio::time::timeout(WAIT, rig.fake.started.notified())
            .await
            .unwrap();
        let calls = rig.fake.calls();
        assert_eq!(calls.iter().filter(|call| *call == "interrupt").count(), 1);
        assert!(!calls.iter().any(|call| call == "stop"));
        assert!(calls.ends_with(&["stream second".into()]));
    }
}

pub(super) const ORPHAN_CANCEL: &str = "orphan-cancel";

pub(super) async fn emit_orphan_before_stop(
    output: &mut TurnOutput<'_>,
) -> Result<(), TurnStreamError> {
    use crate::turn_output::{ToolResultEvent, TurnEvent};

    output
        .event(TurnEvent::ToolResult(ToolResultEvent {
            tool_call_id: "cancelled-orphan".into(),
            success: true,
            result: Some(json!("orphan result")),
            error: None,
            locations: None,
            content_blocks: None,
            raw_output: None,
        }))
        .await
        .map_err(|_| TurnStreamError::OutputClosed)?;
    output
        .chunk(TurnChunk {
            content: "ready to stop".into(),
            content_blocks: Vec::new(),
        })
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

#[tokio::test]
async fn cancelling_discards_buffered_orphan_results_before_a_successor() {
    let rig = Rig::new();
    rig.send("chat_message", ORPHAN_CANCEL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["content"] == "ready to stop")
        .await
        .expect("orphan has reached the output boundary");
    rig.send("stop_chat", ORPHAN_CANCEL).await;
    rig.send("chat_message", "after-orphan-cancel").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| {
        frame["request_id"] == "after-orphan-cancel" && frame["done"] == true
    })
    .await
    .expect("successor has completed");
    assert!(rig.fake.calls().iter().any(|call| call == "interrupt"));
    assert!(
        frames
            .iter()
            .all(|frame| frame["tool_call_id"] != "cancelled-orphan")
    );
}

#[tokio::test(start_paused = true)]
async fn failed_or_late_interrupt_stops_the_session_before_restart() {
    for late in [false, true] {
        let rig = Rig::new();
        rig.start().await;
        rig.fake.interrupt_failed.store(!late, Ordering::SeqCst);
        rig.fake.hold_interrupt.store(late, Ordering::SeqCst);
        let start = tokio::time::Instant::now();
        rig.send("stop_chat", TURN).await;
        if late {
            assert_eq!(start.elapsed(), Duration::from_secs(5));
        }
        assert!(
            rig.fake
                .calls()
                .ends_with(&["interrupt".into(), "stop".into()])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn clear_and_delete_wait_for_stop_and_retry_after_failure() {
    for (kind, expected) in [
        ("clear_chat", "chat_cleared"),
        ("delete_chat", "chat_deleted"),
    ] {
        for late in [false, true] {
            let rig = Rig::new();
            let callbacks = rig.start().await;
            rig.frames();
            rig.fake.stop_failed.store(!late, Ordering::SeqCst);
            rig.fake.hold_stop.store(late, Ordering::SeqCst);
            let start = tokio::time::Instant::now();
            rig.send(kind, TURN).await;
            if late {
                assert_eq!(start.elapsed(), Duration::from_secs(10));
            }
            assert_eq!(rig.frames()[0]["type"], "error");
            assert!(rig.runtime.conversation(ID).is_some());
            assert!(callbacks.hooks(TURN).is_err());
            rig.fake.hold_stop.store(false, Ordering::SeqCst);
            rig.fake.stop_failed.store(false, Ordering::SeqCst);
            rig.send(kind, TURN).await;
            assert_eq!(rig.frames()[0]["type"], expected);
            assert!(rig.runtime.conversation(ID).is_none());
        }
    }
}

#[tokio::test]
async fn dropped_clear_or_delete_handler_leaves_owned_teardown_running() {
    for kind in ["clear_chat", "delete_chat"] {
        let rig = Rig::new();
        rig.start().await;
        rig.frames();
        rig.fake.hold_stop.store(true, Ordering::SeqCst);
        let mut clear = Box::pin(rig.send(kind, TURN));
        tokio::select! {
            () = &mut clear => panic!("teardown returned before stop"),
            result = tokio::time::timeout(WAIT, rig.fake.stopped.notified()) => result.unwrap(),
        }
        assert!(rig.frames().is_empty());
        drop(clear);
        rig.fake.resume_stop.notify_one();
        tokio::time::timeout(WAIT, async {
            while rig.runtime.conversation(ID).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned teardown must finish");
        assert!(rig.frames().is_empty());
    }
}

#[tokio::test]
async fn failed_stop_blocks_reuse_until_the_provider_is_gone() {
    for path in ["clear", "supersede", "disconnect"] {
        let rig = Rig::new();
        rig.start().await;
        rig.fake.stop_failed.store(true, Ordering::SeqCst);
        rig.fake.interrupt_failed.store(true, Ordering::SeqCst);
        match path {
            "clear" => rig.send("clear_chat", TURN).await,
            "supersede" => rig.send("chat_message", "rejected").await,
            _ => rig.runtime.disconnect_turns(rig.connection.id).await,
        }
        tokio::time::timeout(WAIT, rig.fake.stopped.notified())
            .await
            .unwrap();
        let before = rig.fake.calls().len();
        rig.send("chat_message", "blocked").await;
        rig.receive_frames(&mut Vec::new(), |frame| {
            frame["request_id"] == "blocked" && frame["type"] == "chat_error"
        })
        .await
        .expect("the unconfirmed stop must refuse the blocked request");
        let calls = rig.fake.calls();
        assert_eq!(
            calls[before..]
                .iter()
                .filter(|call| *call == "stop")
                .count(),
            1,
            "the blocked request must retry the provider stop once after {path}"
        );
        assert!(
            !calls[before..]
                .iter()
                .any(|call| call.starts_with("stream "))
        );
        rig.fake.stop_failed.store(false, Ordering::SeqCst);
        rig.fake.already_gone.store(true, Ordering::SeqCst);
        rig.send("chat_message", "recovered").await;
        tokio::time::timeout(WAIT, rig.fake.started.notified())
            .await
            .unwrap();
        let calls = rig.fake.calls();
        assert!(calls[before..].iter().any(|call| call == "already gone"));
        assert!(calls.ends_with(&["stream recovered".into()]));
    }
}

#[tokio::test]
async fn successor_waits_for_a_dropped_caller_turn_to_finish_interrupting() {
    let rig = Rig::new();
    let caller = Caller::BreakGlass;
    let mut first = Box::pin(rig.runtime.run_caller_turn(
        &caller,
        CallerTurn {
            conversation_id: ID.into(),
            request_id: TURN.into(),
            content: "hello".into(),
            ..Default::default()
        },
        rig.output.clone(),
    ));
    tokio::select! {
        _ = &mut first => panic!("caller returned before provider was ready"),
        result = tokio::time::timeout(WAIT, rig.fake.started.notified()) => result.unwrap(),
    }
    rig.fake.hold_interrupt.store(true, Ordering::SeqCst);
    drop(first);
    tokio::time::timeout(WAIT, rig.fake.interrupted.notified())
        .await
        .unwrap();
    let mut next = Box::pin(rig.send("chat_message", "second"));
    assert_successor_waits(&rig, next.as_mut()).await;
    rig.fake.resume_interrupt.notify_one();
    tokio::time::timeout(WAIT, next).await.unwrap();
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|call| *call == "interrupt")
            .count(),
        1
    );
}

#[tokio::test]
async fn reset_refuses_pending_interactions_and_reloads_stored_keys() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let pending = callbacks.approval(TURN, "a", "Write");
    let reset = async {
        super::interactions::wait_for_prompt(&rig).await.unwrap();
        assert!(
            rig.runtime
                .reset_caller_conversation(&Caller::BreakGlass, ID)
                .await
                .unwrap()
        );
    };
    let (answer, ()) = tokio::join!(pending, reset);
    assert!(answer.is_err());
    assert!(rig.pending().await.is_none());
    assert!(callbacks.hooks(TURN).is_err());
    rig.send("chat_message", "again").await;
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    assert!(rig.pending().await.is_none());
    assert!(callbacks.hooks(TURN).is_err());
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
}

impl crate::ws_config::ConfigHost for Fake {
    fn attached<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        panic!("unexpected attached lookup")
    }

    fn worktree<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        assert!(matches!(selector, WorktreeSelector::Id("fixture-worktree")));
        Box::pin(async {
            Ok(ConfigWorktree {
                path: "fixture-worktree".into(),
                branch: Some("fixture-branch".into()),
            })
        })
    }

    fn validate_agent<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: Option<&'a str>,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        assert_eq!(name, "fixture-agent");
        Box::pin(async { Ok(()) })
    }

    fn apply<'a>(
        &'a self,
        caller: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            match effect {
                ConfigEffect::CancelTurn { .. } => self.record("cancel"),
                ConfigEffect::PersistIdle { .. } => self.record("store"),
                ConfigEffect::SyncLiveMode { .. } => {
                    self.record("sync mode");
                    if self.refuse_mode_sync.load(Ordering::SeqCst) {
                        return Err(ConfigError {
                            code: "ERROR",
                            message: "fixture mode sync refused".into(),
                        });
                    }
                }
                ConfigEffect::ReleasePlanAsRequestChanges { .. } => self.record("release plan"),
                ConfigEffect::PersistModeVariables { session_id, mode } => {
                    self.record("persist mode");
                    if self.record_preparation_modes.load(Ordering::SeqCst) {
                        if self.hold_mode_persist.swap(false, Ordering::SeqCst) {
                            self.mode_persisting.notify_one();
                            self.resume_mode_persist.notified().await;
                        }
                        if self.refuse_mode_persist.load(Ordering::SeqCst) {
                            return Err(ConfigError {
                                code: "ERROR",
                                message: "fixture mode persist refused".into(),
                            });
                        }
                        *self.persisted_mode.lock().unwrap() = Some(mode);
                        self.mode_writes.lock().unwrap().push((
                            caller.clone(),
                            session_id.into(),
                            mode,
                        ));
                    }
                }
                ConfigEffect::StopConversation { .. } => {
                    self.record("stop conversation");
                    let hosts = self.switch_hosts.lock().unwrap().upgrade();
                    if let Some(hosts) = hosts {
                        hosts
                            .end(&target(), TurnEnd::Reset)
                            .await
                            .map_err(|_| ConfigError {
                                code: "ERROR",
                                message: "stop failed".into(),
                            })?;
                    }
                    self.stopped.notify_one();
                    if self.hold_stop.load(Ordering::SeqCst) {
                        self.resume_stop.notified().await;
                    }
                    if self.stop_failed.load(Ordering::SeqCst) {
                        return Err(ConfigError {
                            code: "ERROR",
                            message: "stop failed".into(),
                        });
                    }
                }
                _ => panic!("unexpected effect"),
            }
            Ok(())
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        panic!("unexpected persona dispatch")
    }
}

pub(super) async fn switch(rig: &Rig, project: bool) {
    let (kind, frame) = if project {
        (
            "set_project",
            json!({"type":"set_project","conversation_id":ID,"project_id":"other"}),
        )
    } else {
        (
            "set_provider",
            json!({"type":"set_provider","conversation_id":ID,"provider":"codex"}),
        )
    };
    rig.runtime
        .handle(&rig.connection, kind, frame)
        .await
        .unwrap();
}

#[tokio::test]
async fn switch_stops_before_storing_and_drops_old_context() {
    for project in [false, true] {
        let rig = Rig::new();
        seed_context(&rig);
        rig.fake.stop_failed.store(true, Ordering::SeqCst);
        switch(&rig, project).await;
        assert_eq!(rig.fake.calls(), ["cancel", "stop conversation"]);
        assert_eq!(rig.frames()[0]["type"], "error");
        assert!(rig.runtime.conversation(ID).is_some());
        assert!(rig.runtime.state().tool_contexts.contains_key(ID));
        rig.fake.stop_failed.store(false, Ordering::SeqCst);
        switch(&rig, project).await;
        assert!(rig.fake.calls().ends_with(&[
            "cancel".into(),
            "stop conversation".into(),
            "store".into()
        ]));
        assert!(rig.runtime.conversation(ID).is_none());
        assert!(!rig.runtime.state().tool_contexts.contains_key(ID));
    }
}

#[tokio::test]
async fn dropped_switch_finishes_under_the_configuration_lock() {
    for project in [false, true] {
        let rig = Rig::new();
        seed_context(&rig);
        rig.fake.hold_stop.store(true, Ordering::SeqCst);
        let mut change = Box::pin(switch(&rig, project));
        tokio::select! {
            () = &mut change => panic!("switch returned before stop"),
            result = tokio::time::timeout(WAIT, rig.fake.stopped.notified()) => result.unwrap(),
        }
        drop(change);
        rig.runtime
            .disconnected(&rig.connection, WsDisconnectReason::SocketClose)
            .await
            .unwrap();
        rig.fake.resume_stop.notify_one();
        tokio::time::timeout(WAIT, async {
            while rig.runtime.conversation(ID).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("switch must finish after the socket closes");
        let lock = rig
            .runtime
            .configuration_lock(&crate::ws_config::ConfigTarget::Conversation(ID.into()));
        let _guard = tokio::time::timeout(WAIT, lock.lock()).await.unwrap();
        assert_eq!(
            rig.runtime.connection_conversation_id(rig.connection.id),
            None
        );
        assert!(
            rig.fake
                .calls()
                .ends_with(&["stop conversation".into(), "store".into()])
        );
        assert!(rig.frames().is_empty());
    }
}

#[tokio::test]
async fn late_end_of_an_abandoned_turn_leaves_the_successor_running() {
    for reason in [TurnEnd::Stop, TurnEnd::Superseded] {
        let rig = Rig::new();
        rig.start().await;
        let identity = target();
        let late = rig.hosts.end(&identity, reason);
        rig.runtime.disconnect_turns(rig.connection.id).await;
        rig.send("chat_message", "second").await;
        tokio::time::timeout(WAIT, rig.fake.started.notified())
            .await
            .unwrap();
        let callbacks = rig.hosts.callbacks(&target()).unwrap();
        assert!(callbacks.hooks("second").is_ok());
        tokio::time::timeout(WAIT, late).await.unwrap().unwrap();
        assert!(callbacks.hooks("second").is_ok());
        assert_eq!(
            rig.fake
                .calls()
                .iter()
                .filter(|call| *call == "interrupt")
                .count(),
            1
        );
    }
}
