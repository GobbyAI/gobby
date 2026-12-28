//! Immutable review snapshots and Python-compatible review evidence.

mod checkpoint;
#[cfg(unix)]
mod coverage;
mod envelope;
mod manifest;
mod repairs;
mod section;
pub mod store;

use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::TransactionError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use checkpoint::{append_round_entry, parse_checkpoints, render_checkpoint, verify_checkpoint};
#[cfg(unix)]
pub use coverage::{complexity, coverage_attestation};
pub use envelope::{LANES, validate_round_result};
pub use manifest::render_manifest;
pub use repairs::apply_repairs;
pub use section::{
    SectionHash, build_section_manifest, changed_reviewed_sections, verify_reviewed,
};

#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    #[error("{message}")]
    Rejected {
        code: &'static str,
        message: std::borrow::Cow<'static, str>,
        retryable: bool,
        details: Value,
    },
    #[error("plan review evidence is unavailable")]
    Database(#[from] TransactionError),
}

impl From<postgres::Error> for EvidenceError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error.into())
    }
}

impl EvidenceError {
    pub fn refusal(code: &'static str, message: &'static str) -> Self {
        Self::Rejected {
            code,
            message: message.into(),
            retryable: false,
            details: Value::Null,
        }
    }

    pub fn retry(code: &'static str, message: &'static str, details: Value) -> Self {
        Self::Rejected {
            code,
            message: message.into(),
            retryable: true,
            details,
        }
    }

    pub fn with_details(
        code: &'static str,
        message: impl Into<std::borrow::Cow<'static, str>>,
        details: Value,
    ) -> Self {
        Self::Rejected {
            code,
            message: message.into(),
            retryable: false,
            details,
        }
    }

    pub fn not_found() -> Self {
        Self::refusal("evidence_not_found", "plan review evidence was not found")
    }

    pub fn answer(&self) -> Value {
        let (code, message, retryable, details) = match self {
            Self::Rejected {
                code,
                message,
                retryable,
                details,
            } => (*code, message.as_ref(), *retryable, details.as_object()),
            Self::Database(_) => (
                "review_evidence_failed",
                "plan review evidence is unavailable",
                false,
                None,
            ),
        };
        let mut result = json!({
            "ok": false, "error": code, "message": message, "retryable": retryable,
            "errors": [{"error": code, "message": message}]
        });
        if let (Some(payload), Some(details)) = (result.as_object_mut(), details) {
            payload.extend(details.clone());
        }
        result
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn canonical_digest(value: &Value) -> Result<String, EvidenceError> {
    dumps(&Json::from(value), CANONICAL)
        .map(|encoded| sha256(encoded.as_bytes()))
        .map_err(|_| EvidenceError::refusal("invalid_json", "review payload is not canonical JSON"))
}
