//! The hub's cwd-marker checkout registration, behind one port.
//!
//! Python's `register_cwd_marker_checkout` (project_checkout_ingress.py) runs when a hub
//! hook resolves its project from a `.gobby/project.json` marker. The projects domain
//! owns that writer; the hook route only calls it and answers its outcome.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// What a cwd-marker resolution hands the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CwdMarkerCheckout<'a> {
    /// The hub's own machine id, read locally; never a request's claim.
    pub machine_id: Uuid,
    /// The marker's resolved, non-empty project id.
    pub project_id: &'a str,
    /// The marker's root: the directory holding `.gobby/project.json`.
    pub project_path: &'a str,
    /// The marker's `name`, when it is a string.
    pub name: Option<&'a str>,
}

/// One variant per refusal class Python raises; each carries the writer's own text.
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
    /// A store failure: Python's `psycopg.Error`, which the hook route only logs.
    Store(String),
}

impl std::fmt::Display for CheckoutRegistrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::SoftDeleted(message)
        | Self::MissingMachineContext(message)
        | Self::MachineOwnershipMismatch(message)
        | Self::InvalidCheckoutRoot(message)
        | Self::MarkerMismatch(message)
        | Self::IsolatedAgentProjectPath(message)
        | Self::OverlayRejected(message)
        | Self::ProjectMissingAfterUpsert(message)
        | Self::Store(message)) = self;
        f.write_str(message)
    }
}

impl CheckoutRegistrationError {
    /// Whether Python raises this refusal as a `RuntimeError` (hooks.py:863) rather than
    /// a `ValueError` (hooks.py:730).
    pub fn is_runtime(&self) -> bool {
        matches!(
            self,
            Self::MachineOwnershipMismatch(_) | Self::ProjectMissingAfterUpsert(_)
        )
    }
}

/// The writer. `Ok(bool)` is its index admission, which the hook route ignores.
pub trait CwdMarkerCheckoutPort: Sync {
    fn register<'a>(
        &'a self,
        checkout: CwdMarkerCheckout<'a>,
    ) -> BoxFut<'a, Result<bool, CheckoutRegistrationError>>;
}

/// A hub cwd's `.gobby/project.json`, as Python's `get_project_context` reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CwdMarker {
    /// The marker's id, stripped and non-empty.
    pub id: String,
    /// The resolved directory holding the marker (utils/project_context.py:80, :130).
    pub root: String,
    /// The marker's `name`, when it is a string.
    pub name: Option<String>,
}

/// Python's `ProjectIdResolver._ensure_project` and `ensure_project_in_db` on the hook
/// route (src/gobby/hooks/project_context.py:65, :75-79, :93-110): the admission is
/// ignored, a store failure is one warning, and every typed refusal propagates.
pub async fn register_marker(
    writer: &dyn CwdMarkerCheckoutPort,
    machine_id: Uuid,
    marker: &CwdMarker,
) -> Result<(), CheckoutRegistrationError> {
    let checkout = CwdMarkerCheckout {
        machine_id,
        project_id: &marker.id,
        project_path: &marker.root,
        name: marker.name.as_deref(),
    };
    match writer.register(checkout).await {
        Ok(_) => Ok(()),
        Err(CheckoutRegistrationError::Store(cause)) => {
            tracing::warn!(target: "gobby.hooks", "Failed to ensure project in database: {cause}");
            Ok(())
        }
        Err(refusal) => Err(refusal),
    }
}
