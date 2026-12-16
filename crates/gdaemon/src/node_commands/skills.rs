//! Private, capability-gated commands for local Skills effects on a selected node.

use std::{io, path::Path};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CONTRACT_VERSION, CommandTag, positive_u64};

literal_string!(SkillsLocalName, "skills.local");
literal_string!(SkillsCancelName, "skills.cancel");

/// The stamped Skills contract caps one remote operation at ten minutes.
pub const MAX_RUN_MS: u64 = 600_000;

/// The node WebSocket's default limit for a single frame. Both peers write
/// these JSON envelopes as one text frame, including JSON's byte expansion.
pub(crate) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn encoded_fits(frame: &impl Serialize) -> bool {
    struct Budget(usize);

    impl io::Write for Budget {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(data.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    serde_json::to_writer(Budget(MAX_FRAME_BYTES), frame).is_ok()
}

/// The node resolves this selector among its registered roots. It is never a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct CheckoutId(String);

impl CheckoutId {
    /// Compute the same selector from the hub's registered checkout row or the
    /// node's canonical root. The fixed-width UUID precedes the UTF-8 path.
    pub fn for_checkout(project_id: Uuid, canonical_checkout: &Path) -> Option<Self> {
        let mut hash = Sha256::new();
        hash.update(b"gobby.skills.checkout\0");
        hash.update(project_id.as_bytes());
        hash.update(canonical_checkout.to_str()?.as_bytes());
        Some(Self(format!("{:x}", hash.finalize())))
    }
}

impl TryFrom<String> for CheckoutId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err("invalid checkout selector")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsScope {
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub checkout_id: CheckoutId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SkillsOperation {
    ReadSnapshot {
        relative_root: String,
    },
    Scaffold {
        relative_base: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    WriteDocument {
        relative_path: String,
        document: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsLocalPayload {
    pub scope: SkillsScope,
    #[serde(deserialize_with = "positive_u64")]
    pub deadline_unix_ms: u64,
    #[serde(deserialize_with = "bounded_run_ms")]
    pub max_run_ms: u64,
    pub operation: SkillsOperation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsLocalCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "contract_version")]
    pub v: u64,
    pub request_id: Uuid,
    pub command: SkillsLocalName,
    pub payload: SkillsLocalPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsCancelPayload {
    pub scope: SkillsScope,
    pub original_request_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsCancelCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "contract_version")]
    pub v: u64,
    pub request_id: Uuid,
    pub command: SkillsCancelName,
    pub payload: SkillsCancelPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFile {
    pub relative_path: String,
    pub content: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum SkillsLocalResult {
    #[serde(rename = "skills.snapshot")]
    Snapshot { files: Vec<SnapshotFile> },
    #[serde(rename = "skills.scaffolded")]
    Scaffolded { relative_path: String },
    #[serde(rename = "skills.written")]
    Written,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum SkillsCancelResult {
    #[serde(rename = "skills.cancelled")]
    Cancelled,
}

fn contract_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let version = u64::deserialize(deserializer)?;
    if version == CONTRACT_VERSION {
        Ok(version)
    } else {
        Err(de::Error::custom("unsupported command contract version"))
    }
}

fn bounded_run_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = positive_u64(deserializer)?;
    if value <= MAX_RUN_MS {
        Ok(value)
    } else {
        Err(de::Error::custom(
            "skills max_run_ms exceeds the command budget",
        ))
    }
}
