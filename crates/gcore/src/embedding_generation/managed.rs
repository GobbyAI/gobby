use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    CapturedEmbeddingConfig, EmbeddingGenerationError, EmbeddingGenerationSnapshot,
    EmbeddingServingBinding, ProjectionSourceKind,
};
use crate::config::{
    CapturedConfig, CapturedConfigRow, EffectiveValue, classify_effective_values,
    embedding_keys::{AI_API_BASE, AI_DIM, AI_MODEL, AI_QUERY_PREFIX},
};

const CATALOG_KEY: &str = "ai.embeddings.catalog_key";
const JOURNAL_KEY: &str = "ai.embeddings.switch_run";
const COMPLETED_KEY: &str = "ai.embeddings.completed_switch";

pub(super) const LIFECYCLE_KEYS: &[&str] = &[JOURNAL_KEY, COMPLETED_KEY];

pub(super) const SNAPSHOT_KEYS: &[&str] = &[
    AI_MODEL,
    AI_DIM,
    CATALOG_KEY,
    AI_QUERY_PREFIX,
    AI_API_BASE,
    JOURNAL_KEY,
    COMPLETED_KEY,
];

// Shared JSON revision bound used by the config repository.
const MAX_CONFIG_REVISION: i64 = (1 << 53) - 1;

impl ProjectionSourceKind {
    pub(super) fn collection_key(self) -> &'static str {
        match self {
            Self::Memory => "memories",
            Self::Tool => "tool_embeddings",
        }
    }
}

impl EmbeddingGenerationSnapshot {
    pub(super) fn validate(&self) -> Result<(), EmbeddingGenerationError> {
        if !(0..=MAX_CONFIG_REVISION).contains(&self.revision)
            || self
                .rows
                .iter()
                .map(|row| row.revision)
                .chain(self.excluded_rows.iter().map(|row| row.revision))
                .any(|revision| !(0..=self.revision).contains(&revision))
        {
            return Err(EmbeddingGenerationError::InvalidSnapshot);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    run_id: String,
    committed_revision: i64,
    physical_names: BTreeMap<String, String>,
    #[serde(rename = "old_physical_names")]
    _old_physical_names: BTreeMap<String, String>,
    caught_up_watermark: i64,
    catalog_key: String,
    target_dim: u32,
    target_model: String,
    target_query_prefix: Value,
    target_api_base: Value,
}

impl Completion {
    fn read(
        snapshot: &EmbeddingGenerationSnapshot,
    ) -> Result<Option<Self>, EmbeddingGenerationError> {
        use EmbeddingGenerationError::InvalidCompletion;

        let Some(row) = snapshot.rows.iter().find(|row| row.key == COMPLETED_KEY) else {
            return Ok(None);
        };
        let proof = Self::deserialize(&row.value).map_err(|_| InvalidCompletion)?;
        if proof.committed_revision <= 0
            || proof.committed_revision > snapshot.revision
            || row.revision > proof.committed_revision
            || proof.run_id.is_empty()
            || proof.target_dim == 0
            || proof.target_model.is_empty()
            || proof.catalog_key.is_empty()
            || proof.caught_up_watermark < 0
            || !nullable_string(&proof.target_api_base)
            || !nullable_string(&proof.target_query_prefix)
        {
            return Err(InvalidCompletion);
        }

        let expected = [
            (AI_MODEL, json!(proof.target_model)),
            (AI_DIM, json!(proof.target_dim)),
            (CATALOG_KEY, json!(proof.catalog_key)),
            (AI_QUERY_PREFIX, proof.target_query_prefix.clone()),
            (AI_API_BASE, proof.target_api_base.clone()),
        ];
        let keys = expected.each_ref().map(|(key, _)| *key);
        let captured = CapturedConfig {
            revision: snapshot.revision,
            rows: snapshot
                .rows
                .iter()
                .filter(|row| keys.contains(&row.key.as_str()))
                .map(|row| CapturedConfigRow {
                    key: row.key.clone(),
                    value: row.value.to_string(),
                    is_secret: false,
                    revision: row.revision,
                })
                .chain(snapshot.excluded_rows.iter().cloned())
                .collect(),
        };
        let effective = classify_effective_values(&captured, snapshot.revision, &keys)
            .map_err(|_| InvalidCompletion)?;
        for (key, value) in expected {
            match effective.get(key) {
                Some(EffectiveValue::Override {
                    value: stored,
                    revision,
                }) if *revision <= proof.committed_revision && stored == &value => (),
                Some(EffectiveValue::Default(default)) if default == &value => (),
                _ => return Err(InvalidCompletion),
            }
        }
        Ok(Some(proof))
    }

    fn collection(&self, kind: ProjectionSourceKind) -> Option<&str> {
        self.physical_names
            .get(kind.collection_key())
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }
}

fn nullable_string(value: &Value) -> bool {
    value.is_null() || value.is_string()
}

fn normalized_base(base: &str) -> &str {
    base.trim().trim_end_matches('/')
}

/// Resolve write targets with the primary followed by any staged and completed names.
pub fn managed_projection_targets(
    snapshot: &EmbeddingGenerationSnapshot,
    kind: ProjectionSourceKind,
    primary: &str,
) -> Result<Vec<String>, EmbeddingGenerationError> {
    snapshot.validate()?;
    let completed = Completion::read(snapshot)?;
    let staged = physical_target(snapshot, JOURNAL_KEY, kind);
    let active = completed.as_ref().and_then(|proof| proof.collection(kind));
    Ok(ordered_targets(primary, [staged, active]))
}

pub(super) fn durable_projection_targets(
    snapshot: &EmbeddingGenerationSnapshot,
    kind: ProjectionSourceKind,
    primary: &str,
) -> Vec<String> {
    // Writer fan-out follows Python's lifecycle rows. Serving separately
    // verifies the completion against the structural settings.
    ordered_targets(
        primary,
        [
            physical_target(snapshot, JOURNAL_KEY, kind),
            physical_target(snapshot, COMPLETED_KEY, kind),
        ],
    )
}

fn physical_target<'a>(
    snapshot: &'a EmbeddingGenerationSnapshot,
    key: &str,
    kind: ProjectionSourceKind,
) -> Option<&'a str> {
    snapshot
        .rows
        .iter()
        .find(|row| row.key == key)
        .and_then(|row| row.value.get("physical_names"))
        .and_then(|names| names.get(kind.collection_key()))
        .and_then(Value::as_str)
}

