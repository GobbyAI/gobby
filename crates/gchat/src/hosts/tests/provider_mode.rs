use super::*;
use crate::turn_hooks::ToolRefusal;
use crate::turn_output::TurnEvent;

const CEILING: &str = "provider-mode-ceiling";
const PLAN_CEILING: &str = "provider-plan-ceiling";
const RESELECT: &str = "provider-mode-user-reset";
const LOWER: &str = "provider-mode-user-lowers-ceiling";
const APPROVE: &str = "provider-mode-plan-approved";
const TIGHTEN: &str = "provider-mode-tighten-before-restore";
const RESTORED: &str = "provider-mode-restored";
const STALE_SET: &str = "stale-provider-set";
const STALE_CLEAR: &str = "stale-provider-clear";
const CURRENT_NORMAL: &str = "current-normal";
const CURRENT_PLAN: &str = "current-plan";

#[tokio::test]
async fn permission_state_tracks_plan_entry_and_invalidates_old_approval() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    let host = rig.hosts.session(&target()).expect("live host");
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Normal, false))
    );

    host.state()
        .plan
        .request_changes(Some("undelivered feedback"));
    callbacks.enter_plan(TURN).expect("tighten to Plan");
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, false))
    );
    assert_eq!(
        host.state().plan.feedback.as_deref(),
        Some("undelivered feedback")
    );

    host.state().plan.approve(ChatMode::Normal);
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, true))
    );
    callbacks.enter_plan(TURN).expect("start another plan");
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, false))
    );
    assert_eq!(host.state().plan.take_approved_mode(ChatMode::Normal), None);
    finish_probe(&rig).await;
}

#[tokio::test]
async fn refused_plan_entry_clears_approval_after_mode_settles() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    callbacks.enter_plan(TURN).expect("tighten to Plan");
    let host = rig.hosts.session(&target()).expect("live host");
    host.state().plan.approve(ChatMode::Normal);
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, true))
    );

    rig.runtime.state().unsettled_modes.insert(ID.into());
    assert!(matches!(
        callbacks.enter_plan(TURN),
        Err(ToolRefusal::Stopped)
    ));
    rig.runtime.state().unsettled_modes.remove(ID);

    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, false))
    );
    finish_probe(&rig).await;
}

#[tokio::test]
async fn plan_callbacks_refuse_stale_token_wrong_request_and_unsettled_mode() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    let stale = rig.start().await;
    finish_probe(&rig).await;
    let current = rig.start().await;

    for (callbacks, request) in [(&stale, TURN), (&current, "wrong-request")] {
        assert!(matches!(
            callbacks.permission_state(request),
            Err(ToolRefusal::Stopped)
        ));
        assert!(matches!(
            callbacks.enter_plan(request),
            Err(ToolRefusal::Stopped)
        ));
    }
    rig.runtime.state().unsettled_modes.insert(ID.into());
    assert!(matches!(
        current.permission_state(TURN),
        Err(ToolRefusal::Stopped)
    ));
    assert!(matches!(
        current.enter_plan(TURN),
        Err(ToolRefusal::Stopped)
    ));
    rig.runtime.state().unsettled_modes.remove(ID);
    assert_eq!(
        current.permission_state(TURN).ok(),
        Some((ChatMode::Normal, false))
    );
    finish_probe(&rig).await;
}

#[tokio::test]
async fn entering_plan_preserves_stored_mode_across_provider_restart() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    let calls_before = rig.fake.calls();
    callbacks.enter_plan(TURN).expect("tighten to Plan");
    assert_eq!(rig.fake.calls(), calls_before);
    assert_eq!(rig.fake.mode(), ChatMode::Normal);
    assert_eq!(
        rig.runtime.state().conversations[ID].1.mode,
        ChatMode::Normal
    );
    assert_eq!(
        callbacks.permission_state(TURN).ok(),
        Some((ChatMode::Plan, false))
    );
    finish_probe(&rig).await;

    rig.hosts.end(&target(), TurnEnd::Reset).await.unwrap();
    let restarted = rig.start().await;
    assert_eq!(
        restarted.permission_state(TURN).ok(),
        Some((ChatMode::Normal, false))
    );
    finish_probe(&rig).await;
}

