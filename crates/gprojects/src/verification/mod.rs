//! Project verification refresh.

mod candidates;
mod evidence;
mod refresh;
mod report;
mod synthesis;

use std::io;
use std::path::Path;

use gobby_core::project_metadata::MetadataRefusal;
use serde_json::Value;

pub use candidates::VerificationCandidate;
pub(crate) use evidence::MAX_FILE_BYTES as MAX_MARKER_BYTES;
pub use refresh::VerificationRefresh;
pub(crate) use refresh::merge_held;

/// Optional synthesis response and the policy for accepting it.
pub enum Synthesis<'a> {
    Off,
    Auto {
        response: Option<&'a Value>,
        confidence_threshold: f64,
    },
    Required {
        response: &'a Value,
        confidence_threshold: f64,
    },
}

#[derive(Debug)]
pub enum RefreshError {
    /// Required synthesis did not supply an acceptable evidenced command.
    NoAcceptedSynthesis,
    /// The checkout has no `.gobby/project.json`.
    MarkerMissing,
    /// The project marker is absent or its ID or directory binding changed.
    ProjectChanged,
    /// The shared guard refused the marker or found unresolved recovery evidence.
    Metadata(MetadataRefusal),
    /// The checkout or project marker could not be opened, read or written.
    Io(io::Error),
}

/// The `verification` section of the marker in `root` as it now reads, without any guard:
/// `None` when the marker is missing, unreadable or not an object.
pub(crate) fn current_verification(root: &Path) -> Option<Value> {
    let checkout = evidence::open_checkout(root).ok()?;
    let bytes = evidence::marker_bytes(&checkout).ok()?;
    let mut marker = evidence::parse_marker(&bytes).ok()?;
    Some(marker.remove("verification").unwrap_or(Value::Null))
}
