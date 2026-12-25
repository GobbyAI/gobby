use std::time::Duration;

use gobby_core::{
    config::{
        ConfigSource, DaemonServedConfig, FalkorConfig, QdrantConfig, embedding_keys,
        resolve_ai_setting, resolve_embedding_config, resolve_falkordb_config,
        resolve_qdrant_config,
    },
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingServingBinding,
        ProjectionSourceKind, serving_binding,
    },
    family::ConfigEpoch,
    postgres_pool::Pool,
};
use serde_json::Value;

use crate::graph::GraphTuning;

pub(crate) struct VectorRead {
    pub qdrant: QdrantConfig,
    pub collection: String,
    pub embedding: Option<EmbeddingServingBinding>,
}

#[derive(Clone)]
pub(crate) struct GraphRead {
    pub config: FalkorConfig,
    pub name: String,
    pub min_score: f64,
    pub traversal_timeout: Duration,
    pub expand_clusters: bool,
    pub tuning: GraphTuning,
}

#[derive(Clone, Copy)]
pub(crate) struct CrossrefSettings {
    pub threshold: f64,
    pub max_links: usize,
}

pub(crate) struct SearchSettings {
    epoch: ConfigEpoch,
    source: DaemonServedConfig,
}

impl SearchSettings {
    pub fn from_epoch(epoch: ConfigEpoch) -> Self {
        let values = epoch
            .active_values
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| {
                (
                    key.clone(),
                    match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    },
                )
            })
            .collect();
        let source = DaemonServedConfig::new(epoch.revision, values);
        Self { epoch, source }
    }

    pub fn has_vector_store(&mut self) -> bool {
        self.qdrant().is_some()
    }

    pub fn qdrant(&mut self) -> Option<QdrantConfig> {
        resolve_qdrant_config(&mut self.source)
    }

    /// The link rules, or `None` when automatic cross-references are off.
    pub fn crossref(&self) -> Option<CrossrefSettings> {
        if !self.boolean("memory.auto_crossref", false) {
            return None;
        }
        let threshold = self.number("memory.crossref_threshold", 0.3);
        let max_links = self.integer("memory.crossref_max_links", 5) as usize;
        Some(CrossrefSettings {
            // Python reads a zero in either setting as unset and falls back to these values.
            threshold: if threshold == 0.0 { 0.7 } else { threshold },
            max_links: if max_links == 0 { 5 } else { max_links },
        })
    }

    pub async fn vector(&mut self, pool: &Pool) -> Option<VectorRead> {
        let qdrant = resolve_qdrant_config(&mut self.source)?;
        let primary = "memories";
        let snapshot = EmbeddingGenerationSnapshot::read(pool).await.ok()?;
        let mut config = resolve_embedding_config(&mut self.source);
        if let Some(config) = &mut config
            && let Some(prefix) = self
                .epoch
                .active_values
                .get(embedding_keys::AI_QUERY_PREFIX)
                .and_then(Value::as_str)
        {
            // Whitespace in the prefix is part of the embedding request and the serving proof.
            config.query_prefix = self.source.resolve_value(prefix).ok();
        }
        let managed = snapshot
            .rows
            .iter()
            .any(|row| row.key == "ai.embeddings.completed_switch");
        let embedding = if let Some(config) = config {
            let dim = resolve_ai_setting(&mut self.source, embedding_keys::AI_DIM)
                .and_then(|value| value.parse().ok())
                .unwrap_or(768);
            serving_binding(
                &snapshot,
                CapturedEmbeddingConfig {
                    config,
                    dim,
                    revision: self.epoch.revision,
                },
                0,
            )
            .ok()
        } else {
            None
        };
        let collection = match (&embedding, managed) {
            (Some(binding), _) => binding
                .collection(ProjectionSourceKind::Memory, primary)
                .ok()?
                .to_owned(),
            (None, true) => return None,
            (None, false) => primary.to_owned(),
        };
        Some(VectorRead {
            qdrant,
            collection,
            embedding,
        })
    }

    pub fn graph(&mut self) -> Option<GraphRead> {
        if !self.boolean("databases.falkordb.graph_search", true) {
            return None;
        }
        self.graph_store()
    }

    /// The graph that writes clean up, whether or not searches use it.
    pub fn graph_store(&mut self) -> Option<GraphRead> {
        let config = resolve_falkordb_config(&mut self.source)?;
        config.password.as_ref()?;
        let edge_half_life_days = if self.boolean("memory.graph_edge_decay", false) {
            self.number("memory.edge_half_life_days", 30.0)
        } else {
            0.0
        };
        Some(GraphRead {
            config,
            name: self.string("databases.falkordb.graph_name", "gobby_kg"),
            min_score: self.number("databases.falkordb.graph_min_score", 0.5),
            traversal_timeout: Duration::try_from_secs_f64(
                self.number("memory.graph_related_expansion_timeout_seconds", 10.0),
            )
            .unwrap_or(Duration::from_secs(10)),
            expand_clusters: self.boolean("memory.cluster_recall_expansion", false),
            tuning: GraphTuning {
                cluster_per_entity: self.integer("memory.cluster_expansion_per_entity", 3) as usize,
                edge_half_life_days,
                ..GraphTuning::default()
            },
        })
    }

    pub fn memory_half_life(&self) -> f64 {
        self.number("memory.temporal_decay_half_life_days", 30.0)
    }

    pub fn surface_debounce(&self) -> f64 {
        self.number("memory.access_debounce_seconds", 60.0)
    }

    /// Python's `index_reshow_after_injections`, default 5 (persistence.py:502-503).
    pub fn index_reshow_after_injections(&self) -> u64 {
        self.integer("memory.index_reshow_after_injections", 5)
    }

    pub fn rrf_k(&self, graph_active: bool) -> f64 {
        const DEFAULT_RRF_K: f64 = 60.0;
        if graph_active {
            self.number("databases.falkordb.rrf_k", DEFAULT_RRF_K)
        } else {
            DEFAULT_RRF_K
        }
    }

    fn string(&self, key: &str, default: &str) -> String {
        self.epoch
            .active_values
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_owned()
    }

    fn boolean(&self, key: &str, default: bool) -> bool {
        self.epoch
            .active_values
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    fn number(&self, key: &str, default: f64) -> f64 {
        self.epoch
            .active_values
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or(default)
    }

    fn integer(&self, key: &str, default: u64) -> u64 {
        self.epoch
            .active_values
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(default)
    }
}
