use anyhow::{Context, Result};
use gobby_core::admission::Confinement;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::*;
use crate::caller_turn::{CallerTurn, CallerTurnEnd};

const SECOND: &str = "second";
const OTHER_CHAT: &str = "independent";

#[derive(Clone, Copy)]
enum Preparation {
    Start,
    Switch,
}

async fn send(
    rig: &Rig,
    connection: &WsConnection,
    kind: &'static str,
    frame: Value,
) -> Result<()> {
    rig.runtime
        .handle(connection, kind, frame)
        .await
        .map_err(|_| anyhow::anyhow!("fixture socket rejected {kind}"))
}

fn message(id: &str, conversation: &str) -> Value {
    json!({
        "type": "chat_message",
        "conversation_id": conversation,
        "request_id": id,
        "provider": "claude",
        "content": id,
    })
}

pub(super) fn assert_interrupted(frames: &[Value]) {
    let frames: Vec<_> = frames
        .iter()
        .filter(|frame| frame["request_id"] == TURN)
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "chat_stream");
    assert_eq!(frames[0]["content"], "");
    assert_eq!(frames[0]["done"], true);
    assert_eq!(frames[0]["interrupted"], true);
}

async fn snapshot(pool: &Pool) -> Result<(Option<Value>, i64)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT to_jsonb(s) FROM sessions s WHERE id = $1),
                    (SELECT count(*) FROM chat_messages WHERE conversation_id = $2)",
            &[&Uuid::parse_str(SESSION)?, &ID],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

async fn cancel_web_preparation(
    pool: Pool,
    phase: Preparation,
    command: &'static str,
) -> Result<Option<&'static str>> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET model = 'old' WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let mut frame = message(TURN, ID);
    let (entered, resume) = match phase {
        Preparation::Start => {
            rig.fake.hold_start.store(true, Ordering::SeqCst);
            frame["model"] = json!("first-model");
            (&rig.fake.starting, &rig.fake.resume_start)
        }
        Preparation::Switch => {
            rig.hosts
                .prepare(&request("claude"))
                .await
                .map_err(anyhow::Error::msg)?;
            rig.fake.hold_switch.store(true, Ordering::SeqCst);
            frame["model"] = json!("new-model");
            (&rig.fake.switching, &rig.fake.resume_switch)
        }
    };
    let before = snapshot(&pool).await?;
    let prepare = send(&rig, &rig.connection, "chat_message", frame);
    let cancel = async {
        entered.notified().await;
        send(
            &rig,
            &rig.connection,
            command,
            json!({"type": command, "conversation_id": ID, "request_id": "control"}),
        )
        .await
    };
    let (prepare, cancel) = tokio::time::timeout(WAIT, async { tokio::join!(prepare, cancel) })
        .await
        .context("control must finish while the provider is blocked in preparation")?;
    prepare?;
    cancel?;
    tokio::time::timeout(WAIT, rig.fake.preparation_ended.notified())
        .await
        .context("the blocked preparation future must end without its release signal")?;
    let after = snapshot(&pool).await?;
    assert_eq!(after.1, before.1);
    let mut frames = rig.frames();
    if command == "delete_chat" {
        assert!(frames.iter().any(|frame| frame["type"] == "chat_deleted"));
        if let Some(row) = &after.0 {
            assert_eq!(Some(row), before.0.as_ref());
        }
    } else {
        assert_eq!(after, before);
    }
    resume.notify_one();
    assert_eq!(snapshot(&pool).await?, after);
    frames.extend(rig.frames());
    assert_interrupted(&frames);
    assert!(frames.iter().all(|frame| frame["type"] != "model_switched"));
    assert!(rig.fake.prompts.lock().unwrap().is_empty());
    let stopped = *rig.fake.stopped_provider.lock().unwrap();
    if matches!(phase, Preparation::Switch) && command == "stop_chat" {
        rig.fake.hold_switch.store(false, Ordering::SeqCst);
        rig.send("chat_message", SECOND).await;
        tokio::time::timeout(WAIT, rig.fake.started.notified())
            .await
            .context("the next turn must start after Stop cancels the switch")?;
        assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
        assert_eq!(stream_calls(&rig), [format!("stream {SECOND}")]);
        rig.fake.finish.notify_one();
    }
    Ok(stopped)
}

#[tokio::test]
async fn stop_cancels_a_blocked_first_preparation() -> Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    let stopped = cancel_web_preparation(pool, Preparation::Start, "stop_chat").await?;
    assert_eq!(stopped, Some("claude"));
    Ok(())
}

#[tokio::test]
async fn delete_cancels_a_blocked_first_preparation() -> Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    let stopped = cancel_web_preparation(pool, Preparation::Start, "delete_chat").await?;
    assert_eq!(stopped, Some("claude"));
    Ok(())
}

