//! The stored-definition model that task evidence admission consults.
//!
//! Dormant: nothing constructs it in production yet.

use gobby_tasks::admission::{AdmissionPolicy, Declaration, PolicyError};
use serde_json::Value;

/// Judges an attestation author by its stored agent definition and the closure rules it
/// selects.
pub struct DefinitionAdmission;

impl AdmissionPolicy for DefinitionAdmission {
    fn definition_capabilities(&self, _definition: &Value) -> Option<Vec<String>> {
        None
    }

    fn authorship(
        &self,
        _definition: &Value,
        _rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError> {
        Ok((false, Vec::new()))
    }
}
