//! Typed collaborator identities at the hook manager boundary.

#[cfg(test)]
mod scripted;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Collaborator {
    SessionManager,
    MemoryManager,
    WebhookDispatcher,
    CallTool,
}

impl Collaborator {
    pub fn from_recorded_name(name: &str) -> Option<Self> {
        match name {
            "session_manager" => Some(Self::SessionManager),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    GetSession,
    WebhookConfig,
}

impl Operation {
    pub fn from_recorded_call(_collaborator: Collaborator, _method: &str) -> Option<Self> {
        None
    }
}
