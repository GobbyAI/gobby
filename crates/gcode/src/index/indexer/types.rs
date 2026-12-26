use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::index::api::IndexWriteMode;
use crate::projection::sync::{ProjectionSyncStatus, ProjectionTarget};

use super::selector_blob::HeadBlobs;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexRequest {
    pub project_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_filter: Option<PathBuf>,
    #[serde(default)]
    pub explicit_files: Vec<PathBuf>,
    pub full: bool,
    pub require_cpp_semantics: bool,
    pub sync_projections: bool,
}

pub trait IndexProgressSink {
    fn start(&mut self, total: usize);
    fn advance(&mut self, file_path: &str);
    fn finish(&mut self);
}

#[derive(Default)]
pub struct IndexOptions<'a> {
    pub progress: Option<&'a mut dyn IndexProgressSink>,
    /// When set, the run stops starting new overlay files and new local-import
    /// lookups once this passes, leaving the rest stale or pending for a later run.
    pub deadline: Option<std::time::Instant>,
    /// Checkout-relative paths found stale by a whole-overlay scan.
    pub(crate) overlay_stale_paths: &'a [String],
    /// Maximum combined routing and provider paths when a read broadens preparation.
    pub(crate) overlay_preparation_budget: Option<usize>,
}

impl<'a> IndexOptions<'a> {
    pub(super) fn deadline_reached(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    }

    pub fn with_progress(progress: &'a mut dyn IndexProgressSink) -> Self {
        Self {
            progress: Some(progress),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexDurations {
    pub discovery_ms: u64,
    pub indexing_ms: u64,
    pub stats_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IndexDegradation {
    FileIndexError {
        file_path: String,
        message: String,
    },
    ProjectionSyncSkipped {
        reason: String,
    },
    /// `file_path` names the path the cleanup failed on; a failure that reached no path, such
    /// as a refused hub connection, omits it.
    ProjectionCleanupFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        target: ProjectionTarget,
        message: String,
    },
    CommunityRefreshFailed {
        message: String,
    },
    HotspotSnapshotFailed {
        message: String,
    },
    VectorRepairFailed {
        message: String,
    },
    ParentProjectionSyncFailed {
        parent_project_id: String,
        target: ProjectionTarget,
        message: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommunityRefreshReport {
    pub communities: usize,
    pub changed: usize,
    pub new_ids: usize,
    pub retired_ids: usize,
    pub skipped_unchanged: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexOutcome {
    pub project_id: String,
    pub scanned_files: usize,
    pub indexed_files: usize,
    pub skipped_files: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_file_types: Vec<UnsupportedFileType>,
    pub symbols_indexed: usize,
    pub imports_indexed: usize,
    pub calls_indexed: usize,
    pub unresolved_targets_indexed: usize,
    pub chunks_indexed: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tombstones_indexed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexed_file_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub graph_file_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vector_file_paths: Vec<String>,
    pub durations: IndexDurations,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<IndexDegradation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_sync: Option<ProjectionSyncStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<OverlayIndexMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub communities: Option<Box<CommunityRefreshReport>>,
    /// Overlay paths whose selector this run deleted or replaced with a tombstone. The index
    /// command and the read freshness refresh retire their unreferenced graph versions while
    /// they still hold the lock; the list is in-process routing, not part of the printed outcome.
    #[serde(skip)]
    pub deselected_paths: Vec<String>,
    #[serde(skip)]
    pub(crate) overlay_preparation_deferred: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedFileType {
    pub extension: String,
    pub files: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayIndexMetadata {
    pub overlay_project_id: String,
    pub overlay_root: String,
    pub parent_project_id: String,
    pub parent_root: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct IndexTarget<'a> {
    pub lease: Option<&'a crate::db::IndexLease>,
    pub machine_id: &'a str,
    pub project_id: &'a str,
    pub root_path: &'a Path,
    pub mode: IndexWriteMode,
    pub head_blobs: &'a HeadBlobs,
}

impl IndexOutcome {
    pub(super) fn new(project_id: &str) -> Self {
        Self {
            project_id: project_id.to_string(),
            ..Self::default()
        }
    }

    pub(super) fn defer_overlay_preparation(mut self) -> Self {
        self.overlay_preparation_deferred = true;
        self
    }

    pub(super) fn add_counts(&mut self, counts: FileIndexCounts) {
        self.indexed_files += counts.indexed_files;
        self.symbols_indexed += counts.symbols_indexed;
        self.imports_indexed += counts.imports_indexed;
        self.calls_indexed += counts.calls_indexed;
        self.unresolved_targets_indexed += counts.unresolved_targets_indexed;
        self.chunks_indexed += counts.chunks_indexed;
        if counts.indexed_files > 0 {
            self.indexed_file_paths.push(counts.file_path);
        }
    }

    pub(super) fn set_unsupported_file_types(&mut self, unsupported: Vec<UnsupportedFileType>) {
        self.unsupported_file_types = unsupported;
    }

    pub(crate) fn record_promotion_owners(&mut self, owners: impl IntoIterator<Item = String>) {
        self.vector_file_paths.clone_from(&self.indexed_file_paths);
        if self.graph_file_paths.is_empty() {
            self.graph_file_paths.clone_from(&self.indexed_file_paths);
        }
        let mut seen: HashSet<String> = self.graph_file_paths.iter().cloned().collect();
        for owner in owners {
            if seen.insert(owner.clone()) {
                self.graph_file_paths.push(owner);
            }
        }
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FileIndexCounts {
    pub(super) file_path: String,
    pub(super) indexed_files: usize,
    pub(super) symbols_indexed: usize,
    pub(super) imports_indexed: usize,
    pub(super) calls_indexed: usize,
    pub(super) unresolved_targets_indexed: usize,
    pub(super) chunks_indexed: usize,
}