async fn stale_mode_observations(reason: TurnEnd) -> Vec<(bool, ObservedGate)> {
    let mut observations = Vec::new();
    for (old_id, current_id) in [(STALE_SET, CURRENT_NORMAL), (STALE_CLEAR, CURRENT_PLAN)] {
        let old = Rig::new();
        old.fake.normal_mode.store(true, Ordering::SeqCst);
        old.send("chat_message", old_id).await;
        tokio::time::timeout(WAIT, old.fake.provider_mode_ready.notified())
            .await
            .expect("old provider reached its output pause");
        let old_host = old.hosts.session(&target()).expect("original host");
        let old_callbacks = old.hosts.callbacks(&target()).expect("original callbacks");

        // Revoke the real host guard while the old provider still owns its borrowed output.
        old.hosts.end(&target(), reason).await.unwrap();
        assert!(old_callbacks.hooks(old_id).is_err());
        let current = Rig::with_hosts(old.fake.clone(), old.hosts.clone());
        current.send("chat_message", current_id).await;
        current
            .receive_frames(&mut Vec::new(), |frame| {
                frame["content"] == "current mode ready"
            })
            .await
            .expect("successor provider reached its output pause");
        let current_host = current.hosts.session(&target()).expect("current host");
        assert_eq!(
            Arc::ptr_eq(&old_host, &current_host),
            matches!(reason, TurnEnd::Stop)
        );

        old.fake.resume_mode_probe.notify_one();
        tokio::time::timeout(WAIT, old.fake.provider_mode_ready.notified())
            .await
            .expect("old provider attempted a real output event");
        let callbacks = current
            .hosts
            .callbacks(&target())
            .expect("current callbacks");
        sample_gate(&current.fake, &callbacks, current_id, "after-stale-event")
            .await
            .unwrap();
        let gate = current
            .fake
            .mode_gate_results
            .lock()
            .unwrap()
            .pop()
            .unwrap();
        observations.push((provider_changes(&old.frames()).is_empty(), gate));
        finish_probe(&current).await;
    }
    observations
}

#[tokio::test]
async fn ended_turn_events_cannot_set_or_clear_the_current_restriction() {
    assert_eq!(
        stale_mode_observations(TurnEnd::Stop).await,
        [(true, ObservedGate::Ask), (true, ObservedGate::PlanRefusal)]
    );
}

#[tokio::test]
async fn replaced_host_events_cannot_set_or_clear_the_current_restriction() {
    assert_eq!(
        stale_mode_observations(TurnEnd::Clear).await,
        [(true, ObservedGate::Ask), (true, ObservedGate::PlanRefusal)]
    );
}

#[derive(Clone, Copy)]
pub(super) enum Probe {
    Ceiling,
    PlanCeiling,
    Reselect,
    Lower,
    Approve,
    Tighten,
    Restored,
    Stale(ChatMode),
    Current(ChatMode),
}

