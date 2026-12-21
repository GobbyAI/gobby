//! The production [`RunHost`]: the gterm host that `home`'s stored configuration names,
//! dialed and authenticated for each call and never spawned, as `HostExpiry` dials it
//! (`session_terminals.rs`).
//!
//! The pid is the one the last successful open proved: `open_control` checks the pidfile
//! against a live gterm host and against the host's own answer. It is kept with that open's
//! epoch and the host's start fingerprint, and it counts only while the live process at that
//! pid still has that fingerprint. A pid that may have been reused, a host whose start was not
//! read, or no successful open yet answers `None`, and then no group is checked or signalled
//! (with `None`, a stop by the host path also ends `Uncertain`). The pid is never logged.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::ControlError;
use gobby_terminals::host::{HostInfo, HostOptions, open_control};
use uuid::Uuid;

use super::{RunHost, RunHostControl};

/// What a successful open proved: the pid, the epoch and the start fingerprint.
type Proof = (u32, String, u64);

/// The gterm host of this machine, as the run terminals reach it.
pub struct GtermRunHost {
    pool: Arc<Pool>,
    home: PathBuf,
    machine: Uuid,
    /// The live start fingerprint of a pid; `gobby_terminals::host::host_start_fingerprint`.
    fingerprint: fn(u32) -> Option<u64>,
    /// What the last successful open proved.
    proven: Mutex<Option<Proof>>,
}

impl GtermRunHost {
    /// The host `home`'s stored configuration names for `machine`.
    pub fn new(pool: Arc<Pool>, home: PathBuf, machine: Uuid) -> Self {
        Self::with_fingerprint(
            pool,
            home,
            machine,
            gobby_terminals::host::host_start_fingerprint,
        )
    }

    /// As [`Self::new`], reading live start fingerprints with `fingerprint`.
    pub(crate) fn with_fingerprint(
        pool: Arc<Pool>,
        home: PathBuf,
        machine: Uuid,
        fingerprint: fn(u32) -> Option<u64>,
    ) -> Self {
        Self {
            pool,
            home,
            machine,
            fingerprint,
            proven: Mutex::new(None),
        }
    }

    /// Keep what a successful open proved. A host whose start fingerprint was not read
    /// proves no pid, and clears the one kept before.
    pub(crate) fn prove(&self, info: &HostInfo) {
        *self.kept() = info
            .start_fingerprint
            .map(|start| (info.pid, info.epoch.clone(), start));
    }

    /// The epoch of the open that proved the kept pid.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the gterm host rows only")
    )]
    pub(crate) fn proven_epoch(&self) -> Option<String> {
        self.kept().as_ref().map(|(_, epoch, _)| epoch.clone())
    }

    fn kept(&self) -> MutexGuard<'_, Option<Proof>> {
        self.proven.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RunHost for GtermRunHost {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        // A refusal names its kind only, never a configured value or path.
        let refused = |kind: &'static str| ControlError::Io(std::io::Error::other(kind));
        Box::pin(async move {
            let options = HostOptions::from_pool(&self.pool, &self.home, self.machine.to_string())
                .await
                .map_err(|_| refused("terminal host settings could not be read"))?
                .ok_or_else(|| refused("terminal host is not configured"))?;
            let (client, info) = open_control(&options)
                .await
                .map_err(|_| refused("terminal host connection failed"))?;
            self.prove(&info);
            Ok(Box::new(client) as Box<dyn RunHostControl>)
        })
    }

    fn pid(&self) -> Option<u32> {
        let (pid, start) = self.kept().as_ref().map(|(pid, _, start)| (*pid, *start))?;
        ((self.fingerprint)(pid) == Some(start)).then_some(pid)
    }
}
