use super::*;
use crate::voice_admission::VoiceChatAdmission;
use crate::ws_config::ChatMode;
use gobby_core::admission::Caller;
use tokio::sync::Mutex;

pub(crate) struct PendingTurn {
    pub(super) owner: TurnOwner,
    pub(super) target: TurnIdentity,
    token: Arc<()>,
    cancellation: watch::Sender<Option<Cancellation>>,
    pub(super) finished: watch::Receiver<Option<Result<(), String>>>,
    host: Arc<dyn TurnHost>,
}

pub(super) struct Prepared {
    pub(super) session: TurnSession,
    pub(super) host_started: bool,
    pub(super) launched: bool,
    pub(super) previous_model: Option<String>,
    pub(super) selected: bool,
    pub(super) switch_failed: bool,
    pub(super) saved_mode: Option<ChatMode>,
}

pub(crate) struct TurnDelivery {
    pub(super) sender: Arc<dyn WsSender>,
    pub(super) connection: Option<WsConnection>,
    pub(super) hidden_wake: Option<wake::WebChatWakeAdmission>,
    pub(super) voice_admission: Option<VoiceChatAdmission>,
    pub(super) voice_speech: Option<bool>,
}

impl TurnDelivery {
    pub(crate) fn new(sender: Arc<dyn WsSender>, connection: Option<&WsConnection>) -> Self {
        Self {
            sender,
            hidden_wake: None,
            connection: connection.map(|socket| WsConnection {
                id: socket.id,
                caller: socket.caller.clone(),
                sender: socket.sender.clone(),
            }),
            voice_admission: None,
            voice_speech: None,
        }
    }

    pub(super) fn owner(&self) -> TurnOwner {
        self.connection
            .as_ref()
            .map_or(TurnOwner::Caller, |socket| TurnOwner::Connection(socket.id))
    }

    pub(super) fn wake_fence(&self) -> Option<gobby_core::postgres_pool::FenceCapture> {
        self.hidden_wake
            .as_ref()
            .and_then(|wake| wake.fence.clone())
    }

    pub(super) fn wake_is_current(&self, state: &ChatState, target: &TurnIdentity) -> bool {
        self.hidden_wake
            .as_ref()
            .is_none_or(|wake| wake.is_current() && state.wake_target_is_current(target))
    }

    fn reserve_voice_admission(&self, state: &mut ChatState) -> bool {
        let Some(admission) = &self.voice_admission else {
            return true;
        };
        let Some(socket) = &self.connection else {
            return false;
        };
        if !state.voice_admission_matches(socket, admission) {
            return false;
        }
        state.forget_voice_admission(socket.id);
        true
    }
}

pub(super) async fn prepare(
    host: &dyn TurnHost,
    request: &TurnRequest,
    owner: TurnOwner,
    launched: bool,
    effort: Option<&str>,
) -> Result<Prepared, String> {
    let web = matches!(owner, TurnOwner::Connection(_));
    let previous_model = web.then(|| host.live_model(&request.target)).flatten();
    let (mut session, mut host_started) = if web {
        host.prepare_with_effort(request, effort).await?
    } else {
        host.prepare_with_host_status(request).await?
    };
    let mut selected = false;
    let mut switch_failed = false;
    if web && let Some(model) = &request.model {
        let current = host.live_model(&request.target);
        if current.as_deref() == Some(model) {
            selected = true;
        } else if !launched || current.is_some() {
            if host.switch_turn_model(&request.target, model).await.is_ok() {
                let (prepared, started) = host.prepare_with_effort(request, None).await?;
                session = prepared;
                host_started |= started;
                selected = true;
            } else {
                switch_failed = true;
            }
        }
    }
    Ok(Prepared {
        session,
        host_started,
        launched,
        previous_model,
        selected,
        switch_failed,
        saved_mode: None,
    })
}