impl Probe {
    pub(super) fn from_request(id: &str) -> Option<Self> {
        match id {
            CEILING => Some(Self::Ceiling),
            PLAN_CEILING => Some(Self::PlanCeiling),
            RESELECT => Some(Self::Reselect),
            LOWER => Some(Self::Lower),
            APPROVE => Some(Self::Approve),
            TIGHTEN => Some(Self::Tighten),
            RESTORED => Some(Self::Restored),
            STALE_SET => Some(Self::Stale(ChatMode::Plan)),
            STALE_CLEAR => Some(Self::Stale(ChatMode::Normal)),
            CURRENT_NORMAL => Some(Self::Current(ChatMode::Normal)),
            CURRENT_PLAN => Some(Self::Current(ChatMode::Plan)),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ObservedGate {
    Ask,
    PlanRefusal,
    Other,
}

async fn sample_gate(
    fake: &Fake,
    callbacks: &Callbacks,
    request: &str,
    label: &str,
) -> Result<(), TurnStreamError> {
    let hooks = callbacks
        .hooks(request)
        .map_err(|_| TurnStreamError::Internal)?;
    let answer = hooks
        .before_tool(ToolCall {
            name: "Bash".into(),
            input: json!({"command": "pwd"}),
            tool_use_id: Some(label.into()),
        })
        .await;
    let observed = match answer.gate {
        ToolGate::Ask(_) => ObservedGate::Ask,
        ToolGate::Refuse(ToolRefusal::PlanMode) => ObservedGate::PlanRefusal,
        _ => ObservedGate::Other,
    };
    fake.mode_gate_results.lock().unwrap().push(observed);
    Ok(())
}

async fn mode(
    output: &mut TurnOutput<'_>,
    id: &str,
    mode: Option<ChatMode>,
) -> Result<(), TurnStreamError> {
    output
        .event(TurnEvent::SessionMode {
            provider_current_mode_id: id.into(),
            mode,
        })
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

pub(super) async fn drive(
    probe: Probe,
    fake: &Fake,
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
    request: &str,
) -> Result<(), TurnStreamError> {
    let sequence: &[(&str, Option<ChatMode>)] = match probe {
        Probe::Ceiling => &[
            ("yolo", Some(ChatMode::Bypass)),
            ("plan", Some(ChatMode::Plan)),
            ("unknown-provider-mode", None),
            ("bypass", Some(ChatMode::Bypass)),
            ("normal", Some(ChatMode::Normal)),
        ],
        Probe::PlanCeiling => &[
            ("yolo", Some(ChatMode::Bypass)),
            ("bypass", Some(ChatMode::Bypass)),
        ],
        Probe::Reselect | Probe::Approve | Probe::Tighten => &[("plan", Some(ChatMode::Plan))],
        Probe::Lower => &[("normal", Some(ChatMode::Normal))],
        Probe::Restored => return sample_gate(fake, callbacks, request, "restored").await,
        Probe::Stale(candidate) => {
            fake.provider_mode_ready.notify_one();
            fake.resume_mode_probe.notified().await;
            let _ = mode(output, candidate.as_str(), Some(candidate)).await;
            fake.provider_mode_ready.notify_one();
            return std::future::pending().await;
        }
        Probe::Current(candidate) => {
            if candidate == ChatMode::Plan {
                mode(output, "plan", Some(candidate)).await?;
            }
            return output
                .chunk(TurnChunk {
                    content: "current mode ready".into(),
                    content_blocks: Vec::new(),
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed);
        }
    };
    for &(id, mode_value) in sequence {
        mode(output, id, mode_value).await?;
        sample_gate(fake, callbacks, request, id).await?;
    }
    match probe {
        Probe::Reselect | Probe::Lower => {
            fake.provider_mode_ready.notify_one();
            fake.resume_mode_probe.notified().await;
        }
        Probe::Approve => {
            callbacks
                .plan(request, "mode-plan", interactions::plan())
                .await
                .map_err(|_| TurnStreamError::Internal)?;
        }
        _ => return Ok(()),
    }
    sample_gate(fake, callbacks, request, "after-gobby-choice").await?;
    if matches!(probe, Probe::Lower) {
        mode(output, "normal", Some(ChatMode::Normal)).await?;
        sample_gate(fake, callbacks, request, "after-provider-repeat").await?;
    }
    Ok(())
}

async fn finish_probe(rig: &Rig) -> Vec<Value> {
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true && frame["interrupted"] != true
    })
    .await
    .expect("mode probe finishes");
    frames
}

fn provider_changes(frames: &[Value]) -> Vec<(&str, &str)> {
    frames
        .iter()
        .filter(|frame| {
            frame["type"] == "mode_changed" && frame["reason"] == "acp_current_mode_update"
        })
        .map(|frame| {
            (
                frame["provider_current_mode_id"].as_str().unwrap(),
                frame["mode"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn provider_mode_change_reaches_both_live_sockets_before_done() {
    // A synchronous lock inversion would also stall a Tokio timer on the same thread.
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let frames = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let rig = Rig::new();
                rig.fake.normal_mode.store(true, Ordering::SeqCst);
                rig.send("chat_message", "bind-mode-peer").await;
                finish_probe(&rig).await;
                let peer = rig.bind_peer().await;

                rig.send("chat_message", TIGHTEN).await;
                let owner_frames = finish_probe(&rig).await;
                let peer_frames = std::mem::take(&mut *peer.0.lock().unwrap());
                (owner_frames, peer_frames)
            });
        send.send(frames).unwrap();
    });
    let (owner_frames, peer_frames) = receive
        .recv_timeout(WAIT * 3)
        .expect("mode delivery and stream completion must finish without a lock inversion");
    worker.join().unwrap();
    assert_eq!(provider_changes(&owner_frames), [("plan", "plan")]);
    assert_eq!(provider_changes(&peer_frames), [("plan", "plan")]);
    assert_eq!(peer_frames.last().unwrap()["done"], true);
}

#[tokio::test]
async fn provider_mode_never_exceeds_stored_ceiling_and_tool_gate_uses_effective_mode() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", CEILING).await;
    let frames = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [
            ObservedGate::Ask,
            ObservedGate::PlanRefusal,
            ObservedGate::PlanRefusal,
            ObservedGate::PlanRefusal,
            ObservedGate::Ask,
        ]
    );
    assert_eq!(
        provider_changes(&frames),
        [("plan", "plan"), ("normal", "normal")]
    );
    assert!(!rig.fake.calls().iter().any(|call| call == "persist mode"));
}

#[tokio::test]
async fn provider_bypass_under_a_plan_ceiling_has_no_frame_or_gate_effect() {
    let rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", PLAN_CEILING).await;
    let frames = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [ObservedGate::PlanRefusal, ObservedGate::PlanRefusal]
    );
    assert!(provider_changes(&frames).is_empty());
    assert!(!rig.fake.calls().iter().any(|call| call == "persist mode"));
}

#[tokio::test]
async fn reselecting_stored_mode_clears_the_provider_restriction() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", RESELECT).await;
    tokio::time::timeout(WAIT, rig.fake.provider_mode_ready.notified())
        .await
        .unwrap();
    rig.runtime
        .handle(
            &rig.connection,
            "set_mode",
            json!({
                "conversation_id": ID, "mode": "normal",
            }),
        )
        .await
        .unwrap();
    rig.fake.resume_mode_probe.notify_one();
    let frames = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [ObservedGate::PlanRefusal, ObservedGate::Ask]
    );
    assert_eq!(provider_changes(&frames), [("plan", "plan")]);
}

