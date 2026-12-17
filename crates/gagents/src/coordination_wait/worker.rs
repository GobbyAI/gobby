use std::future::{Future, pending};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::CoordinationWait;

pub struct CoordinationDelivery {
    pub waiter: Uuid,
    pub owner: Uuid,
    pub wait: CoordinationWait,
}

pub async fn run<F, Fut>(_pool: &Pool, _machine: Uuid, _wake: F)
where
    F: FnMut(CoordinationDelivery) -> Fut + Send,
    Fut: Future<Output = bool> + Send,
{
    pending().await
}
