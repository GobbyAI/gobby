use std::collections::BTreeMap;

use super::{EmbeddingGenerationError, ProjectionSourceKind};

// Recorded from src/gobby/memory/collection_names.py for the port.
const ACTIVE_KINDS: [ProjectionSourceKind; 2] =
    [ProjectionSourceKind::Memory, ProjectionSourceKind::Tool];
const RETIRED_KINDS: &[&str] = &["gobby_github_issues"];

/// The active aliases and staging collection names for the managed kinds.
pub struct CollectionNameResolver {
    pub active_aliases: BTreeMap<ProjectionSourceKind, String>,
    pub physical_names: BTreeMap<ProjectionSourceKind, String>,
}

impl CollectionNameResolver {
    pub fn for_run(run_id: &str) -> Result<Self, EmbeddingGenerationError> {
        if run_id.is_empty() {
            return Err(EmbeddingGenerationError::MissingSwitchRunId);
        }
        Ok(Self {
            active_aliases: ACTIVE_KINDS
                .into_iter()
                .map(|kind| (kind, kind.collection_key().to_owned()))
                .collect(),
            physical_names: ACTIVE_KINDS
                .into_iter()
                .map(|kind| (kind, format!("{}@{run_id}", kind.collection_key())))
                .collect(),
        })
    }

    pub fn retired_kinds() -> &'static [&'static str] {
        RETIRED_KINDS
    }
}
