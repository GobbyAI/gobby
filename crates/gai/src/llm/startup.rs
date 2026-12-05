//! The embedding check at daemon start. The AI family's start hook calls `schedule` only when
//! the native daemon owns startup.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use tokio::task::JoinHandle;

use crate::AiState;

pub fn schedule(_ctx: &FamilyContext, _state: Arc<AiState>) -> Option<JoinHandle<()>> {
    None
}
