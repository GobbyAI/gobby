use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::task::Poll;

use gobby_core::family::websocket::{WsHandlerError, WsSender};
use serde_json::json;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use super::{TurnHost, TurnOwner, TurnRequest, TurnSession, chat_error_frame, error, send};
use crate::lifecycle::{LifecycleDecision, LifecycleEvent};
use crate::speech::ChatSpeech;
use crate::turn_hooks::{TurnHooks, response_context};
use crate::turn_output::{STREAM_UNAVAILABLE, TurnOutput, TurnStreamError};
use crate::turn_storage::{TurnMetadata, TurnStorage, WriteResult};
use crate::ws_lifecycle::{LIFECYCLE_DEADLINE, LifecycleCall, blocked_reason};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cancellation {
    Interrupted,
    UserStop,
    Shutdown,
}

pub(super) fn signal_cancellation(
    signal: &watch::Sender<Option<Cancellation>>,
    reason: Cancellation,
) {
    signal.send_if_modified(|cancelled| match (*cancelled, reason) {
        (None, _)
        | (Some(Cancellation::Interrupted | Cancellation::UserStop), Cancellation::Shutdown) => {
            *cancelled = Some(reason);
            true
        }
        _ => false,
    });
}

pub(super) struct TurnControl {
    pub owner: TurnOwner,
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

    fn user_stopped(&self) -> bool {
        *self.cancellation.borrow() == Some(Cancellation::UserStop)
            && matches!(self.owner, TurnOwner::Connection(_))
    }

    async fn storage_refused(
        &mut self,
        sender: &dyn WsSender,
        request: &TurnRequest,
        message_id: &str,
    ) -> Option<Result<(), WsHandlerError>> {
        let result = self
            .while_running(terminal_error(
                sender,
                self.owner,
                request,
                message_id,
                "INTERNAL_ERROR",
                "Chat target is unavailable",
                "Chat target is unavailable",
            ))
            .await;
        match result {
            Some(result) => Some(result),
            None => self.interrupted(sender, request, message_id).await,
        }
    }

    async fn interrupted(
        &self,
        sender: &dyn WsSender,
        request: &TurnRequest,
        message_id: &str,
    ) -> Option<Result<(), WsHandlerError>> {
        if !self.user_stopped() {
            return None;
        }
        let frame = json!({
            "type": "chat_stream", "request_id": request.request_id,
            "conversation_id": request.target.conversation_id, "message_id": message_id,
            "content": "", "done": true, "interrupted": true,
        });
        Some(send_terminal(sender, frame).await)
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
        .await
    {
        Some(Ok(())) => {}
        Some(Err(error)) => return Some(Err(error)),
        None => {
            return control
                .interrupted(sender, &request, &session.message_id)
                .await;
        }
    }

    if let Some(storage) = control.storage.clone() {
        match storage.user(&request).await {
            WriteResult::Written => {}
            WriteResult::Refused => {
                return control
                    .storage_refused(sender, &request, &session.message_id)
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
            return control
                .interrupted(sender, &request, &session.message_id)
                .await;
        }
        if storage.status(true).await == WriteResult::Refused {
            return control
                .storage_refused(sender, &request, &session.message_id)
                .await;
        }
    }

    let lifecycle = control.lifecycle.take();
    match control
        .while_running(before_agent(lifecycle.as_ref(), &hooks, &request))
        .await
    {
        Some(Ok(context)) => {
            if let Some(mut context) = context.filter(|context| !context.is_empty()) {
                if let Some(explicit) = request
                    .injected_context
                    .as_deref()
                    .filter(|text| !text.is_empty())
                {
                    context.push_str("\n\n");
                    context.push_str(explicit);
                }
                request.injected_context = Some(context);
            }
        }
        Some(Err(reason)) => {
            let result = control
                .while_running(terminal_error(
                    sender,
                    control.owner,
                    &request,
                    &session.message_id,
                    "INTERNAL_ERROR",
                    &reason,
                    &reason,
                ))
                .await;
            control.idle().await;
            return match result {
                Some(result) => Some(result),
                None => {
                    control
                        .interrupted(sender, &request, &session.message_id)
                        .await
                }
            };
        }
        None => {
            control.idle().await;
            return control
                .interrupted(sender, &request, &session.message_id)
                .await;
        }
    }

    let mut output = TurnOutput::new(sender, &request, &session, &hooks);
    output.set_storage(control.storage.clone());
    let streamed = control
        .while_running(stream_catching_unwind(host, &request, &mut output))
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
                            .patch(TurnMetadata {
                                external_id: Some(id),
                                ..TurnMetadata::default()
                            })
                            .await
                            != WriteResult::Written
                    {
                        sdk_id = None;
                    }
                    let frame = output.done_frame(&completion, sdk_id);
                    let owner = control.owner;
                    let delivery = async move {
                        match owner {
                            TurnOwner::Connection(_) => send_terminal(sender, frame).await,
                            TurnOwner::Caller => send(sender, frame).await,
                        }
                    };
                    control.while_running(delivery).await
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
        Some(Err(failure)) => {
            let (code, message) = failure.client_error();
            control
                .while_running(terminal_error(
                    sender,
                    control.owner,
                    &request,
                    &output.message_id(),
                    code,
                    message,
                    STREAM_UNAVAILABLE,
                ))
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
    match result {
        Some(result) => Some(result),
        None => {
            control
                .interrupted(sender, &request, &output.message_id())
                .await
        }
    }
}

async fn send_terminal(
    sender: &dyn WsSender,
    frame: serde_json::Value,
) -> Result<(), WsHandlerError> {
    // WebSocket send enqueues on call. Poll once for an immediate refusal, then
    // leave any pending write receipt to the socket broker.
    tokio::select! {
        biased;
        result = send(sender, frame) => result,
        () = std::future::ready(()) => Ok(()),
    }
}

async fn terminal_error(
    sender: &dyn WsSender,
    owner: TurnOwner,
    request: &TurnRequest,
    message_id: &str,
    code: &str,
    message: &str,
    caller_message: &str,
) -> Result<(), WsHandlerError> {
    match owner {
        TurnOwner::Connection(_) => {
            send_terminal(sender, chat_error_frame(request, message_id, code, message)).await
        }
        TurnOwner::Caller => error(sender, &request.request_id, caller_message).await,
    }
}

async fn stream_catching_unwind(
    host: &dyn TurnHost,
    request: &TurnRequest,
    output: &mut TurnOutput<'_>,
) -> Result<super::TurnCompletion, TurnStreamError> {
    let mut stream = std::pin::pin!(async { host.stream(request, output).await });
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| stream.as_mut().poll(cx))) {
            Ok(result) => result,
            Err(_) => Poll::Ready(Err(TurnStreamError::Internal)),
        },
    )
    .await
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
