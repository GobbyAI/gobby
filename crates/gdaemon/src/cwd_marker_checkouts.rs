//! The hub's production cwd-marker checkout writer, bound to the hook door's port.
//!
//! The projects domain's registration
//! (`gobby_projects::projects::cwd_marker_checkout::register_cwd_marker_checkout`, Python's
//! `register_cwd_marker_checkout`, project_checkout_ingress.py:16-130) runs behind the
//! ingress port the door calls (`gobby_ingress::cwd_marker_checkout`).
//!
//! Named difference (coordinator 4961909a): cwd-marker registration takes no process-wide
//! session. Python's isolation check (storage/projects.py:217-231) falls back to the
//! daemon's own `GOBBY_SESSION_ID`; the native writer passes no session, and the path-based
//! isolation block still refuses registered and rooted isolation paths.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarkerCheckout, CwdMarkerCheckoutPort,
};
use gobby_projects::projects::cwd_marker_checkout::{
    self as projects, RegistrationContext, RegistrationEffects, register_cwd_marker_checkout,
};
use uuid::Uuid;

use crate::agent_effects::cargo_target;
use crate::checkout_cargo_link::CheckoutRegistrationEffects;
use crate::front_door::hook_execution::CwdMarkerCheckouts;

/// The writer over the hub's own pool, home and machine.
pub struct CwdMarkerCheckoutWriter {
    pool: Arc<Pool>,
    home: PathBuf,
    machine: Option<Uuid>,
    effects: Effects,
}

enum Effects {
    Linked(CheckoutRegistrationEffects),
    /// The agent build root did not resolve: registration goes on and skips only the
    /// cargo link, as Python's link_checkout_cargo_target catches its ValueError
    /// (agents/cargo_target.py:253-286).
    Unlinked,
}

impl RegistrationEffects for Effects {
    fn link_cargo_target(&self, root: &Path, project_id: &str) {
        match self {
            Self::Linked(effects) => effects.link_cargo_target(root, project_id),
            Self::Unlinked => {
                tracing::warn!("Failed to link Cargo target for {}", root.display());
            }
        }
    }

    fn warn(&self, message: &str) {
        tracing::warn!("{message}");
    }
}

impl CwdMarkerCheckoutWriter {
    /// `machine` is the hub's own machine id; `build_root` is the agent build root, or
    /// `None` when it did not resolve.
    pub fn new(
        pool: Arc<Pool>,
        home: PathBuf,
        machine: Option<Uuid>,
        build_root: Option<PathBuf>,
    ) -> Self {
        let effects = match build_root {
            Some(root) => Effects::Linked(CheckoutRegistrationEffects::new(root)),
            None => Effects::Unlinked,
        };
        Self {
            pool,
            home,
            machine,
            effects,
        }
    }
}

impl CwdMarkerCheckoutPort for CwdMarkerCheckoutWriter {
    fn register<'a>(
        &'a self,
        checkout: CwdMarkerCheckout<'a>,
    ) -> BoxFut<'a, Result<bool, CheckoutRegistrationError>> {
        Box::pin(async move {
            let context = RegistrationContext {
                local_machine_id: self.machine,
                local_session_id: None,
                gobby_home: &self.home,
            };
            let checkout = projects::CwdMarkerCheckout {
                machine_id: checkout.machine_id,
                project_id: checkout.project_id,
                project_path: checkout.project_path,
                name: checkout.name,
            };
            register_cwd_marker_checkout(&self.pool, &context, checkout, &self.effects)
                .await
                .map_err(ingress_error)
        })
    }
}

/// The projects domain's refusal as the port's, variant for variant.
fn ingress_error(error: projects::CheckoutRegistrationError) -> CheckoutRegistrationError {
    use CheckoutRegistrationError as Ingress;
    use projects::CheckoutRegistrationError as Domain;
    match error {
        Domain::SoftDeleted(text) => Ingress::SoftDeleted(text),
        Domain::MissingMachineContext(text) => Ingress::MissingMachineContext(text),
        Domain::MachineOwnershipMismatch(text) => Ingress::MachineOwnershipMismatch(text),
        Domain::InvalidCheckoutRoot(text) => Ingress::InvalidCheckoutRoot(text),
        Domain::MarkerMismatch(text) => Ingress::MarkerMismatch(text),
        Domain::IsolatedAgentProjectPath(text) => Ingress::IsolatedAgentProjectPath(text),
        Domain::OverlayRejected(text) => Ingress::OverlayRejected(text),
        Domain::ProjectMissingAfterUpsert(text) => Ingress::ProjectMissingAfterUpsert(text),
        Domain::Store(text) => Ingress::Store(text),
    }
}

/// The writer as the door's `CwdMarkerCheckouts` extension, over the hub's own machine id
/// (the source of the door's `binding.hub`) and the agent build root, resolved once.
pub async fn extension(pool: Arc<Pool>, home: &Path) -> CwdMarkerCheckouts {
    let machine = gobby_core::machine::read_machine_id_from_home(home)
        .ok()
        .and_then(|id| id.parse().ok());
    let (configuration_home, build_pool) = (home.to_owned(), Arc::clone(&pool));
    let build_root = tokio::task::spawn_blocking(move || {
        cargo_target::build_root(&configuration_home, &build_pool)
    })
    .await
    .ok()
    .and_then(Result::ok);
    if build_root.is_none() {
        tracing::warn!(
            "agent build root did not resolve; cwd-marker checkouts skip the cargo link"
        );
    }
    CwdMarkerCheckouts(Arc::new(CwdMarkerCheckoutWriter::new(
        pool,
        home.to_owned(),
        machine,
        build_root,
    )))
}
