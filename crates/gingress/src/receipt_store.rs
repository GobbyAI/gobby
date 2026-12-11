//! Hub storage for admitted delivery receipts.
//!
//! The native counterpart of `src/gobby/storage/hook_receipts.py` behind the
//! `pipeline::receipt::ReceiptPreparation` owner port.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};

use crate::pipeline::{
    DispatchError,
    receipt::{PreparedReceipt, ReceiptPreparation, ReceiptRequest},
};

/// Wall-clock source for the redelivery grace and transition timestamps.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Prepares delivery receipts in the hub's `hook_receipt_effects` and
/// `hook_force_continue_budgets` tables.
pub struct HubReceiptPreparation {
    pool: Arc<Pool>,
    clock: Clock,
}

impl HubReceiptPreparation {
    pub fn new(pool: Arc<Pool>, clock: Clock) -> Self {
        Self { pool, clock }
    }
}

impl ReceiptPreparation for HubReceiptPreparation {
    fn prepare<'a>(
        &'a self,
        _request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        let _ = (&self.pool, &self.clock);
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}
