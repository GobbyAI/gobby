use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
pub enum EnvelopeError {
    InvalidObject,
    UnsupportedVersion,
    MissingHookType,
    MissingSource,
    UnsupportedSource,
    InvalidInput,
}

#[derive(Debug)]
pub struct Envelope {
    pub hook_type: String,
    pub source: String,
    pub input_data: Value,
    pub critical: bool,
    pub enqueued_at: Option<String>,
    pub response_capability: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvelopeKey(String);

impl EnvelopeKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Envelope {
    pub fn parse(_wire: &Value) -> Result<Self, EnvelopeError> {
        Err(EnvelopeError::InvalidObject)
    }

    pub fn delivery(
        &self,
        _admitted_header: Option<&str>,
        _platform_session_id: Option<&str>,
    ) -> AdapterDelivery {
        AdapterDelivery {
            key: None,
            platform_session_id: None,
            enqueued_at: None,
            input_data: self.input_data.clone(),
        }
    }
}

#[derive(Debug)]
pub struct AdapterDelivery {
    pub key: Option<EnvelopeKey>,
    pub platform_session_id: Option<String>,
    pub enqueued_at: Option<String>,
    pub input_data: Value,
}
