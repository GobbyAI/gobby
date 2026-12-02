use serde_json::Value;

#[derive(Debug)]
pub struct BodyValidationError;

#[derive(Debug)]
pub struct RuleDefinitionBody {
    pub normalized: Value,
}

impl RuleDefinitionBody {
    /// Validate a persisted body and preserve its normalized JSON representation.
    pub fn parse(_value: &Value) -> Result<Self, BodyValidationError> {
        Err(BodyValidationError)
    }
}
