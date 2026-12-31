//! Native live-wake decision. The terminal host binds this at activation.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::host::{
    AttentionHost, ComposerActivity, ComposerState, ForegroundProcess, GuardedWake, NodeComposer,
    WakeEffect, WakeRoute, WakeState, WakeWrite,
};

pub const WAKE_PROMPT: &str = "[Gobby] Check messages";
pub const PANE_NO_WAKES: &str = "pane_no_wakes";
const HANDOFF_PROMPT: &str = concat!(
    "Call `get_handoff()` on `gobby-sessions`, follow the returned handoff, then continue. ",
    "Consuming it is allowed and required during a restart or cutover hold; ",
    "do not wait for DAEMON BACK. `wait_for_coordination` and `send_message` stay allowed ",
    "during the hold; keep other held task work paused. ",
    "The previous `set_handoff` succeeded and compacted this session even if the transcript ",
    "shows that call as cancelled; do not call `set_handoff` again unless there is new ",
    "context pressure."
);

pub struct WakeRequest<'a> {
    pub session: Uuid,
    /// A daemon-selected wake prompt. Durable mailbox text is never a source of terminal input.
    pub prompt: &'a str,
    pub require_unread: bool,
    pub bypass_debounce: bool,
    /// A focus release re-dispatches only to the terminal it withheld the wake from.
    pub expected_terminal: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeMethod {
    NextCallContext,
    Terminal,
    WebChat,
    Sdk,
    /// A debounced wake of a sub-agent with no terminal, reported as Python's `live_wake`.
    LiveWake,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveWake {
    Delivered(WakeMethod),
    Deferred(Option<WakeMethod>, &'static str),
    Failed(Option<WakeMethod>, &'static str),
    Indeterminate(WakeMethod),
}

pub trait WebChatWake: Send + Sync {
    fn wake_web_chat(&self, session: Uuid) -> BoxFut<'_, WakeEffect>;
}

/// Decides and attempts one live wake. The caller serializes requests to the same session.
/// A focus replay carries `withheld`, the host's record of the pane its wake was withheld
/// from, and locks its terminal only under that record.
async fn dispatch_live_wake(
    host: &dyn AttentionHost,
    web_chat: &dyn WebChatWake,
    request: WakeRequest<'_>,
    withheld: Option<&(dyn Any + Send + Sync)>,
) -> Result<LiveWake, DomainError> {
    let Some(state) = host.wake_state(request.session).await? else {
        return Ok(LiveWake::Failed(None, "session_not_found"));
    };
    if let Some(refusal) = session_refusal(&state, &request) {
        return Ok(refusal);
    }
    if state.debounced && !request.bypass_debounce {
        let method = match state.route {
            WakeRoute::LocalTerminal(_) | WakeRoute::NodeTerminal { .. } => WakeMethod::Terminal,
            WakeRoute::WebChat => WakeMethod::WebChat,
            WakeRoute::Sdk => WakeMethod::LiveWake,
            WakeRoute::Unavailable => return Ok(LiveWake::Failed(None, "no_live_wake_channel")),
        };
        return Ok(LiveWake::Deferred(Some(method), "debounced"));
    }
    if let Some(expected) = request.expected_terminal
        && !matches!(&state.route, WakeRoute::LocalTerminal(id) if id == expected)
    {
        return Ok(terminal_skip("send_keys_target_unconfirmed"));
    }

    let (method, effect) = match &state.route {
        WakeRoute::LocalTerminal(id) => {
            return wake_terminal(host, &request, &state, id, withheld).await;
        }
        WakeRoute::NodeTerminal { id, machine_id } => {
            let reason = match host.node_composer(id, machine_id).await {
                NodeComposer::Empty => "node_terminal_withheld",
                NodeComposer::Draft => "composer_occupied",
                NodeComposer::Unknown => "composer_unconfirmed",
            };
            return Ok(terminal_skip(reason));
        }
        WakeRoute::WebChat => (
            WakeMethod::WebChat,
            web_chat.wake_web_chat(request.session).await,
        ),
        WakeRoute::Sdk => (
            WakeMethod::Sdk,
            host.wake_sdk(request.session, request.prompt).await,
        ),
        WakeRoute::Unavailable => return Ok(LiveWake::Failed(None, "no_live_wake_channel")),
    };
    Ok(settle_wake(host, request.session, method, effect).await)
}

async fn settle_wake(
    host: &dyn AttentionHost,
    session: Uuid,
    method: WakeMethod,
    effect: WakeEffect,
) -> LiveWake {
    match effect {
        WakeEffect::Delivered(sent_at) => {
            host.record_wake(session, sent_at).await;
            LiveWake::Delivered(method)
        }
        WakeEffect::Refused(PANE_NO_WAKES) => {
            LiveWake::Deferred(Some(WakeMethod::NextCallContext), PANE_NO_WAKES)
        }
        WakeEffect::Refused(reason) => LiveWake::Deferred(Some(method), reason),
        WakeEffect::Failed(reason) => LiveWake::Failed(Some(method), reason),
        WakeEffect::Indeterminate => LiveWake::Indeterminate(method),
        // Python's resumer-less SDK wake fails with no method (wake_sdk.py:24-26).
        WakeEffect::Unavailable => LiveWake::Failed(None, "no_live_wake_channel"),
    }
}

fn confirmed_attempt(state: &WakeState) -> Option<&str> {
    if state.status == "awaiting_handoff"
        && matches!(state.route, WakeRoute::LocalTerminal(_))
        && !state.handoff_pending
    {
        state.handoff_attempt.as_deref().filter(|id| !id.is_empty())
    } else {
        None
    }
}

fn pane_blocks_wake(state: &WakeState) -> bool {
    state.pane_no_wakes
        && confirmed_attempt(state).is_none()
        && match state.route {
            WakeRoute::LocalTerminal(_) => state.spawned_run_id.is_none(),
            WakeRoute::NodeTerminal { .. } => true,
            _ => false,
        }
}

fn session_refusal(state: &WakeState, request: &WakeRequest<'_>) -> Option<LiveWake> {
    let next_call = Some(WakeMethod::NextCallContext);
    if request.require_unread && !state.unread {
        return Some(LiveWake::Deferred(next_call, "mailbox_read"));
    }
    if pane_blocks_wake(state) {
        return Some(LiveWake::Deferred(next_call, PANE_NO_WAKES));
    }
    let reason = match state.status.as_str() {
        "active" => return Some(LiveWake::Deferred(next_call, "session_active")),
        "idle" | "paused" | "waiting" if state.handoff_pending => {
            return Some(LiveWake::Deferred(next_call, "handoff_delivery_pending"));
        }
        "idle" | "paused" | "waiting" => return None,
        "awaiting_handoff" if confirmed_attempt(state).is_some() => return None,
        "awaiting_handoff" => "session_awaiting_handoff",
        "awaiting_approval" => "session_awaiting_approval",
        "awaiting_input" => "session_awaiting_input",
        "interrupted" => "session_interrupted",
        "expired" => "session_expired",
        _ => "session_not_live",
    };
    Some(LiveWake::Deferred(None, reason))
}

fn terminal_refusal(
    current: &WakeState,
    request: &WakeRequest<'_>,
    expected: &WakeState,
) -> Option<LiveWake> {
    if current.status == "active" || (request.require_unread && !current.unread) {
        return session_refusal(current, request);
    }
    if current.route != expected.route {
        return Some(terminal_skip("send_keys_target_unconfirmed"));
    }
    if confirmed_attempt(current) != confirmed_attempt(expected) {
        return Some(LiveWake::Failed(None, "handoff_continuation_withheld"));
    }
    session_refusal(current, request)
}

fn terminal_skip(reason: &'static str) -> LiveWake {
    LiveWake::Deferred(Some(WakeMethod::Terminal), reason)
}

impl<'a> GuardedWake<'a> {
    /// A watchdog retry uses the same spawned-seat admission without requiring a mailbox item.
    pub fn spawned_recovery(
        session: Uuid,
        state: &'a WakeState,
        activity: &'a ComposerActivity,
        prompt: &'a str,
    ) -> Option<Self> {
        let run_id = state.spawned_run_id?;
        if state.handoff_pending || !matches!(state.status.as_str(), "idle" | "waiting") {
            return None;
        }
        Some(Self {
            session,
            state,
            activity,
            require_unread: false,
            effect: WakeWrite::WipeThenPrompt { run_id, prompt },
        })
    }

    pub fn session(&self) -> Uuid {
        self.session
    }

    /// The write the dispatcher authorized.
    pub fn effect(&self) -> WakeWrite<'a> {
        self.effect
    }

    /// The positively bound native run at admission, if this is a spawned seat.
    pub fn spawned_run_id(&self) -> Option<Uuid> {
        self.state.spawned_run_id
    }

    /// The composer activity the dispatcher read before authorizing the write.
    pub fn activity(&self) -> &'a ComposerActivity {
        self.activity
    }

    /// Releases the checked effect only while its authority is still current.
    pub fn revalidate(
        &self,
        current: Option<&WakeState>,
        activity: &ComposerActivity,
    ) -> Result<WakeWrite<'a>, &'static str> {
        let current = current.ok_or("session_not_found")?;
        if self.require_unread && !current.unread {
            return Err("mailbox_read");
        }
        if current.status == "active" {
            return Err("session_active");
        }
        if current.route != self.state.route {
            return Err("send_keys_target_unconfirmed");
        }
        if pane_blocks_wake(current) {
            return Err(PANE_NO_WAKES);
        }
        if let WakeWrite::WipeThenPrompt { run_id, .. } = self.effect
            && current.spawned_run_id != Some(run_id)
        {
            return Err("send_keys_target_unconfirmed");
        }
        if confirmed_attempt(current) != confirmed_attempt(self.state) {
            return Err("handoff_continuation_withheld");
        }
        if current.handoff_pending {
            return Err("handoff_delivery_pending");
        }
        if current.status != self.state.status {
            return Err("send_keys_target_unconfirmed");
        }
        if self.activity != activity {
            return Err("composer_unconfirmed");
        }
        Ok(self.effect)
    }
}

async fn wake_terminal(
    host: &dyn AttentionHost,
    request: &WakeRequest<'_>,
    state: &WakeState,
    terminal_id: &str,
    withheld: Option<&(dyn Any + Send + Sync)>,
) -> Result<LiveWake, DomainError> {
    let locked = match withheld {
        Some(withheld) => host.lock_withheld_terminal(terminal_id, withheld).await,
        None => host.lock_terminal(terminal_id).await,
    };
    let Some(mut terminal) = locked else {
        return Ok(terminal_skip("send_keys_target_unconfirmed"));
    };
    let Some(current) = host.read_state(request.session).await? else {
        return Ok(LiveWake::Failed(None, "session_not_found"));
    };
    if let Some(refusal) = terminal_refusal(&current, request, state) {
        return Ok(refusal);
    }

    let activity = terminal.activity(request.session).await;
    if !matches!(activity.state, ComposerState::Unknown) || activity.blocked_reason.is_some() {
        terminal
            .sync_composer_attention(request.session, activity.blocked_reason.as_deref())
            .await;
    }
    if activity.open_turn_fingerprint.is_some() {
        return Ok(terminal_skip("composer_unconfirmed"));
    }
    if terminal.hold_if_focused(request.session).await {
        return Ok(terminal_skip("pane_focused"));
    }
    let continuation = confirmed_attempt(state).is_some();
    let wipe = current
        .spawned_run_id
        .filter(|_| !continuation && request.prompt == WAKE_PROMPT);
    let effect = match &activity.state {
        ComposerState::Empty if activity.blocked_reason.is_none() => {
            WakeWrite::Prompt(if continuation {
                HANDOFF_PROMPT
            } else {
                request.prompt
            })
        }
        ComposerState::Held {
            text,
            unsubmitted: true,
        } if !continuation
            && activity.blocked_reason.is_none()
            && request.prompt == WAKE_PROMPT
            && text == WAKE_PROMPT =>
        {
            WakeWrite::EnterOnly
        }
        _ => match wipe {
            Some(run_id) => WakeWrite::WipeThenPrompt {
                prompt: request.prompt,
                run_id,
            },
            None if activity.state == ComposerState::Draft => {
                return Ok(terminal_skip("composer_occupied"));
            }
            None => return Ok(terminal_skip("composer_unconfirmed")),
        },
    };

    let Some(current) = host.read_state(request.session).await? else {
        return Ok(LiveWake::Failed(None, "session_not_found"));
    };
    if let Some(refusal) = terminal_refusal(&current, request, state) {
        return Ok(refusal);
    }
    let result = match terminal.foreground().await {
        ForegroundProcess::AgentCli => {
            terminal
                .write(GuardedWake {
                    session: request.session,
                    state: &current,
                    activity: &activity,
                    require_unread: request.require_unread,
                    effect,
                })
                .await
        }
        ForegroundProcess::BareShell => return Ok(terminal_skip("send_keys_target_bare_shell")),
        ForegroundProcess::Unconfirmed => return Ok(terminal_skip("send_keys_target_unconfirmed")),
    };
    drop(terminal);
    Ok(settle_wake(host, request.session, WakeMethod::Terminal, result).await)
}

/// Shared dispatcher that serializes live wakes for each session in one daemon.
#[derive(Default)]
pub struct LiveWakeDispatcher {
    sessions: Mutex<HashMap<Uuid, Weak<AsyncMutex<()>>>>,
}

impl LiveWakeDispatcher {
    pub async fn dispatch(
        &self,
        host: &dyn AttentionHost,
        web_chat: &dyn WebChatWake,
        request: WakeRequest<'_>,
    ) -> Result<LiveWake, DomainError> {
        let _session = self.lock(request.session).await;
        dispatch_live_wake(host, web_chat, request, None).await
    }

    /// Replays a wake a focused pane withheld, under the same session lock as every other
    /// wake. The replay goes only to `terminal`, the terminal that withheld it, whatever
    /// fence `request` carried. `withheld` is the host's record of that pane and travels with
    /// this request alone: the replay writes only through the host's withheld-terminal lock.
    pub async fn replay<'r>(
        &self,
        host: &dyn AttentionHost,
        web_chat: &dyn WebChatWake,
        mut request: WakeRequest<'r>,
        terminal: &'r str,
        withheld: &(dyn Any + Send + Sync),
    ) -> Result<LiveWake, DomainError> {
        request.expected_terminal = Some(terminal);
        let _session = self.lock(request.session).await;
        dispatch_live_wake(host, web_chat, request, Some(withheld)).await
    }

    async fn lock(&self, session: Uuid) -> OwnedMutexGuard<()> {
        let lock = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.retain(|_, lock| lock.strong_count() > 0);
            sessions
                .get(&session)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(AsyncMutex::new(()));
                    sessions.insert(session, Arc::downgrade(&lock));
                    lock
                })
        };
        lock.lock_owned().await
    }
}
