//! The wake record: `live_wake_sent_at`, the debounce stamp a delivered wake leaves.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

pub(super) async fn record_wake(_pool: &Pool, _session: Uuid, _sent_at: DateTime<Utc>) {}
