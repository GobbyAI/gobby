//! The one hub identity a delivery's execution binds.
//!
//! Admission compared the envelope with the hub's machine id and hands that id over parsed,
//! so execution never reads the file again (Python reads it once per process,
//! machine_id.py:44-57). Python's `_envelope_machine_mismatch` (hooks.py:161-171) refuses
//! neither a nil hub nor a remote key naming the hub; both refusals are native hardening.

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use uuid::Uuid;

use super::unavailable;

/// The hub machine and the machine the delivery was admitted for, or the refusal that
/// keeps an origin indistinguishable from the hub away from every read and write.
pub(super) fn bind(
    hub: Option<Uuid>,
    scope: EpochScope,
) -> Result<(Uuid, Uuid), AdapterExecutionError> {
    let hub = hub
        .filter(|hub| !hub.is_nil())
        .ok_or_else(|| unavailable("hub machine id unavailable"))?;
    match scope {
        EpochScope::Local => Ok((hub, hub)),
        EpochScope::Remote(machine) if machine.is_nil() || machine == hub => {
            Err(unavailable("admitted machine unavailable"))
        }
        EpochScope::Remote(machine) => Ok((hub, machine)),
    }
}