#[tokio::test]
async fn stop_cancels_a_blocked_switch_preparation() -> Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    let stopped = cancel_web_preparation(pool, Preparation::Switch, "stop_chat").await?;
    assert_eq!(stopped, Some("claude"));
    Ok(())
}

#[tokio::test]
async fn delete_cancels_a_blocked_switch_preparation() -> Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    let stopped = cancel_web_preparation(pool, Preparation::Switch, "delete_chat").await?;
    assert_eq!(stopped, Some("claude"));
    Ok(())
}

#[tokio::test]
async fn same_socket_dispatch_reaches_mode_and_stop_during_preparation() -> Result<()> {
    let rig = Rig::new();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    // The socket dispatches these OnLoop frames serially.
    let dispatch = async {
        send(&rig, &rig.connection, "chat_message", message(TURN, ID)).await?;
        rig.fake.starting.notified().await;
        send(
            &rig,
            &rig.connection,
            "set_mode",
            json!({"type": "set_mode", "conversation_id": ID, "mode": "plan"}),
        )
        .await?;
        rig.send("stop_chat", "stop").await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(WAIT, dispatch).await.context(
        "the same socket must dispatch mode and Stop without finishing the provider load",
    )??;
    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    assert!(rig.fake.prompts.lock().unwrap().is_empty());
    assert_eq!(
        rig.runtime
            .pending_configuration(ID)
            .and_then(|config| config.mode)
            .as_deref(),
        Some("plan"),
    );
    assert_interrupted(&rig.frames());

    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.send("chat_message", SECOND).await;
    assert_prompt_mode(&rig, SECOND, ChatMode::Plan).await?;
    assert_eq!(stream_calls(&rig), [format!("stream {SECOND}")]);
    assert_eq!(
        *rig.fake.mode_writes.lock().unwrap(),
        [(
            rig.connection.caller.clone(),
            SESSION.to_owned(),
            ChatMode::Plan
        )]
    );
    let calls = rig.fake.calls();
    let save = calls
        .iter()
        .position(|call| call == "persist mode")
        .context("the successor must save the retained Plan mode")?;
    let start = calls
        .iter()
        .rposition(|call| call == "start claude")
        .context("the successor must launch")?;
    assert!(save < start, "save Plan before launching the successor");
    Ok(())
}

#[tokio::test]
async fn second_message_supersedes_a_pending_preparation_without_blocking_another_chat()
-> Result<()> {
    let rig = Rig::new();
    let mut other = target();
    other.conversation_id = OTHER_CHAT.into();
    *rig.fake.extra_row.lock().unwrap() = Some(other);
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let first = send(&rig, &rig.connection, "chat_message", message(TURN, ID));
    let other_and_successor = async {
        rig.fake.starting.notified().await;
        rig.fake.hold_start.store(false, Ordering::SeqCst);
        send(
            &rig,
            &rig.connection,
            "chat_message",
            message("other", OTHER_CHAT),
        )
        .await?;
        rig.fake.started.notified().await;
        assert_eq!(stream_calls(&rig), ["stream other"]);
        send(&rig, &rig.connection, "chat_message", message(SECOND, ID)).await?;
        rig.fake.started.notified().await;
        Ok::<_, anyhow::Error>(())
    };
    let (first, other_and_successor) =
        tokio::time::timeout(WAIT, async { tokio::join!(first, other_and_successor) })
            .await
            .context(
                "an independent chat and the successor must run while the first load is held",
            )?;
    first?;
    other_and_successor?;
    assert_eq!(
        stream_calls(&rig),
        ["stream other".into(), format!("stream {SECOND}")]
    );
    assert_interrupted(&rig.frames());
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|call| *call == "stop")
            .count(),
        1
    );
    rig.send("stop_chat", "stop-second").await;
    send(
        &rig,
        &rig.connection,
        "stop_chat",
        json!({"type": "stop_chat", "conversation_id": OTHER_CHAT}),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn superseding_unchanged_preparation_keeps_the_live_provider() -> Result<()> {
    let rig = Rig::new();
    rig.send("chat_message", "warm").await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.send("stop_chat", "stop-warm").await;
    rig.frames();

    rig.fake.hold_next_read.store(true, Ordering::SeqCst);
    tokio::time::timeout(WAIT, async {
        rig.send("chat_message", TURN).await;
        rig.fake.reading.notified().await;
        rig.send("chat_message", SECOND).await;
        rig.fake.started.notified().await;
    })
    .await
    .context("the successor must run while the live provider's preparation is held")?;

    let calls = rig.fake.calls();
    assert_eq!(
        calls.iter().filter(|call| *call == "start claude").count(),
        1
    );
    assert!(!calls.iter().any(|call| call == "stop"));
    assert_eq!(
        stream_calls(&rig),
        ["stream warm".into(), format!("stream {SECOND}")]
    );
    assert_interrupted(&rig.frames());
    rig.send("stop_chat", "stop-second").await;
    Ok(())
}

#[tokio::test]
async fn delete_interrupts_an_in_process_call_during_preparation() -> Result<()> {
    let rig = Rig::new();
    let caller_output = Arc::new(Output::default());
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let call = rig.runtime.run_caller_turn(
        &Caller::BreakGlass,
        CallerTurn {
            conversation_id: ID.into(),
            request_id: TURN.into(),
            content: "held caller prompt".into(),
            ..Default::default()
        },
        caller_output.clone(),
    );
    let delete = async {
        rig.fake.starting.notified().await;
        rig.send("delete_chat", "delete").await;
    };
    let (call, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, delete) })
        .await
        .context("delete must end the in-process call before its provider finishes loading")?;
    assert!(matches!(call, Ok(CallerTurnEnd::Interrupted)));
    assert_interrupted(&caller_output.0.lock().unwrap());
    assert!(
        rig.frames()
            .iter()
            .any(|frame| frame["type"] == "chat_deleted")
    );
    assert_eq!(*rig.fake.stopped_provider.lock().unwrap(), Some("claude"));
    Ok(())
}

