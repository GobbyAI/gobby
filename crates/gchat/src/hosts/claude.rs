//! Runs Claude Code as the provider of a web chat.
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::acp::claude::{ClaudeEvent, ClaudeInitialization};
use gobby_core::acp::{ClientError, PromptInput};
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::connect_task::{ConnectCancel, ConnectTask};
use super::launch::{LaunchHistory, ProviderLaunch};
use super::state::Callbacks;
use super::{ProviderHost, StopOutcome, UNAVAILABLE};
use crate::turn_output::{TurnEvent, TurnStreamError};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_turn::{
    TurnChunk, TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};

mod context;
mod delivery;
mod events;
mod hooks;
mod permissions;
mod plan_file;
pub mod ports;
mod process;
#[cfg(all(test, unix))]
mod tests;

use delivery::Delivery;
use hooks::{Staged, Turn};
use ports::{ClaudePort, PreparedModel};
use process::{Process, StartError, failure, permission_mode};

/// Together they stay below the time the router gives an interrupt.
const INTERRUPT_LIMIT: Duration = Duration::from_secs(2);
const DRAIN_LIMIT: Duration = Duration::from_secs(1);
const MODE_LIMIT: Duration = Duration::from_secs(2);
const WINDOW_LIMIT: Duration = Duration::from_secs(2);

/// Stands in for `Host` where the daemon has no Claude port yet.
pub(super) struct Unavailable;
impl ProviderHost for Unavailable {}

pub struct Host {
    port: Arc<dyn ClaudePort>,
    chats: Mutex<HashMap<TurnIdentity, Arc<Chat>>>,
}

struct Chat {
    target: TurnIdentity,
    port: Arc<dyn ClaudePort>,
    /// The inputs of the next process. Held while a process starts or ends.
    launch: AsyncMutex<Launch>,
    /// Held by whoever reads the CLI's events.
    reading: AsyncMutex<()>,
    /// A stop has begun, so no process may start or take a prompt, and no model may load.
    stopped: watch::Sender<bool>,
    serving_stop: ConnectCancel,
    state: Mutex<ChatState>,
}

struct Launch {
    plan: ProviderLaunch,
    spawn: ConnectTask<Result<(Process, ClaudeInitialization), StartError>>,
    starting: Option<Arc<Process>>,
}

struct ChatState {
    /// It stays here until it is known to be gone.
    process: Option<Arc<Process>>,
    /// The model `process` runs on. `None` when the CLI chose it.
    prepared: Option<PreparedModel>,
    /// The next turn needs a new process.
    stale: bool,
    /// A prompt was sent and its Result has not been read.
    busy: bool,
    /// As the user selected it. It can be an endpoint selector.
    model: Option<String>,
    resume: Option<String>,
    /// History Claude does not have yet.
    history: LaunchHistory,
    /// Context that did not fit an answer and is not known to be stored. It joins the queue at
    /// the main agent's next answer. A daemon restart before that loses it.
    owed: Vec<Value>,
    /// The plan file this chat last wrote in plan mode, with links resolved.
    plan_file: Option<PathBuf>,
    transcript_reported: bool,
    turn: Option<Arc<Turn>>,
}

impl Host {
    pub fn new(port: Arc<dyn ClaudePort>) -> Self {
        Self {
            port,
            chats: Mutex::default(),
        }
    }

    fn chats(&self) -> MutexGuard<'_, HashMap<TurnIdentity, Arc<Chat>>> {
        self.chats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn chat(&self, target: &TurnIdentity) -> Option<Arc<Chat>> {
        self.chats().get(target).cloned()
    }

    /// Stop the chat and forget it, but never another chat that took its place.
    async fn end(&self, chat: &Arc<Chat>, deadline: Option<Instant>) -> Result<bool, String> {
        let ended = chat.stop(deadline).await.map_err(|_| UNAVAILABLE)?;
        let mut chats = self.chats();
        if chats
            .get(&chat.target)
            .is_some_and(|current| Arc::ptr_eq(current, chat))
        {
            chats.remove(&chat.target);
        }
        Ok(ended)
    }
}

/// Ends the authority of a turn's callbacks, also when its stream is dropped.
struct Slot<'a>(&'a Chat);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.state().turn = None;
    }
}

