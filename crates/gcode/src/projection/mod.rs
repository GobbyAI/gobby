use crate::config::Context;
pub(crate) mod retire;
pub mod sync;

#[cfg(test)]
#[path = "tests/stale.rs"]
mod stale_tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionReconcileFailure {
    pub target: sync::ProjectionTarget,
    pub message: String,
}

/// Reconciles the projections of a path that lost its selector. For an overlay project the
/// graph versions of the path that no selector or pin references any more are retired. For a
/// registry project this is a no-op: a missing local selector does not make shared content
/// stale, and content GC deletes those versions once no machine references them and they have
/// aged out of git retention.
pub fn reconcile_deleted_file(ctx: &Context, file_path: &str) -> Vec<ProjectionReconcileFailure> {
    match retire::retire_overlay_paths(ctx, &[file_path.to_string()], crate::db::connect_readwrite)
    {
        Ok(()) => Vec::new(),
        Err(failure) => vec![ProjectionReconcileFailure {
            target: sync::ProjectionTarget::Graph,
            message: failure.message,
        }],
    }
}