async fn denied_operations(rig: &Rig, connection: &WsConnection) -> Result<()> {
    for kind in ["chat_message", "stop_chat", "delete_chat"] {
        send(
            rig,
            connection,
            kind,
            json!({
                "type": kind,
                "conversation_id": ID,
                "project_id": "foreign",
                "request_id": kind,
                "content": "foreign replacement",
                "provider": "claude",
            }),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn denied_actions_neither_disclose_nor_cancel_a_pending_preparation() -> Result<()> {
    let baseline = Rig::new();
    let rig = Rig::new();
    let foreign_output = Arc::new(Output::default());
    let foreign = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BrowserConfined(Confinement {
            user_id: "foreign-user".into(),
            project_id: "foreign".into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender: foreign_output.clone(),
    };
    denied_operations(&baseline, &foreign).await?;
    let denied = std::mem::take(&mut *foreign_output.0.lock().unwrap());
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let first = send(&rig, &rig.connection, "chat_message", message(TURN, ID));
    let attempt = async {
        rig.fake.starting.notified().await;
        denied_operations(&rig, &foreign).await?;
        assert_eq!(*foreign_output.0.lock().unwrap(), denied);
        assert!(!rig.fake.calls().iter().any(|call| call == "stop"));
        rig.fake.hold_start.store(false, Ordering::SeqCst);
        rig.fake.resume_start.notify_one();
        rig.fake.started.notified().await;
        Ok::<_, anyhow::Error>(())
    };
    let (first, attempt) = tokio::time::timeout(WAIT, async { tokio::join!(first, attempt) })
        .await
        .context("refused operations must finish while leaving the original load in place")?;
    first?;
    attempt?;
    assert_eq!(stream_calls(&rig), [format!("stream {TURN}")]);
    rig.fake.finish.notify_one();
    Ok(())
}

fn stream_calls(rig: &Rig) -> Vec<String> {
    rig.fake
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("stream "))
        .collect()
}

#[tokio::test]
async fn live_preparation_relaunches_in_the_new_narrower_mode() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.refuse_mode_sync.store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.fake.resume_read.notify_one();
    assert_prompt_mode(&rig, TURN, ChatMode::Plan).await?;
    let calls = rig.fake.calls();
    assert!(!calls.iter().any(|call| call == "sync mode"));
    let retired = calls
        .iter()
        .position(|call| call == "stop")
        .context("retire the old provider")?;
    let relaunched = calls
        .iter()
        .rposition(|call| call == "start claude")
        .context("start the replacement provider")?;
    assert!(
        retired < relaunched,
        "provider must retire before relaunch: {calls:?}"
    );
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Plan)
    );
    Ok(())
}

#[tokio::test]
async fn live_preparation_relaunches_in_the_new_wider_mode() -> Result<()> {
    let rig = held_mode_change(Some(ChatMode::Plan), ChatMode::Normal).await?;
    assert_prompt_mode(&rig, TURN, ChatMode::Normal).await?;
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Normal)
    );
    assert!(rig.fake.calls().iter().any(|call| call == "release plan"));
    Ok(())
}

#[tokio::test]
async fn fresh_preparation_relaunches_in_the_new_mode() -> Result<()> {
    let rig = held_mode_change(None, ChatMode::Plan).await?;
    assert_prompt_mode(&rig, TURN, ChatMode::Plan).await?;
    assert!(!rig.fake.calls().iter().any(|call| call == "sync mode"));
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Plan)
    );
    Ok(())
}

#[tokio::test]
async fn mode_change_then_stop_keeps_the_new_mode_for_the_next_turn() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    set_mode(&rig, ChatMode::Plan).await?;
    rig.send("stop_chat", "stop-held-mode").await;
    assert_interrupted(&rig.frames());
    rig.send("chat_message", SECOND).await;
    assert_prompt_mode(&rig, SECOND, ChatMode::Plan).await?;
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Plan)
    );
    Ok(())
}