/// The next turn gets a new process, unless the running one confirmed its new model. That also
/// holds for a switch that is dropped.
struct Switch<'a> {
    chat: &'a Chat,
    confirmed: bool,
}

impl Drop for Switch<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.chat.state().stale = true;
        }
    }
}

/// Which endpoint serves a model. Nothing for a plain model.
fn endpoint(model: Option<&PreparedModel>) -> Option<u64> {
    Some(model?.endpoint.as_ref()?.identity)
}

impl Chat {
    fn new(target: TurnIdentity, port: Arc<dyn ClaudePort>, mut launch: ProviderLaunch) -> Self {
        let history = std::mem::replace(&mut launch.history, LaunchHistory::None);
        let state = ChatState {
            process: None,
            prepared: None,
            stale: false,
            busy: false,
            model: launch.model.clone(),
            resume: launch.provider_resume_id.clone(),
            history,
            owed: Vec::new(),
            plan_file: None,
            transcript_reported: false,
            turn: None,
        };
        Self {
            target,
            port,
            launch: AsyncMutex::new(Launch {
                plan: launch,
                spawn: ConnectTask::default(),
                starting: None,
            }),
            reading: AsyncMutex::new(()),
            stopped: watch::Sender::new(false),
            serving_stop: ConnectCancel::new(),
            state: Mutex::new(state),
        }
    }

