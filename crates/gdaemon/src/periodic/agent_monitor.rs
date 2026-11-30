use std::sync::Arc;

use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError};
use crate::lifecycle::worker_handshake::WorkerChannel;

async fn reclassify<C: WorkerChannel + Send + 'static>(
    _client: &ExchangeClient<C>,
    _recovery: Arc<RecoveryDriver>,
) -> Result<(), ExchangeError> {
    Ok(())
}

#[cfg(test)]
#[path = "agent_monitor/tests.rs"]
mod tests;
