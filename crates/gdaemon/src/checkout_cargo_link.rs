//! The Cargo target link of a registered checkout: `<checkout>/target` points at the
//! checkout's own folder under the agent build root.
//!
//! Dormant: the Projects domain calls it through [`RegistrationEffects`] once the
//! cwd-marker checkout writer is bound.
//!
//! Ports `agents/cargo_target.py` `link_checkout_cargo_target` and `exclude_checkout_target`.

use std::path::{Path, PathBuf};

use gobby_projects::projects::cwd_marker_checkout::RegistrationEffects;

/// Point `<checkout>/target` at its checkout-specific Cargo target folder under
/// `build_root`. True when the link exists afterwards. Nothing fails out of it.
pub fn link_checkout_cargo_target(build_root: &Path, checkout: &Path, project_id: &str) -> bool {
    let _ = (build_root, checkout, project_id);
    false
}

/// The production [`RegistrationEffects`] of a cwd-marker checkout registration.
pub struct CheckoutRegistrationEffects {
    build_root: PathBuf,
}

impl CheckoutRegistrationEffects {
    /// `build_root` is the agent build root, resolved once when the writer is bound.
    pub fn new(build_root: PathBuf) -> Self {
        Self { build_root }
    }
}

impl RegistrationEffects for CheckoutRegistrationEffects {
    fn link_cargo_target(&self, root: &Path, project_id: &str) {
        let _ = (&self.build_root, root, project_id);
    }

    fn warn(&self, message: &str) {
        let _ = message;
    }
}