#[tokio::test]
async fn refused_mode_persist_never_prompts_under_the_previous_permissions() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.refuse_mode_persist.store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.fake.resume_read.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, is_preparation_error)
        .await
        .context("the unsettled mode must refuse the held turn")?;
    wait_for_preparation_end(&rig).await?;
    assert_eq!(stream_calls(&rig), ["stream warm-mode"]);
    frames.extend(rig.frames());
    assert!(frames.iter().any(
        |frame| frame["type"] == "error" && frame["message"] == "fixture mode persist refused"
    ));
    assert_one_preparation_error(&frames);
    assert_eq!(*rig.fake.persisted_mode.lock().unwrap(), None);

    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.send("chat_message", SECOND).await;
    assert_prompt_mode(&rig, SECOND, ChatMode::Plan).await?;
    Ok(())
}

async fn live_after_refused_plan_save() -> Result<Rig> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.refuse_mode_persist.store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.fake.resume_read.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, is_preparation_error)
        .await?;
    wait_for_preparation_end(&rig).await?;
    assert_one_preparation_error(&frames);
    Ok(rig)
}

async fn reset_after_refused_plan_save() -> Result<Rig> {
    let rig = live_after_refused_plan_save().await?;
    let caller = &rig.connection.caller;
    assert!(
        rig.runtime
            .reset_caller_conversation(caller, ID)
            .await
            .map_err(anyhow::Error::msg)?
    );
    Ok(rig)
}

#[tokio::test]
async fn switching_an_unsettled_chat_saves_plan_before_the_next_launch() -> Result<()> {
    let mut outcomes = Vec::new();
    for (kind, field, value, reply, provider) in [
        (
            "set_agent",
            "agent_name",
            "fixture-agent",
            "agent_changed",
            "claude",
        ),
        (
            "set_provider",
            "provider",
            "codex",
            "provider_switched",
            "codex",
        ),
        (
            "set_project",
            "project_id",
            "other",
            "project_switched",
            "claude",
        ),
        (
            "set_worktree",
            "worktree_id",
            "fixture-worktree",
            "worktree_switched",
            "claude",
        ),
    ] {
        let rig = live_after_refused_plan_save().await?;
        rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
        let outcome = switch_and_prompt(&rig, kind, field, value, reply, provider).await?;
        outcomes.push((kind, outcome));
    }
    assert_eq!(
        outcomes,
        ["set_agent", "set_provider", "set_project", "set_worktree"]
            .map(|kind| (kind, (true, Some(ChatMode::Plan), Some(ChatMode::Plan))))
    );
    Ok(())
}

#[tokio::test]
async fn switching_a_settled_chat_preserves_its_stored_mode() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.resume_read.notify_one();
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.send("stop_chat", "stop-before-switch").await;
    let outcome = switch_and_prompt(
        &rig,
        "set_provider",
        "provider",
        "codex",
        "provider_switched",
        "codex",
    )
    .await?;
    assert_eq!(
        outcome,
        (false, Some(ChatMode::Bypass), Some(ChatMode::Bypass))
    );
    assert!(rig.fake.mode_writes.lock().unwrap().is_empty());
    Ok(())
}

async fn switch_and_prompt(
    rig: &Rig,
    kind: &'static str,
    field: &str,
    value: &str,
    reply: &str,
    provider: &str,
) -> Result<(bool, Option<ChatMode>, Option<ChatMode>)> {
    *rig.fake.switch_hosts.lock().unwrap() = Arc::downgrade(&rig.hosts);
    let mut frame = json!({"type": kind, "conversation_id": ID});
    frame[field] = json!(value);
    send(rig, &rig.connection, kind, frame).await?;
    assert!(rig.frames().iter().any(|frame| frame["type"] == reply));
    if kind == "set_project" {
        *rig.fake.row.lock().unwrap() = Some(TurnIdentity {
            project_id: value.into(),
            ..target()
        });
    }
    let before_turn = rig.fake.calls().len();
    let mut frame = message(SECOND, ID);
    frame["provider"] = json!(provider);
    send(rig, &rig.connection, "chat_message", frame).await?;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    let calls = rig.fake.calls();
    let calls = &calls[before_turn..];
    let start = calls
        .iter()
        .position(|call| call == &format!("start {provider}"))
        .context("successor launch")?;
    let saved = calls[..start].iter().any(|call| call == "persist mode");
    let launched = rig.fake.launch_modes.lock().unwrap().last().copied();
    let prompted = rig
        .fake
        .prompt_modes
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _)| id == SECOND)
        .map(|(_, mode)| *mode);
    rig.send("stop_chat", "stop-after-switch").await;
    Ok((saved, launched, prompted))
}