#[tokio::test]
async fn lowering_stored_mode_applies_to_the_next_gate_and_refuses_a_looser_repeat() {
    let rig = Rig::new();
    rig.send("chat_message", LOWER).await;
    tokio::time::timeout(WAIT, rig.fake.provider_mode_ready.notified())
        .await
        .expect("provider reported normal before the user lowers the ceiling");
    rig.runtime
        .handle(
            &rig.connection,
            "set_mode",
            json!({"conversation_id": ID, "mode": "plan"}),
        )
        .await
        .unwrap();
    assert_eq!(
        rig.runtime.live_configuration(ID).unwrap().mode,
        ChatMode::Plan
    );
    rig.fake.resume_mode_probe.notify_one();
    let frames = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [
            ObservedGate::Ask,
            ObservedGate::PlanRefusal,
            ObservedGate::PlanRefusal
        ]
    );
    assert_eq!(provider_changes(&frames), [("normal", "normal")]);
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|call| *call == "persist mode")
            .count(),
        1
    );
}

#[tokio::test]
async fn approving_a_plan_clears_provider_restriction_to_the_stored_mode() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", APPROVE).await;
    interactions::wait_for_prompt(&rig).await.unwrap();
    assert!(matches!(
        rig.decide(
            &target(),
            ChatDecision::Plan {
                tool_call_id: Some("mode-plan"),
                decision: PlanDecision::Approve { option_id: None },
            }
        )
        .await,
        DecisionOutcome::PlanResolved { .. }
    ));
    let frames = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [ObservedGate::PlanRefusal, ObservedGate::Ask]
    );
    assert_eq!(provider_changes(&frames), [("plan", "plan")]);
}

