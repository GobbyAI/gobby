//! v2 grant bundle types, canonical JSON, and payload checksums.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{GrantError, hex_encode, sha256};

pub const GRANT_VERSION: i64 = 2;
pub const EXPECTED_API_CONTRACT: i64 = 1;

#[cfg(not(feature = "postgres"))]
const GOLDEN_BASELINE_CHECKSUM: &str =
    "e5b08e67d3f5df97cfac96b9b12aac1f4f936a9465220f27b95d6e067e207e3a";
#[cfg(not(feature = "postgres"))]
const GOLDEN_LATEST_CHECKSUM: &str =
    "b85d7f89dcaf6d2397376d922f4bbaeabe530aaed5d298e06b2206bad9f43355";
#[cfg(not(feature = "postgres"))]
const GOLDEN_ASSETS_ROOT_HASH: &str =
    "fdf604f846e293ae7e0e35b47e63b773aca3a2e95cfe70e08e5cdc61edbe4652";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerOperation {
    pub name: String,
    pub method: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum PostgresCapability {
    Direct {
        dsn: String,
        role_name: String,
        credential_generation: i64,
        valid_until: i64,
    },
    Brokered {
        operations: Vec<BrokerOperation>,
    },
    Unavailable {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum FalkorCapability {
    Direct {
        host: String,
        port: i64,
        password: String,
    },
    Brokered {
        operations: Vec<BrokerOperation>,
    },
    Unavailable {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum QdrantCapability {
    Direct { url: String, api_key: String },
    Brokered { operations: Vec<BrokerOperation> },
    Unavailable {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AiCapability {
    Daemon {},
    Unavailable {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantDeployment {
    pub token: String,
    pub fencing_epoch: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantSchemaIdentity {
    pub runner_protocol: i64,
    pub baseline_version: i64,
    pub baseline_checksum: String,
    pub latest_version: i64,
    pub latest_checksum: String,
    pub assets_root_hash: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Interactive,
    AgentRun,
    ToolChat,
    Maintenance,
}

impl PrincipalKind {
    pub fn is_managed(self) -> bool {
        matches!(self, Self::AgentRun | Self::ToolChat | Self::Maintenance)
    }

    /// Whether a tool-chat principal may run the gcode command these words name: reads only,
    /// and of `graph` only `view`.
    pub fn admits_tool_chat_gcode(words: &[&str]) -> bool {
        match words {
            ["graph", rest @ ..] => rest.first() == Some(&"view"),
            [command, ..] => TOOL_CHAT_GCODE_COMMANDS.contains(command),
            [] => false,
        }
    }
}

/// The gcode commands a tool-chat principal may run: reads only. `graph` is admitted only as
/// `graph view`.
pub const TOOL_CHAT_GCODE_COMMANDS: &[&str] = &[
    "search",
    "search-symbol",
    "search-text",
    "search-content",
    "grep",
    "outline",
    "symbol",
    "symbols",
    "symbol-at",
    "repo-outline",
    "tree",
    "kinds",
    "callers",
    "callees",
    "usages",
    "imports",
    "path",
    "blast-radius",
    "graph",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantPrincipal {
    pub kind: PrincipalKind,
    pub machine_id: String,
    pub project_id: String,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// Code-index overlay an interactive caller is bound to when it works inside a
    /// registered isolation worktree or clone; `None` for the main checkout and for
    /// managed kinds, whose overlay the daemon derives server-side from the run.
    #[serde(default)]
    pub code_overlay_project_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantCapabilities {
    pub postgres: PostgresCapability,
    pub falkordb: FalkorCapability,
    pub qdrant: QdrantCapability,
    pub embed: AiCapability,
    pub text_generate: AiCapability,
    pub tool_chat: AiCapability,
    pub audio_transcribe: AiCapability,
    pub broker_operations: Vec<BrokerOperation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBundle {
    pub version: i64,
    pub api_contract: i64,
    pub config_revision: i64,
    pub deployment: GrantDeployment,
    pub schema_identity: GrantSchemaIdentity,
    pub principal: GrantPrincipal,
    pub capabilities: GrantCapabilities,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub payload_checksum: String,
    #[serde(default)]
    pub signature: String,
}

impl GrantBundle {
    pub fn with_checksum(mut self) -> Self {
        self.payload_checksum = payload_checksum(&self);
        self
    }

    pub fn credential_generation(&self) -> Option<i64> {
        match &self.capabilities.postgres {
            PostgresCapability::Direct {
                credential_generation,
                ..
            } => Some(*credential_generation),
            _ => None,
        }
    }

    pub fn remaining_ttl(&self, now: i64) -> i64 {
        self.expires_at.saturating_sub(now)
    }

    pub fn total_ttl(&self) -> i64 {
        self.expires_at.saturating_sub(self.issued_at).max(1)
    }

    pub fn is_expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }

    pub fn past_half_ttl(&self, now: i64) -> bool {
        self.remaining_ttl(now) * 2 < self.total_ttl()
    }

    pub fn model_dump_canonical(&self) -> Result<Vec<u8>, GrantError> {
        let value =
            serde_json::to_value(self).map_err(|error| GrantError::Malformed(error.to_string()))?;
        let mut encoded = serde_json::to_string(&sort_value(value))
            .map_err(|error| GrantError::Malformed(error.to_string()))?;
        encoded.push('\n');
        Ok(encoded.into_bytes())
    }
}

pub fn expected_schema_identity() -> GrantSchemaIdentity {
    #[cfg(feature = "postgres")]
    {
        let identity = crate::schema::schema_identity();
        GrantSchemaIdentity {
            runner_protocol: i64::from(identity.runner_protocol_version),
            baseline_version: i64::from(identity.baseline.version),
            baseline_checksum: identity.baseline.checksum.to_string(),
            latest_version: i64::from(identity.latest_asset.version),
            latest_checksum: identity.latest_asset.checksum.to_string(),
            assets_root_hash: identity.root_hash,
        }
    }
    #[cfg(not(feature = "postgres"))]
    {
        GrantSchemaIdentity {
            runner_protocol: 1,
            baseline_version: 420,
            baseline_checksum: GOLDEN_BASELINE_CHECKSUM.to_string(),
            latest_version: 510,
            latest_checksum: GOLDEN_LATEST_CHECKSUM.to_string(),
            assets_root_hash: GOLDEN_ASSETS_ROOT_HASH.to_string(),
        }
    }
}

pub fn canonical_payload_bytes(grant: &GrantBundle) -> Result<Vec<u8>, GrantError> {
    let mut value =
        serde_json::to_value(grant).map_err(|error| GrantError::Malformed(error.to_string()))?;
    if let Value::Object(map) = &mut value {
        map.remove("payload_checksum");
        map.remove("signature");
    }
    serde_json::to_vec(&sort_value(value)).map_err(|error| GrantError::Malformed(error.to_string()))
}

pub fn payload_checksum(grant: &GrantBundle) -> String {
    match canonical_payload_bytes(grant) {
        Ok(bytes) => hex_encode(&sha256(&bytes)),
        Err(_) => String::new(),
    }
}

pub fn verify_payload_checksum(grant: &GrantBundle) -> Result<(), GrantError> {
    let expected = payload_checksum(grant);
    if expected.is_empty() || expected != grant.payload_checksum {
        return Err(GrantError::Malformed(
            "payload checksum mismatch".to_string(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct GrantProbe {
    #[serde(default)]
    #[allow(dead_code)]
    version: Option<i64>,
    #[serde(default)]
    api_contract: Option<i64>,
}

pub fn parse_grant_json(raw: &[u8]) -> Result<GrantBundle, GrantError> {
    let trimmed = raw.trim_ascii();
    let probe: GrantProbe = serde_json::from_slice(trimmed)
        .map_err(|error| GrantError::Malformed(error.to_string()))?;
    if probe.api_contract != Some(EXPECTED_API_CONTRACT) {
        return Err(GrantError::ApiContractMismatch {
            grant_contract: probe.api_contract,
            binary_contract: EXPECTED_API_CONTRACT,
            source: None,
        });
    }
    let mut payload: Value = serde_json::from_slice(trimmed)
        .map_err(|_| GrantError::Malformed("invalid grant envelope".to_owned()))?;
    if let Some(object) = payload.as_object_mut()
        && let Some(token) = object.remove("managed_api_token")
        && token.as_str().is_none_or(|token| token.trim().is_empty())
    {
        return Err(GrantError::Malformed(
            "invalid managed capability envelope".to_owned(),
        ));
    }
    let grant: GrantBundle = serde_json::from_value(payload).map_err(|error| {
        let message = error.to_string();
        if message.contains("unknown field") {
            GrantError::PayloadSkew { detail: message }
        } else {
            GrantError::Malformed(message)
        }
    })?;
    verify_payload_checksum(&grant)?;
    Ok(grant)
}

pub fn validate_for_construction(
    grant: &GrantBundle,
    expected_project: &str,
    expected_machine: &str,
    expected_deployment: Option<&str>,
    expected_overlay: Option<&str>,
    require_managed: bool,
) -> Result<(), GrantError> {
    if grant.version != GRANT_VERSION {
        return Err(GrantError::Malformed(format!(
            "unsupported grant version {}",
            grant.version
        )));
    }
    verify_payload_checksum(grant)?;
    if grant.api_contract != EXPECTED_API_CONTRACT {
        return Err(GrantError::ApiContractMismatch {
            grant_contract: Some(grant.api_contract),
            binary_contract: EXPECTED_API_CONTRACT,
            source: None,
        });
    }
    if grant.principal.project_id != expected_project {
        return Err(GrantError::Malformed(
            "grant project does not match local project".to_string(),
        ));
    }
    if grant.principal.machine_id != expected_machine {
        return Err(GrantError::Malformed(
            "grant machine does not match local machine".to_string(),
        ));
    }
    if let Some(expected) = expected_deployment
        && grant.deployment.token != expected
    {
        return Err(GrantError::DeploymentMismatch);
    }
    if require_managed && !grant.principal.kind.is_managed() {
        return Err(GrantError::Malformed(
            "managed grant must carry an agent_run or tool_chat principal".to_string(),
        ));
    }
    if !require_managed && grant.principal.kind != PrincipalKind::Interactive {
        return Err(GrantError::Malformed(
            "interactive cache requires an interactive principal".to_string(),
        ));
    }
    if !require_managed && grant.principal.code_overlay_project_id.as_deref() != expected_overlay {
        return Err(GrantError::Malformed(
            "grant code overlay does not match the local isolation workspace".to_string(),
        ));
    }
    let binary_identity = expected_schema_identity();
    if grant.schema_identity != binary_identity {
        return Err(GrantError::SchemaMismatch {
            grant_version: grant.schema_identity.latest_version,
            binary_version: binary_identity.latest_version,
        });
    }
    Ok(())
}

fn sort_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (key, child) in map {
                sorted.insert(key, sort_value(child));
            }
            let mut object = Map::new();
            for (key, child) in sorted {
                object.insert(key, child);
            }
            Value::Object(object)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_value).collect()),
        other => other,
    }
}
