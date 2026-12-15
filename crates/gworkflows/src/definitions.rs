//! The stored rule-definition contract.

mod attestation;
mod body;
mod effects;

pub use attestation::{AttestationAuthorship, AttestationReferenceShape, AttestationShape};
pub use body::{BodyValidationError, ErrorKind, RuleDefinitionBody, RuleTriggerEvent};
pub use effects::{
    Delivery, EffectType, ElicitationAction, PermissionDecision, RuleEffect, ToolScope,
    variable_write_targets,
};

#[cfg(test)]
#[path = "definitions/tests.rs"]
mod tests;

mod cache;
mod repo;

pub use cache::{LoadedRule, RuleDefinitionsCache, RuleSnapshot};
pub use repo::{
    DefinitionsUnavailable, RuleDefinitionSource, RuleRepository, StoredRule, decode_tags,
};