#[tokio::test]
async fn caller_reset_allows_a_new_turn_after_an_unsettled_mode() -> Result<()> {
    let rig = reset_after_refused_plan_save().await?;
    let caller = &rig.connection.caller;
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    rig.runtime
        .configure_caller_conversation(caller, ID, "plan", "default", PROJECT)
        .await
        .map_err(anyhow::Error::msg)?;
    let call = rig.runtime.run_caller_turn(
        caller,
        CallerTurn {
            conversation_id: ID.into(),
            request_id: SECOND.into(),
            content: "caller Plan prompt after reset".into(),
            project_id: Some(PROJECT.into()),
            ..Default::default()
        },
        Arc::new(Output::default()),
    );
    let finish = async {
        rig.fake.started.notified().await;
        rig.fake.finish.notify_one();
    };
    let (call, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, finish) })
        .await
        .context("the caller must start again after reset")?;
    assert!(matches!(call, Ok(CallerTurnEnd::Finished)));
    assert_eq!(
        rig.fake.prompt_modes.lock().unwrap().last(),
        Some(&(SECOND.into(), ChatMode::Plan))
    );
    Ok(())
}

fn caller_turn_after_reset(request_id: &str) -> CallerTurn {
    CallerTurn {
        conversation_id: ID.into(),
        request_id: request_id.into(),
        content: "caller prompt after reset".into(),
        project_id: Some(PROJECT.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn caller_reset_saves_plan_before_the_next_launch_without_configure() -> Result<()> {
    let rig = reset_after_refused_plan_save().await?;
    assert_eq!(rig.fake.mode(), ChatMode::Bypass);
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    assert_caller_launches_in_plan_after_reset(&rig, &rig.connection.caller, SECOND).await
}

async fn assert_caller_launches_in_plan_after_reset(
    rig: &Rig,
    caller: &Caller,
    request_id: &str,
) -> Result<()> {
    let calls_before_turn = rig.fake.calls().len();

    let call = rig.runtime.run_caller_turn(
        caller,
        caller_turn_after_reset(request_id),
        Arc::new(Output::default()),
    );
    let finish = async {
        rig.fake.started.notified().await;
        rig.fake.finish.notify_one();
    };
    let (call, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, finish) })
        .await
        .context("the caller must start again after reset without configure")?;
    assert!(matches!(call, Ok(CallerTurnEnd::Finished)));
    assert_eq!(
        *rig.fake.mode_writes.lock().unwrap(),
        [(caller.clone(), SESSION.to_owned(), ChatMode::Plan)]
    );
    let calls = rig.fake.calls();
    let calls = &calls[calls_before_turn..];
    let persist = calls.iter().position(|call| call == "persist mode");
    let start = calls.iter().position(|call| call == "start claude");
    assert!(
        matches!((persist, start), (Some(persist), Some(start)) if persist < start),
        "Plan must be saved before the successor starts: {calls:?}"
    );
    assert_eq!(
        rig.fake.launch_modes.lock().unwrap().last(),
        Some(&ChatMode::Plan)
    );
    assert_eq!(
        rig.fake.prompt_modes.lock().unwrap().last(),
        Some(&(request_id.into(), ChatMode::Plan))
    );
    Ok(())
}

#[tokio::test]
async fn caller_reset_refuses_launch_if_the_next_plan_save_is_refused() -> Result<()> {
    let rig = reset_after_refused_plan_save().await?;
    assert_eq!(rig.fake.mode(), ChatMode::Bypass);
    let launches = rig.fake.launch_modes.lock().unwrap().len();
    let calls_before_turn = rig.fake.calls().len();
    let output = Arc::new(Output::default());
    let call = rig.runtime.run_caller_turn(
        &rig.connection.caller,
        caller_turn_after_reset(SECOND),
        output.clone(),
    );
    let call = tokio::time::timeout(WAIT, async {
        tokio::select! {
            result = call => Ok(result),
            () = rig.fake.started.notified() => {
                anyhow::bail!("the caller reset launched despite a refused Plan save")
            }
        }
    })
    .await
    .context("the refused Plan save must settle the caller turn")??;
    assert!(matches!(call, Ok(CallerTurnEnd::Finished)));
    assert_eq!(rig.fake.launch_modes.lock().unwrap().len(), launches);
    assert!(rig.fake.mode_writes.lock().unwrap().is_empty());
    assert!(
        rig.fake.calls()[calls_before_turn..]
            .iter()
            .any(|call| call == "persist mode")
    );
    {
        let frames = output.0.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "chat_error");
        assert_eq!(frames[0]["request_id"], SECOND);
    }

    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    assert_caller_launches_in_plan_after_reset(&rig, &rig.connection.caller, "retry-after-refusal")
        .await
}

fn confined_reset_caller(project: &str, session: &str) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "other-fixture-user".into(),
        project_id: project.into(),
        session_id: Some(session.into()),
        run_id: None,
        expires_at: i64::MAX,
    })
}

