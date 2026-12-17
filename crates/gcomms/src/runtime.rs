//! The native channel runtime: which channel's adapter is connected, why one failed to
//! connect, and its activation retry. It ports the runtime state of Python's
//! `AdapterLifecycleOperations` (`src/gobby/communications/lifecycle.py:49-416, 570-603`) and
//! the runtime half of `channel_to_dict` (`src/gobby/communications/manager.py:885-892`).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};

use crate::adapter::{AdapterError, ChannelAdapter, SecretLookup};
use crate::model::ChannelConfig;
use crate::store::StoreError;

/// The longest stored `init_error`, in characters (`lifecycle.py:157`).
pub const INIT_ERROR_MAX_CHARS: usize = 512;

/// Builds the adapter for a channel type (Python's adapter registry).
pub trait AdapterFactory: Send + Sync {
    /// A new adapter, or `None` when no adapter serves `channel_type`.
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>>;
}

/// The activation retry's backoff (`src/gobby/communications/polling.py:19-20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub base: Duration,
    pub max: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(5),
            max: Duration::from_secs(300),
        }
    }
}

impl RetryPolicy {
    /// The wait after one that failed.
    pub fn next_delay(&self, delay: Duration) -> Duration {
        delay
    }
}

/// Why a channel did not activate.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActivationError {
    /// No adapter serves the channel's type.
    #[error("No adapter registered for channel type {0}")]
    NoAdapter(String),
    /// The adapter did not connect.
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    /// The channel was deactivated, replaced or stopped while it connected.
    #[error("channel activation superseded")]
    Superseded,
}

/// The channels' adapter connections and their runtime state. Clones share one runtime.
#[derive(Clone)]
pub struct ChannelRuntime {
    _pool: Arc<Pool>,
    _factory: Arc<dyn AdapterFactory>,
    _secrets: Arc<dyn SecretLookup>,
    _policy: RetryPolicy,
}

impl ChannelRuntime {
    pub fn new(
        pool: Arc<Pool>,
        factory: Arc<dyn AdapterFactory>,
        secrets: Arc<dyn SecretLookup>,
        policy: RetryPolicy,
    ) -> Self {
        Self {
            _pool: pool,
            _factory: factory,
            _secrets: secrets,
            _policy: policy,
        }
    }

    /// Activate every enabled channel (Python's `start`).
    pub async fn start(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Connect the channel's adapter and publish it (Python's `activate_channel`).
    pub async fn activate(&self, _channel: &ChannelConfig) -> Result<(), ActivationError> {
        Ok(())
    }

    /// Activate the channel, or record why it failed (Python's `_activate_or_retry`).
    pub async fn activate_or_retry(&self, _channel: &ChannelConfig) -> bool {
        false
    }

    /// Disconnect the channel and clear its runtime state (Python's `deactivate_channel`).
    pub async fn deactivate(&self, _name: &str, _channel: Option<&ChannelConfig>) {}

    /// Disconnect every adapter and clear the runtime state (Python's `stop`).
    pub async fn stop(&self) {}

    /// Whether the channel's adapter is connected.
    pub fn is_active(&self, _name: &str) -> bool {
        false
    }

    /// The channel's pending retry (Python's `retry_status`).
    pub fn retry_status(&self, _name: &str) -> Map<String, Value> {
        Map::new()
    }

    /// The runtime fields Python's `channel_to_dict` adds to a channel row.
    pub fn runtime_fields(&self, _name: &str) -> Map<String, Value> {
        Map::new()
    }

    /// The channel's health (Python's `get_channel_status`).
    pub async fn channel_status(&self, _name: &str) -> Result<Map<String, Value>, StoreError> {
        Ok(Map::new())
    }
}
