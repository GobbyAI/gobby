use super::*;
use tokio::sync::Mutex;

pub(crate) struct PendingTurn {
    pub(super) owner: TurnOwner,
    pub(super) target: TurnIdentity,
    token: Arc<()>,
    cancellation: watch::Sender<Option<Cancellation>>,
    finished: watch::Receiver<()>,
}

pub(super) struct Prepared {
    pub(super) session: TurnSession,
    pub(super) host_started: bool,
    pub(super) launched: bool,
    pub(super) previous_model: Option<String>,
    pub(super) selected: bool,
    pub(super) switch_failed: bool,
}

pub(super) struct TurnDelivery {
    pub(super) sender: Arc<dyn WsSender>,
    pub(super) connection: Option<WsConnection>,
}

impl TurnDelivery {
    pub(super) fn new(sender: Arc<dyn WsSender>, connection: Option<&WsConnection>) -> Self {
        Self {
            sender,
            connection: connection.map(|socket| WsConnection {
                id: socket.id,
                caller: socket.caller.clone(),
                sender: socket.sender.clone(),
            }),
        }
    }

    pub(super) fn owner(&self) -> TurnOwner {
        self.connection
            .as_ref()
            .map_or(TurnOwner::Caller, |socket| TurnOwner::Connection(socket.id))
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
    })
}

impl ChatRuntime {
    /// The caller holds the conversation configuration lock and has authorized the target.
    pub(crate) async fn admit_preparation(
        &self,
        host: &Arc<dyn TurnHost>,
        mut request: TurnRequest,
        sender: Arc<dyn WsSender>,
        connection: Option<&WsConnection>,
        effort: Option<&str>,
        lock: Arc<Mutex<()>>,
    ) -> oneshot::Receiver<Result<(), WsHandlerError>> {
        let owner = connection.map_or(TurnOwner::Caller, |socket| TurnOwner::Connection(socket.id));
        let (mut ended, receiver) = oneshot::channel();
        let target = &request.target;
        self.cancel_pending_preparation(target, Cancellation::Interrupted)
            .await;
        if let Err(message) = self.supersede_running(host.as_ref(), target, owner).await {
            let result = preparation_error(sender.as_ref(), &request, owner, &message).await;
            let _ = ended.send(result);
            return receiver;
        }
        let launched = self.is_launch(target);
        let host = host.clone();
        let effort = effort.map(str::to_owned);
        let delivery = TurnDelivery::new(sender, connection);
        let reopen = self.preparation_handle();
        let (cancellation, mut interrupted) = watch::channel(None);
        let (completion, finished) = watch::channel(());
        let token = Arc::new(());
        self.state().pending_turns.insert(
            target.conversation_id.clone(),
            PendingTurn {
                owner,
                target: target.clone(),
                token: token.clone(),
                cancellation,
                finished,
            },
        );
        tokio::spawn(async move {
            let _completion = completion;
            let target = request.target.clone();
            let selection = host.preparation_selection(&target);
            let abandoned = owner == TurnOwner::Caller;
            let mut host_started = false;
            loop {
                let prepared = tokio::select! {
                    biased;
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
                let guard = tokio::select! {
                    biased;
                    _ = interrupted.changed() => break,
                    () = ended.closed(), if abandoned => break,
                    guard = lock.clone().lock_owned() => guard,
                };
                let Some(runtime) = reopen() else {
                    break;
                };
                let id = &target.conversation_id;
                if interrupted.borrow().is_some()
                    || (abandoned && ended.is_closed())
                    || !runtime.is_pending_generation(&target, &token)
                    || !runtime.pending_project_matches(id, Some(&target.project_id))
                {
                    break;
                }
                let pending = runtime.pending_configuration(id);
                if prepared.is_ok() && pending != request.pending {
                    // A mode change can be admitted while loading. Start again with that
                    // configuration before exposing a prompt to the previous permissions.
                    request.pending = pending;
                    drop(guard);
                    drop(runtime);
                    match host
                        .cancel_preparation(&target, selection.as_ref(), true)
                        .await
                    {
                        Ok(()) => continue,
                        Err(_) if interrupted.borrow().is_some() => break,
                        Err(message) => {
                            if let Some(runtime) = reopen() {
                                runtime.remove_pending_generation(&target, &token);
                            }
                            let result = preparation_error(
                                delivery.sender.as_ref(),
                                &request,
                                owner,
                                &message,
                            )
                            .await;
                            let _ = ended.send(result);
                            return;
                        }
                    }
                }
                let mut ended = Some(ended);
                let outcome = match prepared {
                    Ok(prepared) => {
                        runtime
                            .launch_selected_turn(
                                &host,
                                request.clone(),
                                &delivery,
                                effort.as_deref(),
                                prepared,
                                &mut ended,
                            )
                            .await
                    }
                    Err(message) => Err(message),
                };
                runtime.remove_pending_generation(&target, &token);
                if let Err(message) = outcome {
                    let result =
                        preparation_error(delivery.sender.as_ref(), &request, owner, &message)
                            .await;
                    if let Some(ended) = ended {
                        let _ = ended.send(result);
                    }
                }
                return;
            }
            let configuration_changed = reopen().is_some_and(|runtime| {
                runtime.pending_configuration(&target.conversation_id) != request.pending
            });
            if host
                .cancel_preparation(
                    &target,
                    selection.as_ref(),
                    configuration_changed || host_started,
                )
                .await
                .is_err()
            {
                tracing::warn!("Chat preparation cleanup failed");
            }
            let frame = json!({
                "type": "chat_stream", "request_id": request.request_id,
                "conversation_id": target.conversation_id,
                "message_id": request.message_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                "content": "", "done": true, "interrupted": true,
            });
            if owner == TurnOwner::Caller {
                let _ = timeout(LIFECYCLE_DEADLINE, send(delivery.sender.as_ref(), frame)).await;
            } else {
                enqueue_direct(delivery.sender.as_ref(), frame);
            }
            if let Some(runtime) = reopen() {
                runtime.remove_pending_generation(&target, &token);
            }
        });
        receiver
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
    ) -> bool {
        let mut finished = {
            let state = self.state();
            let Some(turn) = state
                .pending_turns
                .get(&target.conversation_id)
                .filter(|turn| turn.target == *target)
            else {
                return false;
            };
            signal_cancellation(&turn.cancellation, reason);
            turn.finished.clone()
        };
        let _ = finished.changed().await;
        true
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
    let frame = chat_error_frame(
        request,
        &request
            .message_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        "INTERNAL_ERROR",
        "Failed to start chat session. Please try again.",
    );
    enqueue_direct(sender, frame);
    Ok(())
}
