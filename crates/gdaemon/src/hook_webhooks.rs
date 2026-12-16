//! Dormant webhook adapter for the native hook pipeline.

use std::time::{Duration, Instant};

use gobby_core::{family::ConfigEpoch, route_family::BoxFut};
use gobby_ingress::pipeline::{DispatchError, ordering::Webhooks};
use gobby_workflows::event::{HookEvent, HookResponse};
use tokio::sync::watch;

pub struct HookWebhooks;

impl HookWebhooks {
    pub fn new(_config: watch::Receiver<ConfigEpoch>) -> Self {
        Self
    }
}

impl Webhooks for HookWebhooks {
    fn blocking<'a>(
        &'a self,
        _event: &'a HookEvent,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}
