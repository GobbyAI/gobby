//! Shared memory reference resolution for pre-resolved project facts.

use uuid::Uuid;

use crate::store::{MemoryStore, Result};

pub(crate) enum IdResolution {
    Found(Uuid),
    Missing,
    Ambiguous(Vec<Uuid>),
}

pub(crate) async fn resolve(
    store: &MemoryStore,
    reference: &str,
    resolved_project: Option<&str>,
) -> Result<IdResolution> {
    let connection = store.pool().get().await?;
    if let Ok(id) = Uuid::parse_str(reference) {
        let row = connection
            .query_opt(
                "SELECT m.id FROM memories AS m
                 WHERE ($1::text IS NULL OR m.project_id = $1::text::uuid OR m.is_global IS TRUE)
                   AND m.id = $2",
                &[&resolved_project, &id],
            )
            .await?;
        return Ok(if row.is_some() {
            IdResolution::Found(id)
        } else {
            IdResolution::Missing
        });
    }
    let rows = connection
        .query(
            "SELECT m.id FROM memories AS m
             WHERE ($1::text IS NULL OR m.project_id = $1::text::uuid OR m.is_global IS TRUE)
               AND starts_with(m.id::text, $2) LIMIT 5",
            &[&resolved_project, &reference],
        )
        .await?;
    let candidates = rows
        .iter()
        .map(|row| row.try_get::<_, Uuid>(0))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(match candidates.as_slice() {
        [] => IdResolution::Missing,
        [id] => IdResolution::Found(*id),
        _ => IdResolution::Ambiguous(candidates),
    })
}

pub(crate) fn ambiguity_message(reference: &str, candidates: &[Uuid]) -> String {
    let candidates = candidates
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!("Memory reference '{reference}' is ambiguous; candidates: {candidates}")
}