#[tokio::test]
async fn caller_reset_saves_plan_under_a_different_authorized_caller() -> Result<()> {
    let rig = reset_after_refused_plan_save().await?;
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    let caller = confined_reset_caller(PROJECT, SESSION);
    assert_caller_launches_in_plan_after_reset(&rig, &caller, SECOND).await
}

#[tokio::test]
async fn caller_reset_refuses_an_unauthorized_caller_without_consuming_plan() -> Result<()> {
    let rig = reset_after_refused_plan_save().await?;
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    let caller = confined_reset_caller(PROJECT, "foreign-session");
    assert_eq!(
        refused_reset_successor(&rig, &caller).await?["request_id"],
        SECOND
    );
    assert_caller_launches_in_plan_after_reset(&rig, &rig.connection.caller, "authorized-retry")
        .await
}

#[tokio::test]
async fn caller_reset_refuses_a_re_resolved_session_without_consuming_plan() -> Result<()> {
    let refusal = re_resolved_reset_successor_refusal(TurnIdentity {
        session_id: "foreign-session".into(),
        ..target()
    })
    .await?;
    assert_eq!(refusal["request_id"], SECOND);
    Ok(())
}

#[tokio::test]
async fn caller_reset_refuses_a_re_resolved_project_without_consuming_plan() -> Result<()> {
    let refusal = re_resolved_reset_successor_refusal(TurnIdentity {
        project_id: "foreign-project".into(),
        ..target()
    })
    .await?;
    assert_eq!(refusal["request_id"], SECOND);
    Ok(())
}

async fn re_resolved_reset_successor_refusal(resolved: TurnIdentity) -> Result<Value> {
    let rig = reset_after_refused_plan_save().await?;
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    *rig.fake.row.lock().unwrap() = Some(resolved);
    let caller = &rig.connection.caller;
    let refusal = refused_reset_successor(&rig, caller).await?;
    *rig.fake.row.lock().unwrap() = None;
    assert_caller_launches_in_plan_after_reset(&rig, caller, "original-target-retry").await?;
    Ok(refusal)
}

#[tokio::test]
async fn websocket_clear_and_delete_re_resolve_without_reusing_queued_plan() -> Result<()> {
    for (kind, reply, reason) in [
        ("clear_chat", "chat_cleared", TurnEnd::Clear),
        ("delete_chat", "chat_deleted", TurnEnd::Delete),
    ] {
        for missing in [false, true] {
            let rig = reset_after_refused_plan_save().await?;
            assert_eq!(
                rig.runtime
                    .pending_configuration(ID)
                    .and_then(|pending| pending.mode)
                    .as_deref(),
                Some("plan"),
            );
            let successor = TurnIdentity {
                session_id: "second-session".into(),
                ..target()
            };
            *rig.fake.row.lock().unwrap() = Some(successor.clone());
            rig.fake.missing.store(missing, Ordering::SeqCst);
            rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
            rig.frames();

            if !missing {
                let pending = rig.runtime.pending_configuration(ID);
                let restricted = WsConnection {
                    id: rig.connection.id,
                    caller: confined_reset_caller(PROJECT, &successor.session_id),
                    sender: rig.connection.sender.clone(),
                };
                send(
                    &rig,
                    &restricted,
                    kind,
                    json!({"type": kind, "conversation_id": ID, "request_id": "restricted-teardown"}),
                ).await?;
                let frames = rig.frames();
                assert_eq!(frames.len(), 1, "{frames:?}");
                assert_eq!(frames[0]["type"], "error");
                assert_eq!(frames[0]["request_id"], "restricted-teardown");
                assert!(rig.fake.teardowns.lock().unwrap().is_empty());
                assert_eq!(rig.runtime.pending_configuration(ID), pending);
            }

            rig.send(kind, "re-resolved-teardown").await;
            let frames = rig.frames();
            assert_eq!(frames.len(), 1, "{kind}, missing={missing}: {frames:?}");
            assert_eq!(
                frames[0]["type"], reply,
                "{kind}, missing={missing}: {frames:?}"
            );
            let expected = if missing {
                vec![]
            } else {
                vec![(reason, successor)]
            };
            assert_eq!(*rig.fake.teardowns.lock().unwrap(), expected);
            assert!(rig.runtime.pending_configuration(ID).is_none());

            rig.fake.missing.store(false, Ordering::SeqCst);
            rig.send("chat_message", "after-re-resolved-teardown").await;
            tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
            let live = rig
                .runtime
                .conversation(ID)
                .context("resolved chat did not start")?;
            assert_eq!(live.session_id, "second-session");
            assert_eq!(
                rig.runtime
                    .live_configuration(ID)
                    .context("new live mode")?
                    .mode,
                ChatMode::Bypass
            );
        }
    }
    Ok(())
}

