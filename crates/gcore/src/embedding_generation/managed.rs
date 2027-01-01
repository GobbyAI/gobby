use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    CapturedEmbeddingConfig, CompletedSwitchRecord, EmbeddingGenerationError,
    EmbeddingGenerationSnapshot, EmbeddingServingBinding, ProjectionSourceKind,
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

    /// Read the receipt and verify it against the captured structural settings.
    pub fn verified_completion(
        &self,
    ) -> Result<Option<CompletedSwitchRecord>, EmbeddingGenerationError> {
        use EmbeddingGenerationError::InvalidCompletion;

        self.validate()?;
        let Some(row) = self.rows.iter().find(|row| row.key == COMPLETED_KEY) else {
            return Ok(None);
        };
        let proof =
            CompletedSwitchRecord::deserialize(&row.value).map_err(|_| InvalidCompletion)?;
        if row.revision > proof.committed_revision {
            return Err(InvalidCompletion);
        }
        self.validate_completion_values(&proof)?;
        Ok(Some(proof))
    }

    /// Check a receipt's structural values without requiring the receipt row itself.
    pub fn validate_completion_values(
        &self,
        proof: &CompletedSwitchRecord,
    ) -> Result<(), EmbeddingGenerationError> {
        use EmbeddingGenerationError::InvalidCompletion;

        if proof.committed_revision <= 0
            || proof.committed_revision > self.revision
            || proof.run_id.is_empty()
            || proof.target_dim == 0
            || proof.target_model.is_empty()
            || proof.catalog_key.is_empty()
            || proof.caught_up_watermark < 0
        {
            return Err(InvalidCompletion);
        }

        let expected = [
            (AI_MODEL, json!(proof.target_model)),
            (AI_DIM, json!(proof.target_dim)),
            (CATALOG_KEY, json!(proof.catalog_key)),
            (AI_QUERY_PREFIX, json!(proof.target_query_prefix)),
            (AI_API_BASE, json!(proof.target_api_base)),
        ];
        let keys = expected.each_ref().map(|(key, _)| *key);
        let effective = self.effective(&keys).map_err(|_| InvalidCompletion)?;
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
        Ok(())
    }

    /// Check that `binding` still serves the captured settings. Writes to other config
    /// keys raise the global revision and leave the binding current.
    pub fn verify_serving(
        &self,
        binding: &EmbeddingServingBinding,
    ) -> Result<(), EmbeddingGenerationError> {
        let current = match (self.verified_completion()?, &binding.physical_names) {
            (Some(proof), Some(_)) => {
                proof.run_id == binding.generation && proof.committed_revision == binding.revision
            }
            (None, None) => self.serves_legacy(binding)?,
            _ => false,
        };
        if current {
            Ok(())
        } else {
            Err(EmbeddingGenerationError::StaleRetarget)
        }
    }

    fn serves_legacy(
        &self,
        binding: &EmbeddingServingBinding,
    ) -> Result<bool, EmbeddingGenerationError> {
        let keys = [AI_MODEL, AI_DIM, AI_QUERY_PREFIX, AI_API_BASE];
        let effective = self.effective(&keys)?;
        let [Some(model), Some(dim), Some(prefix), Some(base)] =
            keys.map(|key| match effective.get(key) {
                Some(EffectiveValue::Override { value, .. } | EffectiveValue::Default(value)) => {
                    Some(value)
                }
                _ => None,
            })
        else {
            return Err(EmbeddingGenerationError::InvalidSnapshot);
        };
        let config = &binding.config;
        Ok(model.as_str().map(str::trim) == Some(config.model.as_str())
            && *dim == json!(binding.dim)
            && prefix.as_str() == config.query_prefix.as_deref()
            && base.as_str().map(normalized_base) == Some(normalized_base(&config.api_base)))
    }

    fn effective(
        &self,
        keys: &[&str],
    ) -> Result<BTreeMap<String, EffectiveValue>, EmbeddingGenerationError> {
        let captured = CapturedConfig {
            revision: self.revision,
            rows: self
                .rows
                .iter()
                .filter(|row| keys.contains(&row.key.as_str()))
                .map(|row| CapturedConfigRow {
                    key: row.key.clone(),
                    value: row.value.to_string(),
                    is_secret: false,
                    revision: row.revision,
                })
                .chain(self.excluded_rows.iter().cloned())
                .collect(),
        };
        classify_effective_values(&captured, self.revision, keys)
            .map_err(|_| EmbeddingGenerationError::InvalidSnapshot)
    }
}

impl CompletedSwitchRecord {
    fn collection(&self, kind: ProjectionSourceKind) -> Option<&str> {
        self.physical_names
            .get(kind.collection_key())
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }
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
    let completed = snapshot.verified_completion()?;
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

    let Some(proof) = snapshot.verified_completion()? else {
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
        || captured.config.query_prefix != proof.target_query_prefix
        || normalized_base(&captured.config.api_base)
            != normalized_base(proof.target_api_base.as_deref().unwrap_or_default())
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