    fn state(&self) -> MutexGuard<'_, ChatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.borrow()
    }

    /// The result of `work`, or `None` once a stop has begun. That drops the work, and with it
    /// the wait for a model server.
    async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut stopped = self.stopped.subscribe();
        let stop = async {
            let _ = stopped.wait_for(|stopped| *stopped).await;
        };
        tokio::select! {
            biased;
            () = stop => None,
            result = work => Some(result),
        }
    }

    /// The running process, or a new one that resumes the session. A caller that goes away
    /// leaves the start running, so its process always reaches the state or is gone. Only the
    /// end of the runtime cuts a start short, and then the client's own drop ends the process.
    async fn ready(
        self: &Arc<Self>,
        mode: Option<ChatMode>,
    ) -> Result<Arc<Process>, TurnStreamError> {
        let chat = self.clone();
        tokio::spawn(async move { chat.connect(mode).await })
            .await
            .unwrap_or(Err(TurnStreamError::Internal))
    }

    /// Whether the process still has the address and key its endpoint is configured with.
    fn is_current(&self, state: &ChatState) -> bool {
        let Some(running) = endpoint(state.prepared.as_ref()) else {
            return true;
        };
        let selected = state.model.as_deref();
        selected.and_then(|model| self.port.endpoint_identity(model)) == Some(running)
    }

    /// The old process has ended before the new one starts.
    async fn connect(
        self: &Arc<Self>,
        mode: Option<ChatMode>,
    ) -> Result<Arc<Process>, TurnStreamError> {
        let internal = TurnStreamError::Internal;
        let mut launch = self.launch.lock().await;
        if self.is_stopped() {
            return Err(internal);
        }
        {
            let state = self.state();
            if let Some(process) = &state.process
                && !state.stale
                && !state.busy
                && self.is_current(&state)
            {
                return Ok(process.clone());
            }
        }
        self.end_process(&mut launch, None)
            .await
            .map_err(|error| failure(&error))?;
        {
            let mut state = self.state();
            launch.plan.model.clone_from(&state.model);
            launch.plan.provider_resume_id.clone_from(&state.resume);
            // A switch while the process starts sets it again.
            state.stale = false;
        }
        if let Some(mode) = mode {
            launch.plan.permission_mode = mode;
        }
        let (process, prepared) = match self.start_process(&mut launch).await {
            Ok(started) => started,
            Err(StartError::ResumeUnconfirmed(error)) => {
                let history = self
                    .port
                    .history(&self.target, launch.plan.source_session_id.as_deref());
                let history = self.unless_stopped(history).await.ok_or(internal)?;
                let LaunchHistory::Loaded(messages) = &history else {
                    return Err(error);
                };
                if context::history_text(messages).is_none_or(|text| !self.port.deliverable(&text))
                {
                    return Err(error);
                }
                launch.plan.provider_resume_id = None;
                let started = self
                    .start_process(&mut launch)
                    .await
                    .map_err(StartError::into_stream)?;
                let mut state = self.state();
                state.resume = None;
                state.history = history;
                started
            }
            Err(error) => return Err(error.into_stream()),
        };
        {
            let mut state = self.state();
            state.process = Some(process.clone());
            state.prepared = prepared;
            state.busy = false;
        }
        launch.starting = None;
        if self.is_stopped() {
            if !self.serving_stop.is_cancelled() {
                self.end_process(&mut launch, None)
                    .await
                    .map_err(|error| failure(&error))?;
            }
            return Err(internal);
        }
        Ok(process)
    }

    async fn start_process(
        self: &Arc<Self>,
        launch: &mut Launch,
    ) -> Result<(Arc<Process>, Option<PreparedModel>), StartError> {
        let internal = || StartError::Failed(TurnStreamError::Internal);
        let inputs = self.unless_stopped(self.port.process(&self.target, &launch.plan));
        let inputs = inputs.await.and_then(Result::ok).ok_or_else(internal)?;
        if self.is_stopped() {
            return Err(internal());
        }
        let prepared = inputs.model.clone();
        let control = hooks::control(Arc::downgrade(self));
        let spawn = Process::prepare(inputs, self, &launch.plan, control).await?;
        if !launch.spawn.spawn(spawn) {
            return Err(internal());
        }
        let (process, initialize) = launch
            .spawn
            .join()
            .await
            .map_err(|_| internal())?
            .ok_or_else(internal)??;
        let process = Arc::new(process);
        launch.starting = Some(process.clone());
        let initialize = async {
            let client = process.client.read().await;
            initialize.run(&client).await
        };
        let initialized = tokio::select! {
            biased;
            () = self.serving_stop.cancelled() => return Err(internal()),
            result = initialize => result,
        };
        if let Err(error) = initialized {
            let resuming = launch.plan.provider_resume_id.is_some();
            self.end_process(launch, None)
                .await
                .map_err(|error| StartError::Failed(failure(&error)))?;
            return Err(StartError::initialize(error, resuming));
        }
        Ok((process, prepared))
    }

    /// End the process, if there is one. A call that is cut short can be repeated. The caller
    /// holds `launch`, so no other process can take its place meanwhile.
    async fn end_process(
        &self,
        launch: &mut Launch,
        deadline: Option<Instant>,
    ) -> Result<bool, ClientError> {
        let end = async {
            if let Some(Ok((process, _))) = launch.spawn.join().await.map_err(|_| {
                ClientError::UnexpectedEof("Claude launch ownership is unconfirmed".into())
            })? {
                launch.starting = Some(Arc::new(process));
            }
            let process = launch
                .starting
                .clone()
                .or_else(|| self.state().process.clone());
            let Some(process) = process else {
                return Ok(false);
            };
            let client = process.client.read().await;
            if let Some(deadline) = deadline {
                client.disconnect_serving(deadline).await?;
            } else {
                client.disconnect().await?;
            }
            if launch.starting.take().is_none() {
                self.state().process = None;
            }
            Ok(true)
        };
        if deadline.is_some() {
            end.await
        } else {
            tokio::select! {
                biased;
                () = self.serving_stop.cancelled() => {
                    Err(ClientError::UnexpectedEof("Claude is stopping with the daemon".into()))
                }
                result = end => result,
            }
        }
    }

    async fn stop(&self, deadline: Option<Instant>) -> Result<bool, ClientError> {
        if deadline.is_some() {
            self.serving_stop.cancel();
        }
        // Before the wait for `launch`, which a start holds while a model loads.
        self.stopped.send_replace(true);
        self.state().turn = None;
        let mut launch = self.launch.lock().await;
        self.end_process(&mut launch, deadline).await
    }

    /// History the next prompt owes. A failed read leaves it owed.
    async fn owed_history(&self) -> Option<String> {
        let unreadable = matches!(self.state().history, LaunchHistory::Unreadable);
        if unreadable {
            let source = self.launch.lock().await.plan.source_session_id.clone();
            let history = self.port.history(&self.target, source.as_deref()).await;
            self.state().history = history;
        }
        match &self.state().history {
            LaunchHistory::Loaded(messages) => context::history_text(messages),
            LaunchHistory::None | LaunchHistory::Unreadable => None,
        }
    }

    async fn stream(
        self: &Arc<Self>,
        request: &TurnRequest,
        output: &mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> Result<TurnCompletion, TurnStreamError> {
        let _reading = self.reading.lock().await;
        // Before anything is read that a commit of this turn compares.
        let lease = self.port.lease().map_err(|_| TurnStreamError::Internal)?;
        // Never looser than the stored mode. An unsettled mode counts as plan mode.
        let mode = callbacks
            .permission_state(&request.request_id)
            .map_or(ChatMode::Plan, |(mode, _)| mode);
        let process = self.ready(Some(mode)).await?;
        self.sync_mode(mode).await;
        let injected = request.injected_context.clone();
        let mut parts: Vec<String> = injected
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect();
        let history = self.owed_history().await;
        // Such history would fail every turn. This process gives it up before the prompt is sent.
        if history
            .as_deref()
            .is_some_and(|text| !self.port.deliverable(text))
        {
            self.state().history = LaunchHistory::None;
            tracing::warn!(session_id = %self.target.session_id, "Chat history cannot be split");
            return Err(TurnStreamError::Internal);
        }
        let has_history = history.is_some();
        parts.extend(history);
        let turn = Arc::new(Turn {
            callbacks,
            request_id: request.request_id.clone(),
            lease,
            parts: Mutex::new(parts),
            history: has_history,
            delivery: AsyncMutex::new(Delivery::new()),
            rests: AsyncMutex::default(),
            decided: Mutex::default(),
            failed: Notify::new(),
        });
        self.state().turn = Some(turn.clone());
        let slot = Slot(self);
        let result = tokio::select! {
            biased;
            () = self.serving_stop.cancelled() => return Err(TurnStreamError::Connection),
            result = self.follow(&process, &turn, request, output) => result,
        };
        drop(slot);
        let unfinished = result.is_err() && self.state().busy;
        if unfinished {
            self.request_interrupt(&process).await;
            let ended = timeout(DRAIN_LIMIT, self.drain(&process)).await;
            self.settle_interrupt(ended == Ok(true));
        }
        result
    }

    /// Send the prompt and pass on every event up to its Result.
    async fn follow(
        &self,
        process: &Process,
        turn: &Turn,
        request: &TurnRequest,
        output: &mut TurnOutput<'_>,
    ) -> Result<TurnCompletion, TurnStreamError> {
        let prompt = if request.content_blocks.is_empty() {
            PromptInput::Text(request.content.clone())
        } else {
            PromptInput::Blocks(request.content_blocks.clone())
        };
        self.state().busy = true;
        if let Err(error) = process.client.write().await.query(prompt).await {
            self.lost();
            return Err(failure(&error));
        }
        let client = process.client.read().await;
        let mut translator = events::Translator::default();
        let mut model = None;
        loop {
            let event = tokio::select! {
                biased;
                () = turn.failed.notified() => return Err(TurnStreamError::Internal),
                event = client.receive() => event,
            };
            let event = match event {
                Some(Ok(event)) => event,
                Some(Err(error)) => {
                    self.lost();
                    return Err(failure(&error));
                }
                None => {
                    self.lost();
                    return Err(TurnStreamError::Connection);
                }
            };
            self.settle_delivery(turn, &event).await;
            self.remember_session(&event);
            if let ClaudeEvent::Assistant(message) = &event
                && message["parent_tool_use_id"].is_null()
                && let Some(name) = message["message"]["model"].as_str()
            {
                model = Some(name.to_owned());
            }
            for event in translator.translate(&event) {
                emit(output, event).await?;
            }
            let ClaudeEvent::Result(result) = &event else {
                continue;
            };
            self.state().busy = false;
            let finished = translator.finish(result)?;
            if let Some(content) = finished.text {
                let chunk = TurnChunk {
                    content,
                    content_blocks: Vec::new(),
                };
                emit(output, TurnEvent::Text(chunk)).await?;
            }
            let (resume, running) = {
                let state = self.state();
                (state.resume.clone(), state.prepared.clone())
            };
            let plain = |name| PreparedModel {
                name,
                endpoint: None,
            };
            // The name in an answer says nothing about an endpoint.
            let model = match running {
                Some(running) if running.endpoint.is_some() => Some(running),
                running => model.map(plain).or(running),
            };
            let context_window = match model {
                Some(model) => timeout(WINDOW_LIMIT, self.port.context_window(&model))
                    .await
                    .unwrap_or_default(),
                None => None,
            };
            return Ok(TurnCompletion {
                sdk_session_id: finished.session_id.or(resume).unwrap_or_default(),
                tool_calls_count: finished.tool_calls_count,
                usage: finished.usage,
                context_window,
                duration_ms: finished.duration_ms,
            });
        }
    }

    /// The process is gone or cannot be trusted. The next turn starts another one.
    fn lost(&self) {
        let mut state = self.state();
        state.busy = false;
        state.stale = true;
    }

    /// Keep the id that a new process has to resume.
    fn remember_session(&self, event: &ClaudeEvent) {
        let message = match event {
            ClaudeEvent::System(message) if message["subtype"] == "init" => message,
            ClaudeEvent::Result(message) => message,
            _ => return,
        };
        if let Some(id) = message["session_id"].as_str().filter(|id| !id.is_empty()) {
            self.state().resume = Some(id.into());
        }
    }

    /// Store the queue once Claude has the answers. After a failure all of it stays owed,
    /// so queued context can be repeated and is not lost.
    async fn settle_delivery(&self, turn: &Turn, event: &ClaudeEvent) {
        let mut delivery = turn.delivery.lock().await;
        let Some(settled) = delivery.observe(event) else {
            return;
        };
        let Staged { context, owed } = &settled.rest;
        let stored = self.port.commit(&self.target, &turn.lease, context).await;
        if stored.is_err() {
            return;
        }
        self.state().owed.drain(..*owed);
        if settled.prompt {
            {
                let mut state = self.state();
                if matches!(state.history, LaunchHistory::Loaded(_)) {
                    state.history = LaunchHistory::None;
                }
            }
            let _ = turn.callbacks.prompt_delivered(&turn.request_id).await;
        }
    }

    async fn request_interrupt(&self, process: &Process) {
        let interrupt = async { process.client.read().await.interrupt().await };
        // The drain shows whether it worked.
        let _ = timeout(INTERRUPT_LIMIT, interrupt).await;
    }

    /// Read to the Result of the interrupted answer, so the next turn cannot show it.
    async fn drain(&self, process: &Process) -> bool {
        let client = process.client.read().await;
        while let Some(Ok(event)) = client.receive().await {
            self.remember_session(&event);
            if matches!(event, ClaudeEvent::Result(_)) {
                return true;
            }
        }
        false
    }

    fn settle_interrupt(&self, ended: bool) {
        if ended {
            self.state().busy = false;
        } else {
            self.lost();
        }
    }

    async fn interrupt(&self) {
        let process = {
            let state = self.state();
            state.process.clone().filter(|_| state.busy)
        };
        let Some(process) = process else {
            return;
        };
        self.request_interrupt(&process).await;
        let ended = timeout(DRAIN_LIMIT, async {
            // A stream that is still alive reads the Result itself.
            let _reading = self.reading.lock().await;
            let busy = self.state().busy;
            !busy || self.drain(&process).await
        })
        .await;
        self.settle_interrupt(ended == Ok(true));
    }

    /// Tell the running CLI the chat's mode. The host judges every call itself, so a failure
    /// only leaves the CLI behind until the next try.
    async fn sync_mode(&self, mode: ChatMode) {
        let Some(process) = self.state().process.clone() else {
            return;
        };
        let wanted = permission_mode(mode);
        let mut current = process.mode.lock().await;
        if *current == Some(wanted) {
            return;
        }
        let change = async {
            let client = process.client.read().await;
            client.set_permission_mode(wanted).await
        };
        // Unless the CLI confirms it, nobody knows whether it changed.
        *current = None;
        *current = matches!(timeout(MODE_LIMIT, change).await, Ok(Ok(()))).then_some(wanted);
    }

    async fn forget_mode(&self) {
        let process = self.state().process.clone();
        if let Some(process) = process {
            *process.mode.lock().await = None;
        }
    }

    /// The running process keeps its endpoint's address and key, so it can only change to a
    /// model of the same one.
    async fn switch_model(&self, model: &str, prepared: PreparedModel) {
        let mut switch = Switch {
            chat: self,
            confirmed: false,
        };
        let process = {
            let mut state = self.state();
            state.model = Some(model.into());
            let same = endpoint(state.prepared.as_ref()) == endpoint(Some(&prepared));
            state.process.clone().filter(|_| same && !state.stale)
        };
        let Some(process) = process else {
            return;
        };
        let changed = {
            let client = process.client.read().await;
            client.set_model(Some(&prepared.name)).await.is_ok()
        };
        let mut state = self.state();
        let current = state.process.as_ref();
        // Another switch or a new process can have come first.
        if changed
            && current.is_some_and(|current| Arc::ptr_eq(current, &process))
            && state.model.as_deref() == Some(model)
        {
            state.prepared = Some(prepared);
            switch.confirmed = true;
        }
    }
}

