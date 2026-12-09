//! Shared memory reference resolution for pre-resolved project facts.

use uuid::Uuid;

use crate::store::{MemoryStore, Result};

pub(crate) enum IdResolution {
    Found(Uuid),
    Missing,
    Ambiguous(Vec<Uuid>),
}

pub(crate) async fn resolve(
    _store: &MemoryStore,
    _reference: &str,
    _resolved_project: Option<&str>,
) -> Result<IdResolution> {
    Ok(IdResolution::Missing)
}

pub(crate) fn ambiguity_message(reference: &str, candidates: &[Uuid]) -> String {
    let candidates = candidates
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!("Memory reference '{reference}' is ambiguous; candidates: {candidates}")
}
