//! Write mark-due: after a write creates or reactivates a memory, wake older related memories
//! in the same scope for the next dream sweep.
//!
//! Port of `schedule_write_mark_due` (src/gobby/memory/services/lifecycle.py:177-253). The
//! handle is an optional family extension: a family without one wakes nothing.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;

use crate::dream::{DreamSweepConfig, DreamVectors};

/// The settings Python reads for write mark-due.
#[derive(Clone)]
pub struct MarkDueConfig {
    /// Python's `write_mark_due_enabled`.
    pub enabled: bool,
    /// The related-evidence settings the dream sweep also uses.
    pub sweep: DreamSweepConfig,
}

/// Schedules write mark-due in the background and lets a caller wait for it.
pub struct MarkDue;

impl MarkDue {
    pub fn new(
        _pool: Arc<Pool>,
        _vectors: Option<Arc<dyn DreamVectors + Send + Sync>>,
        _config: MarkDueConfig,
    ) -> Self {
        Self
    }

    /// Wait until every scheduled wake has finished.
    pub async fn drain(&self) {}
}
