//! Dormant workspace promotion stamps.

use std::io;
use std::path::Path;

use super::release::native::probe_native_version;
use super::swap::{SwapReport, SwapRequest};
use crate::installed_set::Identity;

#[cfg(test)]
mod tests;

/// Install sidecar provenance common to a complete workspace promotion.
pub struct WorkspaceMetadata<'a> {
    pub install_method: &'a str,
    pub target: &'a str,
}

/// A staged swap with the schema identity already checked by workspace preflight.
pub struct WorkspaceRequest<'a> {
    pub swap: SwapRequest<'a>,
    pub identity: &'a Identity,
    pub metadata: Option<&'a WorkspaceMetadata<'a>>,
}

pub fn promote_staged_workspace(
    request: WorkspaceRequest<'_>,
    settle: impl FnMut(&str) -> io::Result<()>,
    after_swap: impl FnOnce() -> io::Result<()>,
) -> SwapReport {
    promote_with_probe(request, probe_native_version, settle, after_swap)
}

fn promote_with_probe(
    _request: WorkspaceRequest<'_>,
    _probe: impl FnMut(&Path) -> Option<String>,
    _settle: impl FnMut(&str) -> io::Result<()>,
    _after_swap: impl FnOnce() -> io::Result<()>,
) -> SwapReport {
    SwapReport::default()
}