async fn refused_reset_successor(rig: &Rig, caller: &Caller) -> Result<Value> {
    let launches = rig.fake.launch_modes.lock().unwrap().len();
    let prompts = rig.fake.prompt_modes.lock().unwrap().len();
    let output = Arc::new(Output::default());
    // A Telegram successor does not supply a project selector.
    let turn = CallerTurn {
        project_id: None,
        ..caller_turn_after_reset(SECOND)
    };
    let result = tokio::time::timeout(
        WAIT,
        rig.runtime.run_caller_turn(caller, turn, output.clone()),
    )
    .await
    .context("the reset successor must be refused at admission")?;
    assert!(matches!(result, Ok(CallerTurnEnd::Finished)));
    assert_eq!(rig.fake.launch_modes.lock().unwrap().len(), launches);
    assert_eq!(rig.fake.prompt_modes.lock().unwrap().len(), prompts);
    assert!(rig.fake.mode_writes.lock().unwrap().is_empty());
    let frames = output.0.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "error");
    Ok(frames[0].clone())
}

#[tokio::test]
async fn preparation_refuses_the_turn_during_mode_persistence() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.hold_mode_persist.store(true, Ordering::SeqCst);
    let mut frames = Vec::new();
    let drive_preparation = async {
        tokio::time::timeout(WAIT, rig.fake.mode_persisting.notified())
            .await
            .context("set_mode must enter persistence during preparation")?;
        rig.fake.resume_read.notify_one();
        let result = rig.receive_frames(&mut frames, is_preparation_error).await;
        rig.fake.resume_mode_persist.notify_one();
        result.context("the held turn must be refused while the mode is unsettled")
    };
    tokio::try_join!(set_mode(&rig, ChatMode::Plan), drive_preparation)?;
    wait_for_preparation_end(&rig).await?;
    frames.extend(rig.frames());
    assert_one_preparation_error(&frames);
    assert_eq!(stream_calls(&rig), ["stream warm-mode"]);
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Plan)
    );
    Ok(())
}

#[tokio::test]
async fn failed_mode_relaunch_preserves_the_stored_mode_for_the_next_turn() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    rig.fake.refuse_next_start.store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.fake.resume_read.notify_one();
    let mut frames = Vec::new();
    let held_turn_prompted = tokio::select! {
        result = rig.receive_frames(&mut frames, is_preparation_error) => {
            result.context("a failed replacement in the new mode must refuse the held turn")?;
            false
        }
        () = rig.fake.started.notified() => true,
    };
    assert_eq!(
        *rig.fake.launch_modes.lock().unwrap(),
        [ChatMode::Bypass, ChatMode::Plan]
    );
    assert!(
        !held_turn_prompted,
        "the failed mode relaunch must never prompt"
    );
    assert_eq!(stream_calls(&rig), ["stream warm-mode"]);
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Plan)
    );
    rig.send("chat_message", SECOND).await;
    assert_prompt_mode(&rig, SECOND, ChatMode::Plan).await?;
    frames.extend(rig.frames());
    assert_one_preparation_error(&frames);
    Ok(())
}

#[tokio::test]
async fn mode_selected_before_the_first_message_is_persisted_before_launch() -> Result<()> {
    let rig = Rig::new();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.send("chat_message", TURN).await;
    assert_prompt_mode(&rig, TURN, ChatMode::Plan).await?;
    assert_mode_saved_before_start(&rig, &rig.connection.caller)
}

#[tokio::test]
async fn refused_first_mode_persistence_blocks_launch_and_retries() -> Result<()> {
    let rig = Rig::new();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    rig.fake.refuse_mode_persist.store(true, Ordering::SeqCst);
    set_mode(&rig, ChatMode::Plan).await?;
    rig.send("chat_message", TURN).await;
    let mut frames = Vec::new();
    tokio::select! {
        result = rig.receive_frames(&mut frames, is_preparation_error) => {
            result.context("the refused initial mode save must close the turn")?;
        }
        () = rig.fake.started.notified() => anyhow::bail!("the refused initial mode save must prevent provider launch"),
    }
    wait_for_preparation_end(&rig).await?;
    assert!(rig.fake.launch_modes.lock().unwrap().is_empty());
    assert_eq!(*rig.fake.persisted_mode.lock().unwrap(), None);
    rig.fake.refuse_mode_persist.store(false, Ordering::SeqCst);
    rig.send("chat_message", SECOND).await;
    assert_prompt_mode(&rig, SECOND, ChatMode::Plan).await?;
    assert_mode_saved_before_start(&rig, &rig.connection.caller)?;
    frames.extend(rig.frames());
    assert_one_preparation_error(&frames);
    Ok(())
}

