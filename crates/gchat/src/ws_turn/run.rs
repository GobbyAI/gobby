use std::future::Future;
use std::sync::Arc;

use gobby_core::family::websocket::{WsHandlerError, WsSender};
use gobby_sessions::hook_rows::HookSessionPatch;
use serde_json::json;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use super::{TurnHost, TurnRequest, TurnSession, error, send};
use crate::lifecycle::{LifecycleDecision, LifecycleEvent};
use crate::speech::ChatSpeech;
use crate::turn_hooks::{TurnHooks, response_context};
use crate::turn_output::{STREAM_UNAVAILABLE, TurnOutput};
use crate::turn_storage::{TurnStorage, WriteResult};
use crate::ws_lifecycle::{LIFECYCLE_DEADLINE, LifecycleCall, blocked_reason};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cancellation {
    Interrupted,
    Shutdown,
}

pub(super) fn signal_cancellation(
    signal: &watch::Sender<Option<Cancellation>>,
    reason: Cancellation,
) {
    signal.send_if_modified(|cancelled| match (*cancelled, reason) {
        (None, _) | (Some(Cancellation::Interrupted), Cancellation::Shutdown) => {
            *cancelled = Some(reason);
            true
        }
        _ => false,
    });
}

pub(super) struct TurnControl {
    pub lifecycle: Option<LifecycleCall>,
    pub speech: Option<Arc<dyn ChatSpeech>>,
    pub storage: Option<Arc<TurnStorage>>,
    pub cancellation: watch::Receiver<Option<Cancellation>>,
}

impl TurnControl {
    async fn while_running<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.cancellation.wait_for(Option::is_some) => None,
            result = work => Some(result),
        }
    }

    fn shutting_down(&self) -> bool {
        *self.cancellation.borrow() == Some(Cancellation::Shutdown)
    }

    async fn idle(&self) {
        if !self.shutting_down()
            && let Some(storage) = &self.storage
        {
            storage.status(false).await;
        }
    }
}

pub(super) async fn run_turn(
    host: &dyn TurnHost,
    sender: &dyn WsSender,
    mut control: TurnControl,
    hooks: TurnHooks,
    mut request: TurnRequest,
    session: TurnSession,
) -> Option<Result<(), WsHandlerError>> {
    let _stop = hooks.stop_on_drop();
    match control
        .while_running(announce(sender, &hooks, &request, &session))
        .await?
    {
        Ok(()) => {}
        Err(error) => return Some(Err(error)),
    }

    if let Some(storage) = control.storage.clone() {
        match storage.user(&request).await {
            WriteResult::Written => {}
            WriteResult::Refused => {
                return control
                    .while_running(error(
                        sender,
                        &request.request_id,
                        "Chat target is unavailable",
                    ))
                    .await;
            }
            WriteResult::Failed => {
                let _ = control.while_running(send(sender, json!({
                    "type": "error", "code": "CHAT_HISTORY_UNAVAILABLE", "request_id": request.request_id,
                    "message": "Your message could not be saved to chat history. The turn will continue.",
                }))).await;
            }
        }
        if control.cancellation.borrow().is_some() {
            control.idle().await;
            return None;
        }
        if storage.status(true).await == WriteResult::Refused {
            return control
                .while_running(error(
                    sender,
                    &request.request_id,
                    "Chat target is unavailable",
                ))
                .await;
        }
    }

    let lifecycle = control.lifecycle.take();
    match control
        .while_running(before_agent(lifecycle.as_ref(), &hooks, &request))
        .await
    {
        Some(Ok(context)) => request.injected_context = context,
        Some(Err(reason)) => {
            let result = control
                .while_running(error(sender, &request.request_id, &reason))
                .await;
            control.idle().await;
            return result;
        }
        None => {
            control.idle().await;
            return None;
        }
    }

    let mut output = TurnOutput::new(sender, &request, &session, &hooks);
    output.set_storage(control.storage.clone());
    let streamed = control
        .while_running(host.stream(&request, &mut output))
        .await;
    hooks.stop();

    let result = match streamed {
        Some(Ok(completion)) => {
            let deadline = Instant::now() + LIFECYCLE_DEADLINE;
            if let Some(speech) = control.speech.clone() {
                let text = output.text();
                let id = output.message_id();
                if !text.is_empty() {
                    let _ = control
                        .while_running(timeout_at(
                            deadline,
                            speech.final_reply(&request.target.session_id, &id, &text),
                        ))
                        .await;
                }
            }
            let done = match control.while_running(output.flush_final_segment()).await {
                Some(Ok(())) => {
                    let id = completion.sdk_session_id.as_str();
                    let mut sdk_id = valid_sdk_id(id).then_some(id);
                    if let (Some(storage), Some(id)) = (&control.storage, sdk_id)
                        && control.cancellation.borrow().is_none()
                        && storage
                            .patch(HookSessionPatch {
                                external_id: Some(id),
                                ..HookSessionPatch::default()
                            })
                            .await
                            != WriteResult::Written
                    {
                        sdk_id = None;
                    }
                    control
                        .while_running(output.done(&completion, sdk_id))
                        .await
                }
                Some(Err(error)) => Some(Err(error)),
                None => None,
            };
            if done.is_some()
                && let Some(lifecycle) = lifecycle
            {
                let _ = control
                    .while_running(timeout_at(
                        deadline,
                        lifecycle.evaluate(LifecycleEvent::Stop, json!({"reason": "completed"})),
                    ))
                    .await;
            }
            if !control.shutting_down()
                && let Some(storage) = &control.storage
            {
                storage.finish_usage(&completion).await;
            }
            done
        }
        Some(Err(_)) => {
            control
                .while_running(error(sender, &request.request_id, STREAM_UNAVAILABLE))
                .await
        }
        None => None,
    };

    // A dropped provider or output poll can leave an append in progress. This
    // task still owns that future, including its transaction finalization.
    output.settle_write().await;
    if !control.shutting_down() {
        output.save_segment().await;
    }
    control.idle().await;
    result
}

