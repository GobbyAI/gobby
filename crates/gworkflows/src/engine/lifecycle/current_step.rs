use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::ActiveStepInstance;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{ActiveStepRead, DriverError};

/// Read the active step from the session owner on the hub.
pub struct HubActiveStepRead {
    _pool: Arc<Pool>,
}

impl HubActiveStepRead {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { _pool: pool }
    }
}

impl ActiveStepRead for HubActiveStepRead {
    fn read<'a>(
        &'a self,
        _session_id: Uuid,
        _session_variables: Option<&'a Map<String, Value>>,
    ) -> BoxFut<'a, Result<Option<ActiveStepInstance>, DriverError>> {
        Box::pin(async { Ok(None) })
    }
}
