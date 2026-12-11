//! The domain contract for registering a local cwd-marker checkout.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

pub struct CwdMarkerCheckout<'a> {
    pub machine_id: Uuid,
    pub project_id: &'a str,
    pub project_path: &'a str,
    pub name: Option<&'a str>,
}

/// Local authority and host state, supplied by the production composition owner.
pub struct RegistrationContext<'a> {
    pub local_machine_id: Option<Uuid>,
    pub local_session_id: Option<Uuid>,
    pub gobby_home: &'a Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutRegistrationError {
    SoftDeleted(String),
    MissingMachineContext(String),
    MachineOwnershipMismatch(String),
    InvalidCheckoutRoot(String),
    MarkerMismatch(String),
    IsolatedAgentProjectPath(String),
    OverlayRejected(String),
    ProjectMissingAfterUpsert(String),
    Store(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrationProject {
    pub name: String,
    pub deleted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    IsolatedSession,
    IsolationPath,
    RegisteredOverlay,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutInsert {
    Registered,
    Conflict(PathBuf),
    RootTaken,
}

/// Persistence observations are injectable so repeated reads and failed upserts
/// can be tested deterministically, without a live hook or external process.
pub trait RegistrationStore: Sync {
    fn project(
        &self,
        id: Uuid,
    ) -> BoxFut<'_, Result<Option<RegistrationProject>, CheckoutRegistrationError>>;
    fn ensure_project<'a>(
        &'a self,
        id: Uuid,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), CheckoutRegistrationError>>;
    fn block_reason<'a>(
        &'a self,
        context: &'a RegistrationContext<'a>,
        machine: Uuid,
        path: &'a Path,
    ) -> BoxFut<'a, Result<Option<BlockReason>, CheckoutRegistrationError>>;
    fn register<'a>(
        &'a self,
        machine: Uuid,
        id: Uuid,
        root: &'a Path,
    ) -> BoxFut<'a, Result<CheckoutInsert, CheckoutRegistrationError>>;
}

/// The production cargo-target helper is a later binding; this domain owns the
/// decision to invoke it and the warning text, not its implementation.
pub trait RegistrationEffects: Sync {
    fn link_cargo_target(&self, root: &Path, project_id: &str);
    fn warn(&self, message: &str);
}

/// Return whether the local marker checkout may be indexed.
pub async fn register_cwd_marker_checkout(
    _store: &dyn RegistrationStore,
    _context: &RegistrationContext<'_>,
    _checkout: CwdMarkerCheckout<'_>,
    _effects: &dyn RegistrationEffects,
) -> Result<bool, CheckoutRegistrationError> {
    Err(not_implemented())
}

fn not_implemented() -> CheckoutRegistrationError {
    CheckoutRegistrationError::Store("checkout registration is not implemented".into())
}

/// The production persistence adapter; behavior is deliberately absent in the red.
impl RegistrationStore for Arc<Pool> {
    fn project(
        &self,
        _id: Uuid,
    ) -> BoxFut<'_, Result<Option<RegistrationProject>, CheckoutRegistrationError>> {
        Box::pin(async { Err(not_implemented()) })
    }

    fn ensure_project<'a>(
        &'a self,
        _id: Uuid,
        _name: &'a str,
    ) -> BoxFut<'a, Result<(), CheckoutRegistrationError>> {
        Box::pin(async { Err(not_implemented()) })
    }

    fn block_reason<'a>(
        &'a self,
        _context: &'a RegistrationContext<'a>,
        _machine: Uuid,
        _path: &'a Path,
    ) -> BoxFut<'a, Result<Option<BlockReason>, CheckoutRegistrationError>> {
        Box::pin(async { Err(not_implemented()) })
    }

    fn register<'a>(
        &'a self,
        _machine: Uuid,
        _id: Uuid,
        _root: &'a Path,
    ) -> BoxFut<'a, Result<CheckoutInsert, CheckoutRegistrationError>> {
        Box::pin(async { Err(not_implemented()) })
    }
}