async fn emit(output: &mut TurnOutput<'_>, event: TurnEvent) -> Result<(), TurnStreamError> {
    output
        .event(event)
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

impl ProviderHost for Host {
    fn sync_mode<'a>(&'a self, target: &'a TurnIdentity, mode: ChatMode) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Some(chat) = self.chat(target) {
                chat.sync_mode(mode).await;
            }
        })
    }

    fn mode_context(
        &self,
        mode: ChatMode,
        approved: bool,
        feedback: Option<&str>,
    ) -> Option<String> {
        Some(context::mode_text(mode, approved, feedback))
    }

    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            // A chat that is still here may own a process.
            self.stop(&request.target).await?;
            let config = LiveConfig {
                mode: launch.permission_mode,
                provider: Some("claude".into()),
                workspace_generation: launch.workspace_generation,
                ..request.live_config.clone().unwrap_or_default()
            };
            let session_ref = launch.session_ref.clone().unwrap_or_default();
            let chat = Arc::new(Chat::new(request.target.clone(), self.port.clone(), launch));
            // It is here before its process exists, so a stop finds a start that was dropped.
            match self.chats().entry(request.target.clone()) {
                Entry::Vacant(place) => {
                    place.insert(chat.clone());
                }
                Entry::Occupied(_) => return Err(UNAVAILABLE.into()),
            }
            let Ok(process) = chat.ready(None).await else {
                if !chat.serving_stop.is_cancelled() {
                    self.end(&chat, None).await?;
                }
                return Err(UNAVAILABLE.into());
            };
            Ok(TurnSession {
                config,
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref,
                current_branch: process.current_branch.clone(),
                worktree_path: process.worktree_path.clone(),
                plan_auto_switch: true,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let chat = self
                .chat(&request.target)
                .ok_or(TurnStreamError::Internal)?;
            chat.stream(request, output, callbacks).await
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(chat) = self.chat(target) {
                chat.interrupt().await;
            }
            Ok(())
        })
    }

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let chat = self.chat(target).ok_or(UNAVAILABLE)?;
            let prepared = chat.unless_stopped(self.port.prepare(target, model)).await;
            let prepared = prepared.and_then(Result::ok).ok_or(UNAVAILABLE)?;
            chat.switch_model(model, prepared).await;
            Ok(())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            let Some(chat) = self.chat(target) else {
                return Ok(StopOutcome::AlreadyGone);
            };
            Ok(if self.end(&chat, None).await? {
                StopOutcome::Stopped
            } else {
                StopOutcome::AlreadyGone
            })
        })
    }

    fn stop_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: Instant,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            let Some(chat) = self.chat(target) else {
                return Ok(StopOutcome::AlreadyGone);
            };
            let stopped = timeout_at(deadline, self.end(&chat, Some(deadline)))
                .await
                .map_err(|_| UNAVAILABLE.to_string())??;
            Ok(if stopped {
                StopOutcome::Stopped
            } else {
                StopOutcome::AlreadyGone
            })
        })
    }
}
