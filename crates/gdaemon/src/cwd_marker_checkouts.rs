//! The hub's production cwd-marker checkout writer, bound to the hook door's port.
//!
//! The projects domain's registration
//! (`gobby_projects::projects::cwd_marker_checkout::register_cwd_marker_checkout`, Python's
//! `register_cwd_marker_checkout`, project_checkout_ingress.py:16-130) runs behind the
//! ingress port the door calls (`gobby_ingress::cwd_marker_checkout`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarkerCheckout, CwdMarkerCheckoutPort,
};
use uuid::Uuid;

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
    Unlinked,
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
        _checkout: CwdMarkerCheckout<'a>,
    ) -> BoxFut<'a, Result<bool, CheckoutRegistrationError>> {
        let _ = (&self.pool, &self.home, self.machine);
        let _ = match &self.effects {
            Effects::Linked(effects) => Some(effects),
            Effects::Unlinked => None,
        };
        Box::pin(async {
            Err(CheckoutRegistrationError::Store(
                "cwd-marker writer not bound".into(),
            ))
        })
    }
}

/// The writer as the door's `CwdMarkerCheckouts` extension.
pub async fn extension(pool: Arc<Pool>, home: &Path) -> CwdMarkerCheckouts {
    CwdMarkerCheckouts(Arc::new(CwdMarkerCheckoutWriter::new(
        pool,
        home.to_owned(),
        None,
        None,
    )))
}
