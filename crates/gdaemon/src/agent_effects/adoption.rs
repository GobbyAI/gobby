//! Read-only Git inspection before checkout adoption.

use gobby_agents::effects::{InspectedCheckout, LocalCheckoutInspection};
use std::path::Path;

pub(super) fn inspect(
    _home: &Path,
    _request: &LocalCheckoutInspection,
) -> Result<InspectedCheckout, String> {
    Err("checkout_adoption_not_bound".into())
}

#[cfg(test)]
#[path = "adoption/tests.rs"]
mod tests;
