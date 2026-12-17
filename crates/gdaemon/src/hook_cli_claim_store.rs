//! Dormant storage owner for the CLI claim decision and the startup pin.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        cli_claim::{CliClaimStore, StartupPin, StartupPinWriter, TerminalOwner},
        coordinator::StartupKey,
    },
};

/// Reads terminal rows and startup marks for a claim, and writes its take-over and pin.
pub struct HookCliClaimStore<'a> {
    pool: &'a Pool,
}

impl<'a> HookCliClaimStore<'a> {
    pub fn new(pool: &'a Pool) -> Self {
        Self { pool }
    }
}

impl CliClaimStore for HookCliClaimStore<'_> {
    fn live_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        let _ = (self.pool, key);
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn startup_pin<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        let _ = key;
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn own_expired_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        let _ = (key, cli);
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn take_over<'a>(
        &'a self,
        row: &'a TerminalOwner,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        let _ = (row, cli);
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

impl StartupPinWriter for HookCliClaimStore<'_> {
    fn pin_startup<'a>(
        &'a self,
        key: StartupKey<'a>,
        pin: StartupPin,
        displaced: Option<StartupPin>,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        let _ = (key, pin, displaced);
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

#[cfg(test)]
mod tests;
