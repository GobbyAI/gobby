//! The native transcript delivery reservation boundary.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::model::CommsMessage;
use crate::store::StoreError;

#[derive(Debug)]
pub enum Reservation {
    Acquired(CommsMessage, Uuid),
    Existing(CommsMessage),
    ContentChanged,
    Blocked,
}

pub fn delivery_id(_session: Uuid, _message_key: &str) -> Uuid {
    Uuid::nil()
}

pub async fn reserve(_pool: &Pool, _reply: &CommsMessage) -> Result<Reservation, StoreError> {
    Ok(Reservation::Blocked)
}

pub async fn release(_pool: &Pool, _id: Uuid, _claim: Uuid) -> Result<bool, StoreError> {
    Ok(false)
}

pub async fn retryable(_pool: &Pool, _session: Uuid) -> Result<Vec<CommsMessage>, StoreError> {
    Ok(Vec::new())
}

pub async fn expire_waiting(_pool: &Pool, _session: Uuid) -> Result<u64, StoreError> {
    Ok(0)
}
