use std::{collections::BTreeMap, io, io::Write, path::Path};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::integrity::{artifact_integrity_errors, open_exclusive_binary, open_regular_binary};

pub const MANIFEST_FORMAT: &str = "gobby-hub-backup-manifest";
pub const MANIFEST_VERSION: u32 = 3;
pub const MANIFEST_NAME: &str = "manifest.json";
pub const DEFAULT_MAX_AGE: TimeDelta = TimeDelta::hours(24);
pub const STORE_KEYS: [&str; 5] = ["postgres", "qdrant", "falkordb", "volumes", "files"];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRecord {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceIdentity {
    pub pg_system_identifier: String,
    pub database_name: String,
    pub database_oid: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationState {
    pub verified: bool,
    #[serde(deserialize_with = "required_nullable_string")]
    pub method: Option<String>,
    #[serde(deserialize_with = "required_nullable_string")]
    pub timestamp: Option<String>,
}

fn required_nullable_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoreRecord {
    pub archive_verified: VerificationState,
    pub restore_verified: VerificationState,
    pub details: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HubBackupManifest {
    pub manifest_format: String,
    pub manifest_version: u32,
    pub created_at: String,
    pub gobby_version: String,
    pub source_identity: SourceIdentity,
    pub backup_starting_head: i64,
    pub row_count_probes: BTreeMap<String, i64>,
    pub artifacts: Vec<ArtifactRecord>,
    pub stores: BTreeMap<String, StoreRecord>,
    // Older v3 writers included this field. Current writers omit it.
    #[serde(default, skip_serializing)]
    pub epoch_id: Option<String>,
}

impl HubBackupManifest {
    pub fn validate(&self) -> io::Result<()> {
        if self.manifest_format != MANIFEST_FORMAT || self.manifest_version != MANIFEST_VERSION {
            return Err(invalid("unsupported hub backup manifest format or version"));
        }
        if self.stores.len() != STORE_KEYS.len()
            || !STORE_KEYS
                .into_iter()
                .all(|key| self.stores.contains_key(key))
        {
            return Err(invalid("manifest requires the five hub backup stores"));
        }
        if self.artifacts.is_empty()
            && self
                .stores
                .values()
                .any(|store| store.archive_verified.verified || store.restore_verified.verified)
        {
            return Err(invalid("verified stores require manifest artifacts"));
        }
        if self.artifacts.iter().any(|artifact| {
            artifact.sha256.len() != 64
                || !artifact
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err(invalid("manifest artifact has an invalid SHA-256 digest"));
        }
        Ok(())
    }
}

pub fn load_manifest(path: &Path) -> io::Result<HubBackupManifest> {
    let file = open_regular_binary(path)?;
    let manifest: HubBackupManifest = serde_json::from_reader(io::BufReader::new(file))?;
    manifest.validate()?;
    Ok(manifest)
}

pub fn write_manifest(manifest: &HubBackupManifest, path: &Path) -> io::Result<()> {
    manifest.validate()?;
    let mut payload = serde_json::to_vec_pretty(manifest)?;
    payload.push(b'\n');
    let mut file = open_exclusive_binary(path)?;
    file.write_all(&payload)?;
    file.sync_all()
}

#[derive(Debug, PartialEq, Eq)]
pub struct GateDecision {
    pub ok: bool,
    pub reasons: Vec<String>,
}

pub fn check_manifest_gate(
    manifest: &HubBackupManifest,
    backup_root: &Path,
    current_identity: &SourceIdentity,
    now: DateTime<Utc>,
    max_age: TimeDelta,
) -> GateDecision {
    let mut reasons = Vec::new();
    if let Err(error) = manifest.validate() {
        reasons.push(error.to_string());
        return GateDecision { ok: false, reasons };
    }
    reasons.extend(artifact_integrity_errors(backup_root, &manifest.artifacts));
    match DateTime::parse_from_rfc3339(&manifest.created_at) {
        Ok(created) if now.signed_duration_since(created) > max_age => {
            reasons.push("manifest exceeds maximum age".into());
        }
        Ok(created) if created.signed_duration_since(now) > TimeDelta::seconds(300) => {
            reasons.push("manifest creation timestamp is too far in the future".into());
        }
        Err(_) => reasons.push("manifest has an invalid creation timestamp".into()),
        Ok(_) => {}
    }
    let unverified: Vec<_> = manifest
        .stores
        .iter()
        .filter(|(_, store)| !store.restore_verified.verified)
        .map(|(name, _)| name.as_str())
        .collect();
    if !unverified.is_empty() {
        reasons.push(format!(
            "restore_verified not earned for stores: {}",
            unverified.join(", ")
        ));
    }
    if let Some(files) = manifest.stores.get("files")
        && (!files.archive_verified.verified || !files.restore_verified.verified)
    {
        reasons.push("files store is not archive_verified and restore_verified".into());
    }
    if manifest.source_identity != *current_identity {
        reasons.push("source identity fingerprint mismatch".into());
    }
    GateDecision {
        ok: reasons.is_empty(),
        reasons,
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
