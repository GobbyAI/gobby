//! Dormant project verification refresh.

use std::path::Path;

use serde_json::Value;

/// Optional synthesis response and the policy for accepting it.
pub enum Synthesis<'a> {
    Off,
    Auto {
        response: Option<&'a Value>,
        confidence_threshold: f64,
    },
    Required {
        response: &'a Value,
        confidence_threshold: f64,
    },
}

#[derive(Debug)]
pub enum RefreshError {
    Unavailable,
}

/// A prepared verification update that can be published separately.
#[derive(Debug)]
pub struct VerificationRefresh {
    verification: Value,
}

impl VerificationRefresh {
    /// Collect checkout evidence and select verification commands.
    pub fn prepare(_root: &Path, _synthesis: Synthesis<'_>) -> Result<Self, RefreshError> {
        Err(RefreshError::Unavailable)
    }

    pub fn verification(&self) -> &Value {
        &self.verification
    }

    /// Merge the prepared verification section into the current project marker.
    pub fn publish(&self) -> Result<bool, RefreshError> {
        Err(RefreshError::Unavailable)
    }
}
