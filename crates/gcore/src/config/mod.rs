//! Shared configuration-resolution boundary.
//!
//! This module is the public home for lightweight configuration contracts that
//! are shared across Gobby Rust crates. Concrete service resolution is added in
//! focused follow-up modules so this baseline crate remains small.

pub mod context_delivery;
mod daemon_source;
mod effective_value;
pub mod hook_inbox;
pub mod landing_worktree_limits;
mod machine_config;
pub mod mcp_discovery;
pub mod plan_file_limit;
pub mod regex_cap;
mod resolve;
mod runtime_contract;
mod types;

/// FalkorDB graph name owned by the gcode code graph projection.
pub const CODE_GRAPH_NAME: &str = "gobby_code";

pub use daemon_source::{DaemonOrPrimary, DaemonServedConfig};
pub use effective_value::{
    CapturedConfig, CapturedConfigRow, EffectiveValue, EffectiveValueError,
    classify_effective_values,
};
pub use machine_config::{MachineConfig, RUNTIME_CONFIG_PATH, fetch_machine_config};
pub use resolve::{
    ConfigSource, EnvOnlySource, INDEXING_EXTRA_EXCLUDES_KEY, INDEXING_RESPECT_GITIGNORE_KEY,
    LayeredConfigSource, contains_secret_marker, decode_config_value, reject_secret_marker,
    resolve_ai_setting, resolve_ai_tuning, resolve_capability_binding, resolve_capability_routing,
    resolve_embedding_config, resolve_embedding_config_from_binding,
    resolve_embedding_config_resolution, resolve_env_pattern, resolve_falkordb_config,
    resolve_indexing_config, resolve_indexing_config_from_source, resolve_qdrant_config,
    secret_marker_prefix,
};
pub use runtime_contract::{
    Activation, CodecVector, DynamicSegmentError, NODE_RELEASE_MANIFEST_MAX_BYTES_KEY, ValuePolicy,
    activation_of, decode_dynamic_segment, encode_dynamic_segment, exact_key_default,
    export_policy, invalid_dynamic_segments, is_machine_config_key, is_registered_runtime_key,
    is_removed_key, is_secret_reference_key, public_config_schema, public_policy,
    runtime_contract_codec_vectors, structured_identity_field,
};
pub use types::{
    AiCapability, AiRouting, AiTuning, CapabilityBinding, EmbeddingConfig,
    EmbeddingConfigResolution, FalkorConfig, FeatureCandidate, IndexingConfig,
    ParseAiCapabilityError, ParseAiRoutingError, QdrantConfig, ai_keys, embedding_keys,
};

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests;
