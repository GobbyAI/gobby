use gobby_core::json::Json;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TurnDisposition {
    Completed,
    EndedNonUser,
    UserInterrupted,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitKind {
    Input,
    Approval,
    Handoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitResolution {
    Resumed,
    Abandoned,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolCursor(Json);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleFieldError {
    pub field: &'static str,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct HookLifecycle {
    pub turn_disposition: TurnDisposition,
    pub wait_kind: Option<WaitKind>,
    pub wait_token: Option<String>,
    pub wait_resolution: Option<WaitResolution>,
    pub provider_turn_key: Option<String>,
    pub request_id: Option<String>,
    pub protocol_cursor: Option<ProtocolCursor>,
}

impl HookLifecycle {
    pub fn from_wire(_fields: &[(String, Json)]) -> Result<Self, LifecycleFieldError> {
        Ok(Self::default())
    }

    pub fn wire_fields(&self) -> Vec<(String, Json)> {
        Vec::new()
    }
}