fn valid_sdk_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

async fn announce(
    sender: &dyn WsSender,
    hooks: &TurnHooks,
    request: &TurnRequest,
    session: &TurnSession,
) -> Result<(), WsHandlerError> {
    let id = &request.target.conversation_id;
    send(
        sender,
        json!({"type":"tts_status", "conversation_id":id, "status":"idle"}),
    )
    .await?;
    let mode = hooks.event_mode().unwrap_or(session.config.mode).as_str();
    send(sender, json!({"type":"mode_changed", "conversation_id":id, "mode":mode, "reason":"session_restored"})).await?;
    let mut info = json!({
        "type": "session_info", "conversation_id": id, "request_id": request.request_id,
        "db_session_id": request.target.session_id, "session_ref": session.session_ref,
        "chat_mode": mode, "agent_name": session.config.agent_name,
        "current_branch": session.current_branch, "worktree_path": session.worktree_path,
        "plan_auto_switch": session.plan_auto_switch,
    });
    if let Some(commands) = &session.available_commands {
        info["available_commands"] = json!(commands);
    }
    send(sender, info).await
}

async fn before_agent(
    lifecycle: Option<&LifecycleCall>,
    hooks: &TurnHooks,
    request: &TurnRequest,
) -> Result<Option<String>, String> {
    let mut reserved = None;
    let mut agent_context = None;
    if let Some(lifecycle) = lifecycle {
        let data = json!({"prompt": request.content, "source": lifecycle.source()});
        if let Some(pass) = lifecycle.evaluate(LifecycleEvent::BeforeAgent, data).await {
            if let Some(reason) = blocked_reason(&pass.decision) {
                return Err(reason);
            }
            if let LifecycleDecision::Response(response) = &pass.decision {
                agent_context = response_context(response);
            }
            reserved = pass.prompt_delivery;
        }
    }
    Ok(hooks.carry(agent_context, reserved).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_does_not_notify_again_or_yield_to_interruption() {
        let (signal, mut state) = watch::channel(None);
        signal_cancellation(&signal, Cancellation::Shutdown);
        assert!(*state.borrow_and_update() == Some(Cancellation::Shutdown));

        for reason in [Cancellation::Interrupted, Cancellation::Shutdown] {
            signal_cancellation(&signal, reason);
            assert!(!state.has_changed().expect("cancellation sender is live"));
            assert!(*state.borrow() == Some(Cancellation::Shutdown));
        }
    }
}