#[tokio::test]
async fn caller_mode_is_persisted_for_the_authorized_session_before_launch() -> Result<()> {
    let rig = Rig::new();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    let caller = Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.into(),
        session_id: Some(SESSION.into()),
        run_id: None,
        expires_at: i64::MAX,
    });
    rig.runtime
        .configure_caller_conversation(&caller, ID, "plan", "default", PROJECT)
        .await
        .map_err(anyhow::Error::msg)?;
    let call = rig.runtime.run_caller_turn(
        &caller,
        CallerTurn {
            conversation_id: ID.into(),
            request_id: TURN.into(),
            content: "caller Plan prompt".into(),
            project_id: Some(PROJECT.into()),
            ..Default::default()
        },
        Arc::new(Output::default()),
    );
    let finish = async {
        rig.fake.started.notified().await;
        rig.fake.finish.notify_one();
    };
    let (call, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, finish) })
        .await
        .context("the authorized caller turn must complete")?;
    assert!(matches!(call, Ok(CallerTurnEnd::Finished)));
    assert_mode_saved_before_start(&rig, &caller)
}

fn assert_mode_saved_before_start(rig: &Rig, caller: &Caller) -> Result<()> {
    assert_eq!(
        *rig.fake.mode_writes.lock().unwrap(),
        [(caller.clone(), SESSION.to_owned(), ChatMode::Plan)]
    );
    let calls = rig.fake.calls();
    let persist = calls
        .iter()
        .rposition(|call| call == "persist mode")
        .context("save Plan")?;
    let start = calls
        .iter()
        .position(|call| call == "start claude")
        .context("launch provider")?;
    assert!(
        persist < start,
        "Plan must be saved before provider launch: {calls:?}"
    );
    Ok(())
}

async fn wait_for_preparation_end(rig: &Rig) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while rig.runtime.pending_turn_target(ID).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the pending preparation must finish")
}

fn is_preparation_error(frame: &Value) -> bool {
    frame["type"] == "chat_error" && frame["request_id"] == TURN
}

fn assert_one_preparation_error(frames: &[Value]) {
    assert_eq!(
        frames
            .iter()
            .filter(|frame| is_preparation_error(frame))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_mode_change_during_the_retry_wins_before_the_prompt() -> Result<()> {
    let rig = hold_mode_preparation(Some(ChatMode::Bypass)).await?;
    set_mode(&rig, ChatMode::Plan).await?;
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    rig.fake.resume_read.notify_one();
    tokio::time::timeout(WAIT, rig.fake.starting.notified())
        .await
        .context("the first mode change must trigger a retry")?;
    set_mode(&rig, ChatMode::Normal).await?;
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_start.notify_one();
    assert_prompt_mode(&rig, TURN, ChatMode::Normal).await?;
    assert_eq!(
        *rig.fake.persisted_mode.lock().unwrap(),
        Some(ChatMode::Normal)
    );
    Ok(())
}

async fn hold_mode_preparation(old_mode: Option<ChatMode>) -> Result<Rig> {
    let rig = Rig::new();
    rig.fake
        .record_preparation_modes
        .store(true, Ordering::SeqCst);
    if let Some(old_mode) = old_mode {
        rig.fake
            .plan_mode
            .store(old_mode == ChatMode::Plan, Ordering::SeqCst);
        rig.send("chat_message", "warm-mode").await;
        tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
        rig.send("stop_chat", "stop-warm-mode").await;
        rig.frames();
        rig.fake.hold_next_read.store(true, Ordering::SeqCst);
        rig.send("chat_message", TURN).await;
        tokio::time::timeout(WAIT, rig.fake.reading.notified()).await?;
    } else {
        rig.fake.hold_start.store(true, Ordering::SeqCst);
        rig.send("chat_message", TURN).await;
        tokio::time::timeout(WAIT, rig.fake.starting.notified()).await?;
    }
    Ok(rig)
}

async fn held_mode_change(old_mode: Option<ChatMode>, mode: ChatMode) -> Result<Rig> {
    let rig = hold_mode_preparation(old_mode).await?;
    tokio::time::timeout(WAIT, set_mode(&rig, mode)).await??;
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_read.notify_one();
    rig.fake.resume_start.notify_one();
    Ok(rig)
}

async fn set_mode(rig: &Rig, mode: ChatMode) -> Result<()> {
    send(
        rig,
        &rig.connection,
        "set_mode",
        json!({"type": "set_mode", "conversation_id": ID, "mode": mode.as_str()}),
    )
    .await
}

async fn assert_prompt_mode(rig: &Rig, request_id: &str, expected: ChatMode) -> Result<()> {
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(
        rig.fake.launch_modes.lock().unwrap().last(),
        Some(&expected)
    );
    assert_eq!(
        rig.fake
            .prompt_modes
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id == request_id)
            .cloned()
            .collect::<Vec<_>>(),
        [(request_id.into(), expected)]
    );
    assert_eq!(
        rig.runtime.live_configuration(ID).map(|config| config.mode),
        Some(expected)
    );
    rig.send("stop_chat", "stop-mode-check").await;
    Ok(())
}
