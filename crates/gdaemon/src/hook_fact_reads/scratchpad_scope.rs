use std::path::PathBuf;

use gobby_workflows::engine::OwnershipReadError;
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};

use super::{ownership_unavailable, resolve_ownership_path};

const MARKERS: &[&str] = &[
    "agent-scratchpad",
    "agent-scratchpads",
    "gobby-agent-scratchpad",
    "gobby-agent-scratchpads",
    "scratchpad",
    "scratchpads",
];
const PREFIXES: &[&str] = &[
    "agent-scratchpad",
    "codex-scratchpad",
    "gobby-agent-scratchpad",
    "gobby-scratchpad",
];

pub(super) fn read_local<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    project_path: Option<&str>,
    paths: &[String],
) -> Result<bool, OwnershipReadError> {
    // This runs only for a local epoch. The resolver and temp root both use the
    // local execution environment, rather than any path hint from a node.
    let project = project_path
        .map(|path| resolve_ownership_path(checkout, path, None))
        .transpose()?;
    let roots: Vec<_> = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
    ]
    .into_iter()
    .filter(|path| path.is_absolute())
    .filter_map(|path| path.canonicalize().ok())
    .collect();
    if roots.is_empty() {
        return Err(ownership_unavailable(
            "local temp roots could not be resolved",
        ));
    }

    for raw in paths {
        let path = resolve_ownership_path(checkout, raw, None)?;
        if project.as_ref().is_some_and(|root| path.starts_with(root))
            || !roots.iter().any(|root| path.starts_with(root))
            || !path.components().any(|component| {
                let marker = component.as_os_str().to_string_lossy().to_ascii_lowercase();
                MARKERS.contains(&marker.as_str())
                    || PREFIXES.iter().any(|prefix| marker.starts_with(prefix))
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}
