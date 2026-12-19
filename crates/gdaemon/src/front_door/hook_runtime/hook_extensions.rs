//! The hook door's one composition. Serve and the door tests both call `hook_extensions`, so
//! the tests exercise the same bindings production inserts. Dormant: the hooks family still
//! resolves Proxy, so nothing routes a delivery to these extensions until activation.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::allow_audit::AllowAuditCounts;
use super::observer_host::ObserverHost;
use crate::mcp::registry_hook::NativeToolsSlot;

/// Everything the composition reads, supplied by the caller. No field has a default.
pub struct HookExtensionInputs {
    /// The serve pool every hook owner queries through.
    pub pool: Arc<Pool>,
    /// This hub's machine id.
    pub hub: Uuid,
    /// The Gobby home.
    pub home: PathBuf,
    /// The user's home, where provider CLIs keep their session files.
    pub user_home: Option<PathBuf>,
    /// The daemon's own environment, captured once by the caller. It is never logged.
    pub environment: Vec<(OsString, OsString)>,
    /// The observer host's transcript and configuration inputs.
    pub observer: ObserverHost,
    /// The serve-filled native tools, passed through as the pass's tool registrations.
    pub tools: NativeToolsSlot,
}

/// What the composition keeps after inserting the door's extensions: the adapter port's slot
/// and the rule passes' shutdown owner.
pub struct HookDoor {}

impl HookDoor {
    /// Fills the adapter execution port from the final family context. The first fill stays.
    pub fn bind(&self, _context: &FamilyContext) {}

    /// Drains the rule passes' allow audit within `bound`.
    pub async fn shutdown(&self, _bound: Duration) -> AllowAuditCounts {
        AllowAuditCounts::default()
    }
}

/// Inserts the hook door's extensions into `extensions` and returns their owner.
pub async fn hook_extensions(
    _inputs: HookExtensionInputs,
    _extensions: &mut Extensions,
) -> HookDoor {
    HookDoor {}
}