fn ordered_targets(primary: &str, names: [Option<&str>; 2]) -> Vec<String> {
    let mut targets = vec![primary.to_owned()];
    for target in names.into_iter().flatten() {
        if !target.is_empty() && !targets.iter().any(|existing| existing == target) {
            targets.push(target.to_owned());
        }
    }
    targets
}

/// Bind the resolved embedding config to the serving generation of the same snapshot.
pub fn serving_binding(
    snapshot: &EmbeddingGenerationSnapshot,
    captured: CapturedEmbeddingConfig,
    legacy_watermark: i64,
) -> Result<EmbeddingServingBinding, EmbeddingGenerationError> {
    snapshot.validate()?;
    if captured.revision != snapshot.revision {
        return Err(EmbeddingGenerationError::InvalidSnapshot);
    }

    let Some(proof) = Completion::read(snapshot)? else {
        return Ok(EmbeddingServingBinding {
            config: captured.config,
            dim: captured.dim,
            physical_names: None,
            generation: format!("config-revision:{}", snapshot.revision),
            revision: snapshot.revision,
            caught_up_watermark: legacy_watermark,
        });
    };

    if captured.dim != proof.target_dim
        || captured.config.model != proof.target_model
        || captured.config.query_prefix.as_deref() != proof.target_query_prefix.as_str()
        || normalized_base(&captured.config.api_base)
            != normalized_base(proof.target_api_base.as_str().unwrap_or_default())
    {
        return Err(EmbeddingGenerationError::InvalidCompletion);
    }

    let physical_names = [ProjectionSourceKind::Memory, ProjectionSourceKind::Tool]
        .into_iter()
        .filter_map(|kind| proof.collection(kind).map(|name| (kind, name.to_owned())))
        .collect();
    Ok(EmbeddingServingBinding {
        config: captured.config,
        dim: proof.target_dim,
        physical_names: Some(physical_names),
        generation: proof.run_id,
        revision: proof.committed_revision,
        caught_up_watermark: proof.caught_up_watermark,
    })
}
