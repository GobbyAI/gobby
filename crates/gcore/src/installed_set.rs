//! The installed native binary set's coherence view, as Python's
//! `collect_installed_binary_set` builds it (`src/gobby/storage/schema_divergence.py:73-157`)
//! with the member probe of `src/gobby/install/bin_set_coherence.py:44-115`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// The coherent set's members, in Python's `SET_MEMBERS` order.
pub const SET_MEMBERS: [&str; 3] = ["gcode", "gdaemon", "ghook"];
/// The installed set's schema identity pin under the bin directory.
pub const IDENTITY_STAMP_NAME: &str = ".gdaemon-schema-identity.json";
/// The remedy every set refusal ends with.
pub const REBUILD_REMEDY: &str = "rebuild and install all three together";
/// Each member probe's bound.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A validated schema identity: exactly Python's six fields, ordered by key.
pub type Identity = BTreeMap<String, serde_json::Value>;

/// One installed member whose embedded identity does not match the pin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mismatch {
    pub member: String,
    pub identity: Identity,
}

/// The read-only coherence view of the installed set.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InstalledSet {
    pub pin_identity: Option<Identity>,
    pub mismatches: Vec<Mismatch>,
    /// Members whose probe failed, with the probe's own reason.
    pub unreadable_members: Vec<(String, String)>,
    pub pin_error: Option<String>,
}

impl InstalledSet {
    /// True when a member disagrees with the pin, a member is unreadable, or the pin is.
    pub fn mixed(&self) -> bool {
        false
    }

    /// The set mismatch with every affected member and identity.
    pub fn describe(&self) -> String {
        String::new()
    }

    /// `"{describe}; {REBUILD_REMEDY}"` for a mixed set, else `None`.
    pub fn refusal(&self) -> Option<String> {
        None
    }
}

/// Narrows a parsed `schema version --json` payload to the identity contract.
pub fn validate_identity(_parsed: &serde_json::Value) -> Result<Identity, String> {
    Err(String::new())
}

/// `v{latest_version} {compact sorted JSON}`, or `unreadable`.
pub fn render_identity(_identity: Option<&Identity>) -> String {
    String::new()
}

/// Probes one member's embedded schema identity under [`PROBE_TIMEOUT`].
pub fn probe_member(binary: &Path, member: &str) -> Result<Identity, String> {
    probe_member_within(binary, member, PROBE_TIMEOUT)
}

/// Probes the installed members under `bin_dir` and compares them with the pin.
pub fn collect(_bin_dir: &Path) -> InstalledSet {
    InstalledSet::default()
}

fn probe_member_within(
    _binary: &Path,
    _member: &str,
    _timeout: Duration,
) -> Result<Identity, String> {
    Err(String::new())
}

#[cfg(test)]
#[path = "installed_set/tests.rs"]
mod tests;
