//! Dormant owner for hook startup registration.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::BindingRow,
    },
};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::event::HookEvent;

pub struct HookStartupRegistration<'a> {
    _pool: &'a Pool,
    _rows: &'a HookRows<'a>,
}

impl<'a> HookStartupRegistration<'a> {
    pub fn new(pool: &'a Pool, rows: &'a HookRows<'a>) -> Self {
        Self {
            _pool: pool,
            _rows: rows,
        }
    }
}

impl StartupRegistration for HookStartupRegistration<'_> {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