impl ChatRuntime {
    /// The caller holds the conversation configuration lock and has authorized the target.
    pub(crate) async fn admit_preparation(
        &self,
        host: &Arc<dyn TurnHost>,
        mut request: TurnRequest,
        delivery: TurnDelivery,
        caller: &Caller,
        effort: Option<&str>,
        lock: Arc<Mutex<()>>,
    ) -> (bool, oneshot::Receiver<Result<(), WsHandlerError>>) {
        let owner = delivery.owner();
        let (mut ended, receiver) = oneshot::channel();
        let target = &request.target;
        let refuse_closed = async || {
            let sender = delivery.sender.as_ref();
            if owner == TurnOwner::Caller {
                error(sender, &request.request_id, INTAKE_CLOSED).await
            } else {
                closed_web_turn_error(sender, &request.request_id, Some(&target.conversation_id))
                    .await
            }
        };
        if self.intake_is_closed() {
            let _ = ended.send(refuse_closed().await);
            return (false, receiver);
        }
        if delivery.hidden_wake.is_none()
            && let Err(message) = self.supersede_running(host.as_ref(), target, owner).await
        {
            let result =
                preparation_error(delivery.sender.as_ref(), &request, owner, &message).await;
            let _ = ended.send(result);
            return (false, receiver);
        }
        let launched = self.is_launch(target);
        let host = host.clone();
        let effort = effort.map(str::to_owned);
        let caller = caller.clone();
        let reopen = self.preparation_handle();
        let (cancellation, mut interrupted) = watch::channel(None);
        let (completion, finished) = watch::channel(None);
        let token = Arc::new(());
        let intake = {
            let mut state = self.state();
            if *state.intake_closed.borrow() {
                Err(INTAKE_CLOSED)
            } else if !delivery.wake_is_current(&state, target)
                || !delivery.reserve_voice_admission(&mut state)
            {
                Err("Chat target is unavailable")
            } else {
                state.pending_turns.insert(
                    target.conversation_id.clone(),
                    PendingTurn {
                        owner,
                        target: target.clone(),
                        token: token.clone(),
                        cancellation,
                        finished,
                        host: host.clone(),
                    },
                );
                Ok(state.intake_closed.subscribe())
            }
        };
        let mut intake = match intake {
            Ok(intake) => intake,
            Err(message) => {
                let result = if message == INTAKE_CLOSED {
                    refuse_closed().await
                } else {
                    error(delivery.sender.as_ref(), &request.request_id, message).await
                };
                let _ = ended.send(result);
                return (false, receiver);
            }
        };
        let voice_speech = delivery.voice_speech.and_then(|enabled| {
            Some((
                Arc::clone(self.speech.as_ref()?),
                delivery.connection.as_ref()?.id,
                enabled,
            ))
        });
        tokio::spawn(wake::in_scope(delivery.wake_fence(), async move {
            let target = request.target.clone();
            if let Some((speech, connection, enabled)) = voice_speech
                && interrupted.borrow().is_none()
                && !*intake.borrow()
            {
                speech
                    .set_speech(connection, &target.session_id, enabled)
                    .await;
            }
            let selection = host.preparation_selection(&target);
            let abandoned = owner == TurnOwner::Caller;
            let mut preparation_began = false;
            let mut host_started = false;
            let id = &target.conversation_id;
            let mut mode_unsettled = false;
            let mut cleanup_failure = None;
            loop {
                let mut saved_mode = None;
                if reopen().is_some_and(|runtime| runtime.state().unsettled_modes.contains(id)) {
                    mode_unsettled = true;
                    break;
                }
                if request.live_config.is_none()
                    && request
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.mode.is_some())
                {
                    let _guard = tokio::select! {
                        biased;
                        _ = intake.changed() => break,
                        _ = interrupted.changed() => break,
                        () = ended.closed(), if abandoned => break,
                        guard = lock.clone().lock_owned() => guard,
                    };
                    let Some(runtime) = reopen() else {
                        break;
                    };
                    if interrupted.borrow().is_some()
                        || (abandoned && ended.is_closed())
                        || !runtime.is_pending_generation(&target, &token)
                        || !runtime.pending_target_matches(id, Some(&target))
                    {
                        break;
                    }
                    request.pending = runtime.pending_configuration(id);
                    let mode = request
                        .pending
                        .as_ref()
                        .and_then(|pending| pending.mode.as_deref().and_then(ChatMode::parse));
                    if let Some(mode) = mode {
                        let saved = tokio::select! {
                            biased;
                            _ = intake.changed() => break,
                            saved = runtime.persist_turn_mode(&caller, &target.session_id, mode) => saved,
                        };
                        if interrupted.borrow().is_some() || (abandoned && ended.is_closed()) {
                            break;
                        }
                        if saved.is_err() {
                            let result = chat_preparation_error(&delivery, &request).await;
                            runtime.remove_pending_generation(&target, &token);
                            completion.send_replace(Some(Ok(())));
                            let _ = ended.send(result);
                            return;
                        }
                    }
                    saved_mode = mode;
                }
                if delivery.hidden_wake.is_some()
                    && !reopen()
                        .is_some_and(|runtime| delivery.wake_is_current(&runtime.state(), &target))
                {
                    break;
                }
                preparation_began = true;
                let prepared = tokio::select! {
                    biased;
                    _ = intake.changed() => None,
                    _ = interrupted.changed() => None,
                    () = ended.closed(), if abandoned => None,
                    result = prepare(host.as_ref(), &request, owner, launched, effort.as_deref()) => Some(result),
                };
                let Some(prepared) = prepared else {
                    break;
                };
                host_started |= prepared
                    .as_ref()
                    .is_ok_and(|prepared| prepared.host_started);
                if reopen().is_some_and(|runtime| runtime.state().unsettled_modes.contains(id)) {
                    mode_unsettled = true;
                    break;
                }
                let guard = tokio::select! {
                    biased;
                    _ = intake.changed() => break,
                    _ = interrupted.changed() => break,
                    () = ended.closed(), if abandoned => break,
                    guard = lock.clone().lock_owned() => guard,
                };
                let Some(runtime) = reopen() else {
                    break;
                };
                if interrupted.borrow().is_some()
                    || (abandoned && ended.is_closed())
                    || !runtime.is_pending_generation(&target, &token)
                    || !runtime.pending_target_matches(id, Some(&target))
                    || !delivery.wake_is_current(&runtime.state(), &target)
                {
                    break;
                }
                if runtime.state().unsettled_modes.contains(id) {
                    mode_unsettled = true;
                    break;
                }
                let pending = delivery
                    .hidden_wake
                    .is_none()
                    .then(|| runtime.pending_configuration(id))
                    .flatten();
                let live_config = runtime.live_configuration(id);
                if prepared.is_ok()
                    && (pending != request.pending || live_config != request.live_config)
                {
                    // A mode change can be admitted while loading. Start again with that
                    // configuration before exposing a prompt to the previous permissions.
                    request.pending = pending;
                    request.live_config = live_config;
                    drop(guard);
                    drop(runtime);
                    match host
                        .cancel_preparation(&target, selection.as_ref(), true)
                        .await
                    {
                        Ok(()) => continue,
                        Err(message) => {
                            cleanup_failure = Some(message);
                            break;
                        }
                    }
                }
                let mut launch_end = Some(ended);
                let outcome = match prepared {
                    Ok(mut prepared) => {
                        if let Some(wake) = &delivery.hidden_wake {
                            let pending = tokio::select! {
                                biased;
                                _ = intake.changed() => false,
                                _ = interrupted.changed() => false,
                                pending = wake.has_pending() => pending,
                            };
                            if !pending || !delivery.wake_is_current(&runtime.state(), &target) {
                                ended =
                                    launch_end.expect("unpublished turn retains completion sender");
                                break;
                            }
                        }
                        prepared.saved_mode = saved_mode;
                        tokio::select! {
                            biased;
                            _ = intake.changed() => None,
                            result = runtime.launch_selected_turn(
                                &host,
                                request.clone(),
                                &delivery,
                                effort.as_deref(),
                                prepared,
                                &mut launch_end,
                            ) => Some(result),
                        }
                    }
                    Err(message) => Some(Err(message)),
                };
                let Some(outcome) =
                    outcome.filter(|result| result.is_ok() || !runtime.intake_is_closed())
                else {
                    ended = launch_end.expect("unpublished turn retains completion sender");
                    break;
                };
                if let Err(message) = outcome {
                    let result =
                        preparation_error(delivery.sender.as_ref(), &request, owner, &message)
                            .await;
                    if let Some(ended) = launch_end {
                        let _ = ended.send(result);
                    }
                }
                runtime.remove_pending_generation(&target, &token);
                completion.send_replace(Some(Ok(())));
                return;
            }
            let configuration_changed = mode_unsettled
                || reopen().is_some_and(|runtime| {
                    (delivery.hidden_wake.is_none()
                        && runtime.pending_configuration(id) != request.pending)
                        || runtime.live_configuration(id) != request.live_config
                });
            // The shutdown owner stops an existing live provider after SessionEnd.
            // Unpublished providers still belong to preparation cleanup.
            let shutting_down_live = reopen().is_some_and(|runtime| {
                runtime.intake_is_closed()
                    && runtime.conversation(id).is_some_and(|live| {
                        live.project_id == target.project_id && live.session_id == target.session_id
                    })
            });
            let cleanup = match cleanup_failure {
                Some(message) => Err(message),
                None if shutting_down_live
                    || (delivery.hidden_wake.is_some() && !preparation_began) =>
                {
                    Ok(())
                }
                None => {
                    host.cancel_preparation(
                        &target,
                        selection.as_ref(),
                        configuration_changed || host_started,
                    )
                    .await
                }
            };
            let preparation_failure = if mode_unsettled {
                Some("Chat mode is unsettled")
            } else if interrupted.borrow().is_none() && !(abandoned && ended.is_closed()) {
                cleanup.as_ref().err().map(String::as_str)
            } else {
                None
            };
            if let Some(message) = preparation_failure {
                let result =
                    preparation_error(delivery.sender.as_ref(), &request, owner, message).await;
                let _ = ended.send(result);
            } else if !*intake.borrow() {
                let frame = json!({
                    "type": "chat_stream", "request_id": request.request_id,
                    "conversation_id": target.conversation_id,
                    "message_id": request.message_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                    "content": "", "done": true, "interrupted": true,
                });
                if owner == TurnOwner::Caller {
                    let _ =
                        timeout(LIFECYCLE_DEADLINE, send(delivery.sender.as_ref(), frame)).await;
                } else {
                    enqueue_direct(delivery.sender.as_ref(), frame);
                }
            }
            if cleanup.is_ok()
                && let Some(runtime) = reopen()
            {
                runtime.remove_pending_generation(&target, &token);
            }
            completion.send_replace(Some(cleanup));
        }));
        (true, receiver)
    }

    fn is_pending_generation(&self, target: &TurnIdentity, token: &Arc<()>) -> bool {
        self.state()
            .pending_turns
            .get(&target.conversation_id)
            .is_some_and(|turn| turn.target == *target && Arc::ptr_eq(&turn.token, token))
    }

    fn remove_pending_generation(&self, target: &TurnIdentity, token: &Arc<()>) {
        let mut state = self.state();
        let id = &target.conversation_id;
        if state
            .pending_turns
            .get(id)
            .is_some_and(|turn| Arc::ptr_eq(&turn.token, token))
        {
            state.pending_turns.remove(id);
        }
    }

    pub(super) fn owned_turn_ids(&self, connection: WsConnectionId) -> Vec<String> {
        let state = self.state();
        let owner = TurnOwner::Connection(connection);
        let mut ids: Vec<_> = state
            .pending_turns
            .iter()
            .filter(|(_, turn)| turn.owner == owner)
            .map(|(id, _)| id.clone())
            .collect();
        ids.extend(
            state
                .active_turns
                .iter()
                .filter(|(id, turn)| turn.owner == owner && !state.pending_turns.contains_key(*id))
                .map(|(id, _)| id.clone()),
        );
        ids
    }

    pub(super) fn owned_turn_target(
        &self,
        id: &str,
        connection: WsConnectionId,
        include_finished: bool,
    ) -> Option<TurnIdentity> {
        let state = self.state();
        let owner = TurnOwner::Connection(connection);
        if let Some(turn) = state.pending_turns.get(id) {
            return (turn.owner == owner).then(|| turn.target.clone());
        }
        state
            .active_turns
            .get(id)
            .filter(|turn| turn.owner == owner && (include_finished || !turn.task.is_finished()))
            .map(|turn| turn.target.clone())
    }

    pub(crate) fn pending_turn_target(&self, id: &str) -> Option<TurnIdentity> {
        self.state()
            .pending_turns
            .get(id)
            .map(|turn| turn.target.clone())
    }

    pub(super) async fn cancel_pending_preparation(
        &self,
        target: &TurnIdentity,
        reason: Cancellation,
    ) -> Result<bool, String> {
        let (mut finished, host, token, retry) = {
            let state = self.state();
            let Some(turn) = state
                .pending_turns
                .get(&target.conversation_id)
                .filter(|turn| turn.target == *target)
            else {
                return Ok(false);
            };
            let retry = match turn.finished.borrow().as_ref() {
                Some(Ok(())) => return Ok(true),
                Some(Err(_)) => true,
                None => turn.finished.has_changed().is_err(),
            };
            signal_cancellation(&turn.cancellation, reason);
            (
                turn.finished.clone(),
                turn.host.clone(),
                turn.token.clone(),
                retry,
            )
        };
        if retry {
            host.end(target, TurnEnd::Stop).await?;
            self.remove_pending_generation(target, &token);
            return Ok(true);
        }
        finished
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "Chat preparation cleanup could not be confirmed".to_owned())?
            .as_ref()
            .expect("wait_for returned the cleanup result")
            .clone()?;
        Ok(true)
    }
}

