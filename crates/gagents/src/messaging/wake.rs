//! Native live-wake decision. The terminal host binds this at activation.

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::host::{AttentionHost, WakeEffect};

pub const WAKE_PROMPT: &str = "[Gobby] Check messages";

pub struct WakeRequest<'a> {
    pub session: Uuid,
    pub prompt: &'a str,
    pub require_unread: bool,
    pub bypass_debounce: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeMethod {
    NextCallContext,
    Terminal,
    WebChat,
    Sdk,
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
pub async fn dispatch_live_wake(
    _host: &dyn AttentionHost,
    _web_chat: &dyn WebChatWake,
    _request: WakeRequest<'_>,
) -> Result<LiveWake, DomainError> {
    Ok(LiveWake::Failed(None, "no_live_wake_channel"))
}
