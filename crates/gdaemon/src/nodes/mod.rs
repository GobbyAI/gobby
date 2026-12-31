//! Hub-owned node channels and the reconnecting node client.
pub mod admission_api;
pub mod agents;
pub mod channel;
#[cfg(all(test, unix))]
mod checkout_read;
pub mod checkouts;
pub mod code_index_warning;
pub mod detection_manifests;
pub mod hooks;
pub mod hub_ingress;
pub mod internal_api;
pub mod machines_api;
#[cfg(all(test, unix))]
pub(crate) mod mid_spawn;
pub mod prompt_delivery_failure;
pub mod registry;
pub mod release_frames;
pub mod release_target;
pub mod remote_reconcile;
pub mod remote_reconcile_effects;
pub(crate) mod remote_reconcile_job;
pub mod remote_release;
pub mod report_inbox;
pub mod reported_panes;
pub mod run_cancel;
#[cfg(any(unix, windows))]
pub mod skills;
mod source_control;
pub mod terminate_run;
pub mod terminate_verdict;

use channel::ChannelTiming;
use gobby_core::postgres_pool::Pool;
use registry::Registry;
use std::sync::Arc;

pub struct HubNodes {
    pub db: Arc<Pool>,
    pub registry: Registry,
    pub timing: ChannelTiming,
}

#[derive(Clone)]
pub enum NativeRoutes {
    Standalone(Option<Arc<Pool>>),
    Hub(Arc<HubNodes>),
}

impl Default for NativeRoutes {
    fn default() -> Self {
        Self::Standalone(None)
    }
}