async fn preparation_error(
    sender: &dyn WsSender,
    request: &TurnRequest,
    owner: TurnOwner,
    message: &str,
) -> Result<(), WsHandlerError> {
    if owner == TurnOwner::Caller {
        return error(sender, &request.request_id, message).await;
    }
    enqueue_direct(sender, preparation_error_frame(request));
    Ok(())
}

async fn chat_preparation_error(
    delivery: &TurnDelivery,
    request: &TurnRequest,
) -> Result<(), WsHandlerError> {
    let frame = preparation_error_frame(request);
    if delivery.connection.is_none() {
        return timeout(LIFECYCLE_DEADLINE, send(delivery.sender.as_ref(), frame))
            .await
            .map_err(|_| WsHandlerError)?;
    }
    enqueue_direct(delivery.sender.as_ref(), frame);
    Ok(())
}

fn preparation_error_frame(request: &TurnRequest) -> Value {
    chat_error_frame(
        request,
        &request
            .message_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        "INTERNAL_ERROR",
        "Failed to start chat session. Please try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::preparation_test_host;

    fn pending_successor() -> (ChatRuntime, TurnIdentity, Arc<()>) {
        let runtime = ChatRuntime::default();
        let target = TurnIdentity {
            conversation_id: "conversation".into(),
            project_id: "project".into(),
            session_id: "session".into(),
        };
        let token = Arc::new(());
        runtime.state().pending_turns.insert(
            target.conversation_id.clone(),
            PendingTurn {
                owner: TurnOwner::Caller,
                target: target.clone(),
                token: token.clone(),
                cancellation: watch::channel(None).0,
                finished: watch::channel(None).1,
                host: preparation_test_host(),
            },
        );
        (runtime, target, token)
    }

    #[test]
    fn stale_pending_generation_cannot_validate_a_same_target_successor() {
        let (runtime, target, successor) = pending_successor();
        let stale = Arc::new(());

        assert!(!runtime.is_pending_generation(&target, &stale));
        assert!(runtime.is_pending_generation(&target, &successor));
    }

    #[test]
    fn stale_pending_generation_cannot_remove_a_same_target_successor() {
        let (runtime, target, successor) = pending_successor();
        let stale = Arc::new(());

        runtime.remove_pending_generation(&target, &stale);
        assert!(
            runtime
                .state()
                .pending_turns
                .get(&target.conversation_id)
                .is_some_and(|pending| Arc::ptr_eq(&pending.token, &successor)),
            "stale removal must preserve the successor's token"
        );

        runtime.remove_pending_generation(&target, &successor);
        assert!(
            !runtime
                .state()
                .pending_turns
                .contains_key(&target.conversation_id)
        );
    }
}
