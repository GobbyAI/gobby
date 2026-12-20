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
use std::sync::{Arc, Mutex};

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::ControlError;
use gobby_terminals::host::HostInfo;
use uuid::Uuid;

use super::{RunHost, RunHostControl};

/// The gterm host of this machine, as the run terminals reach it.
pub struct GtermRunHost {
    pool: Arc<Pool>,
    home: PathBuf,
    machine: Uuid,
    /// The live start fingerprint of a pid; `gobby_terminals::host::host_start_fingerprint`.
    fingerprint: fn(u32) -> Option<u64>,
    /// What the last successful open proved: the pid, the epoch and the start fingerprint.
    proven: Mutex<Option<(u32, String, u64)>>,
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "dormant until GREEN 5140 wires the unhealthy sweep"
        )
    )]
    pub(crate) fn prove(&self, info: &HostInfo) {
        let _ = info;
        unimplemented!("GREEN 5140")
    }

    /// The epoch of the open that proved the kept pid.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "dormant until GREEN 5140 wires the unhealthy sweep"
        )
    )]
    pub(crate) fn proven_epoch(&self) -> Option<String> {
        unimplemented!("GREEN 5140")
    }
}

impl RunHost for GtermRunHost {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async move {
            // RED 5139: read so the stub compiles clean; GREEN 5140 dials with them.
            let _ = (&self.pool, &self.home, self.machine);
            unimplemented!("GREEN 5140")
        })
    }

    fn pid(&self) -> Option<u32> {
        // RED 5139: read so the stub compiles clean; GREEN 5140 answers from them.
        let _ = (self.fingerprint, &self.proven);
        unimplemented!("GREEN 5140")
    }
}