#[tokio::test]
async fn provider_restriction_survives_the_next_turn_and_resets_with_the_live_conversation() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", TIGHTEN).await;
    let first = finish_probe(&rig).await;
    rig.send("chat_message", RESTORED).await;
    let reused = finish_probe(&rig).await;
    rig.send("clear_chat", "reset-mode-probe").await;
    rig.send("chat_message", RESTORED).await;
    let restored = finish_probe(&rig).await;
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [
            ObservedGate::PlanRefusal,
            ObservedGate::PlanRefusal,
            ObservedGate::Ask,
        ]
    );
    assert_eq!(provider_changes(&first), [("plan", "plan")]);
    for (frames, expected) in [(&reused, "plan"), (&restored, "normal")] {
        let mode = frames
            .iter()
            .find(|frame| frame["reason"] == "session_restored")
            .expect("initial mode frame");
        let session = frames
            .iter()
            .find(|frame| frame["type"] == "session_info")
            .expect("session info frame");
        assert_eq!(mode["mode"], expected);
        assert_eq!(session["chat_mode"], expected);
        assert!(provider_changes(frames).is_empty());
    }
    let prompts = rig.fake.prompts.lock().unwrap();
    assert!(prompts[1].contains("<plan-mode status=\"active\">"));
    assert!(!prompts[2].contains("<plan-mode"));
}

pub(super) const PLAN_CONTEXT_MARKER: &str = "\nProvider Plan instructions";

#[tokio::test]
async fn next_turn_injects_provider_context_for_effective_plan_mode() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.fake.provider_mode_context.store(true, Ordering::SeqCst);
    rig.send("chat_message", TIGHTEN).await;
    finish_probe(&rig).await;
    rig.send("chat_message", RESTORED).await;
    finish_probe(&rig).await;

    let prompts = rig.fake.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[0].contains(PLAN_CONTEXT_MARKER));
    assert!(
        prompts[1].contains(PLAN_CONTEXT_MARKER),
        "second turn must inject the provider's Plan context: {:?}",
        prompts[1]
    );
}

#[tokio::test]
async fn restored_session_reads_stored_choice_without_previous_provider_restriction() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", TIGHTEN).await;
    let first = finish_probe(&rig).await;
    rig.hosts.end(&target(), TurnEnd::Reset).await.unwrap();
    rig.send("chat_message", RESTORED).await;
    let restored = finish_probe(&rig).await;
    let restore_frame = restored
        .iter()
        .find(|frame| frame["reason"] == "session_restored")
        .expect("restored mode frame");
    assert_eq!(restore_frame["mode"], "normal");
    assert_eq!(
        *rig.fake.mode_gate_results.lock().unwrap(),
        [ObservedGate::PlanRefusal, ObservedGate::Ask]
    );
    assert_eq!(provider_changes(&first), [("plan", "plan")]);
    assert!(provider_changes(&restored).is_empty());
}

#[tokio::test]
async fn forced_host_stop_discards_provider_restriction_even_with_a_live_runtime_row() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.send("chat_message", TIGHTEN).await;
    let mut first = Vec::new();
    rig.receive_frames(&mut first, |frame| {
        frame["provider_current_mode_id"] == "plan"
    })
    .await
    .expect("provider tightened the live mode");
    rig.fake.interrupt_failed.store(true, Ordering::SeqCst);
    rig.send("stop_chat", TIGHTEN).await;
    assert!(
        rig.fake
            .calls()
            .ends_with(&["interrupt".into(), "stop".into()])
    );
    assert_eq!(rig.runtime.live_target(ID), Some(target()));

    rig.send("chat_message", RESTORED).await;
    let restarted = finish_probe(&rig).await;
    let started = rig.fake.calls();
    assert_eq!(
        started
            .iter()
            .filter(|call| *call == "start claude")
            .count(),
        2
    );
    assert_eq!(
        rig.fake.mode_gate_results.lock().unwrap().last(),
        Some(&ObservedGate::Ask)
    );
    let normal_reported = restarted
        .iter()
        .any(|frame| frame["type"] == "mode_changed" && frame["mode"] == "normal");
    assert!(normal_reported);
}
