//! Read-only generation-store policy for binary promotion.

use std::path::Path;
use std::time::SystemTime;

#[cfg(test)]
mod tests;

pub fn promotion_refusal(
    _bin_dir: &Path,
    _name: &str,
    _version: Option<&str>,
    _hold_token: Option<&str>,
    _now: SystemTime,
) -> Option<String> {
    Some("generation store admission unavailable".into())
}
