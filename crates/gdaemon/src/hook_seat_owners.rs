//! Dormant hub-side reader for Codex seat ownership.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::seat_search::{SeatOwner, SeatOwners},
};
use uuid::Uuid;

pub struct HubSeatOwners<'a> {
    _pool: &'a Pool,
    _hub_machine: Uuid,
}

impl<'a> HubSeatOwners<'a> {
    pub fn new(pool: &'a Pool, hub_machine: Uuid) -> Self {
        Self {
            _pool: pool,
            _hub_machine: hub_machine,
        }
    }
}

impl SeatOwners for HubSeatOwners<'_> {
    fn seat_owner<'a>(
        &'a self,
        _hub_machine: &'a str,
        _pid: u32,
        _create_time: f64,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        Box::pin(async { Ok(SeatOwner::None) })
    }
}

#[cfg(test)]
mod tests;
