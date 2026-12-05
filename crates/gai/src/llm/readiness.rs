//! Whether the embedding provider can serve requests.

use crate::AiState;
use crate::config::EmbeddingBinding;

/// The readiness verdict. `reason` may reach the startup-progress row; `log_detail` is
/// Python's failure text and goes only to the log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    pub healthy: bool,
    pub reason: Option<String>,
    pub log_detail: Option<String>,
}

pub async fn ensure_ready(_state: &AiState, _binding: &EmbeddingBinding) -> Readiness {
    Readiness {
        healthy: false,
        reason: None,
        log_detail: None,
    }
}
