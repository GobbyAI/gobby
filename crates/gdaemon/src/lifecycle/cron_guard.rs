//! In-process restart-protection port for the native Cron owner.

use futures_util::future::BoxFuture;
use gobby_cron::protection::ProtectedService;
use serde_json::Value;

use crate::admin_lifecycle::admission::Caller;
use crate::admin_lifecycle::ports::{PortUnavailable, ProtectedRunsPort};

pub struct CronGuard(pub ProtectedService);

impl ProtectedRunsPort for CronGuard {
    fn protected_runs(
        &self,
        _caller: &Caller,
    ) -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
