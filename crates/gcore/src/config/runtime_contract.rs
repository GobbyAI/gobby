//! Generated runtime configuration contract consumed by Rust clients.
//!
//! The asset is generated from `assets/config/runtime_config_registry.json`
//! and compiled in. The typed specs mirror the contract projection, including
//! the private fields (`daemonKey`, `identityField`, `removedKeys`) that never
//! reach the public schema.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

const CONTRACT_JSON: &str = include_str!("../../assets/config/runtime_config_contract.json");

/// Upper bound for a node release manifest prior to signature verification.
pub const NODE_RELEASE_MANIFEST_MAX_BYTES_KEY: &str =
    "gobby-daemon.node_release_manifest_max_bytes";
const SAFE_SEGMENT_BYTES: &[u8] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_~";
const JSON_SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

static CONTRACT: OnceLock<RuntimeConfigContract> = OnceLock::new();

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeConfigContract {
    exact_keys: Vec<ExactKeySpec>,
    patterns: Vec<PatternSpec>,
    codec: CodecContract,
    removed_keys: RemovedKeys,
}

#[derive(Debug, Deserialize)]
struct RemovedKeys {
    keys: Vec<String>,
    sections: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ExactKeySpec {
    key: String,
    #[serde(flatten)]
    meta: SpecMeta,
}

#[derive(Debug, Deserialize)]
struct PatternSpec {
    pattern: String,
    #[serde(flatten)]
    meta: SpecMeta,
}

/// One registry entry's metadata. Serializing it yields exactly the public
/// schema metadata: the private carrier fields are skipped.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpecMeta {
    #[serde(rename = "type")]
    value_type: Value,
    namespace: String,
    secrecy: Secrecy,
    visibility: Visibility,
    activation: Activation,
    machine_export: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    default: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    fields: BTreeMap<String, FieldSpec>,
    #[serde(skip_serializing)]
    daemon_key: bool,
    #[serde(default, skip_serializing)]
    identity_field: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct FieldSpec {
    #[serde(rename = "type")]
    value_type: Value,
    secrecy: Secrecy,
    identity: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    default: Option<Value>,
}

/// Secrecy classification mirrored from the Python registry contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Secrecy {
    None,
    Reference,
    Payload,
}

/// The exposure partition that owns a key (`registry.ConfigVisibility`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Visibility {
    Public,
    Machine,
    Restricted,
}

/// When a changed key takes effect (`registry.ActivationPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    Live,
    RestartRequired,
    Managed,
}

/// How one stored value is represented on an export or public read surface.
/// `None` from the policy functions means the key is skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValuePolicy {
    /// The stored value, unchanged.
    Plain,
    /// A secret reference: masked when set.
    Reference,
    /// A structured list whose items mask these reference fields when set.
    MaskItems(Vec<String>),
}

/// A present JSON value, including `null`, as opposed to an absent field.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
struct CodecContract {
    vectors: Vec<CodecVector>,
    invalid: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct CodecVector {
    pub decoded: String,
    pub encoded: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DynamicSegmentError {
    #[error("dynamic config segment must not be empty")]
    Empty,
    #[error("truncated percent escape in dynamic config segment")]
    TruncatedEscape,
    #[error("percent escapes must use uppercase hexadecimal digits")]
    InvalidEscape,
    #[error("dynamic config segment is not canonically encoded")]
    NonCanonical,
    #[error("dynamic config segment is not valid UTF-8")]
    InvalidUtf8,
}

pub fn is_registered_runtime_key(key: &str) -> bool {
    let contract = contract();
    contract.exact_keys.iter().any(|spec| spec.key == key)
        || contract.patterns.iter().any(|spec| spec.matches(key))
}

pub fn is_machine_config_key(key: &str) -> bool {
    let contract = contract();
    contract
        .exact_keys
        .iter()
        .any(|spec| spec.meta.machine_export && spec.key == key)
        || contract
            .patterns
            .iter()
            .any(|spec| spec.meta.machine_export && spec.matches(key))
}

/// Activation of a contract key; `None` for unknown and restricted keys,
/// which the contract does not carry.
pub fn activation_of(key: &str) -> Option<Activation> {
    resolve(key).map(|resolved| resolved.meta().activation)
}

/// `ConfigDocumentsService._dump`'s per-key decision: sourceless, restricted
/// and managed keys are skipped.
pub fn export_policy(key: &str) -> Option<ValuePolicy> {
    let resolved = resolve(key)?;
    let meta = resolved.meta();
    if !meta.daemon_key
        || meta.visibility == Visibility::Restricted
        || meta.activation == Activation::Managed
    {
        return None;
    }
    Some(resolved.value_policy(key))
}

/// `ConfigValuesService._public_projection`'s per-key decision: only public
/// keys are projected.
pub fn public_policy(key: &str) -> Option<ValuePolicy> {
    let resolved = resolve(key)?;
    (resolved.meta().visibility == Visibility::Public).then(|| resolved.value_policy(key))
}

/// How a registered key's stored value is represented, whatever its visibility.
pub(super) fn value_policy(key: &str) -> Option<ValuePolicy> {
    resolve(key).map(|resolved| resolved.value_policy(key))
}

/// The config model's declared default of an exact key. A pattern's `default` is the
/// whole map, so a single pattern entry has none.
pub fn exact_key_default(key: &str) -> Option<&'static Value> {
    match resolve(key)? {
        Resolved::Exact(spec) => spec.meta.default.as_ref(),
        Resolved::Pattern(_) => None,
    }
}

/// The registry-declared identity field of a structured secret-bearing list.
pub fn structured_identity_field(key: &str) -> Option<&'static str> {
    resolve(key)?.meta().identity_field.as_deref()
}

/// `registry.is_removed_config_store_key`: retired keys startup deletes.
pub fn is_removed_key(key: &str) -> bool {
    let removed = &contract().removed_keys;
    removed.keys.iter().any(|removed| removed == key)
        || removed.sections.iter().any(|section| {
            key.strip_prefix(section.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
}

/// `registry.json_schema(ConfigVisibility.PUBLIC)`: GET /api/config/schema.
pub fn public_config_schema() -> Value {
    let contract = contract();
    let exact = contract
        .exact_keys
        .iter()
        .map(|spec| (spec.key.as_str(), &spec.meta, None));
    let patterns = contract.patterns.iter().map(|spec| {
        (
            spec.pattern.as_str(),
            &spec.meta,
            Some(spec.pattern.as_str()),
        )
    });
    let properties: Map<String, Value> = exact
        .chain(patterns)
        .filter(|(_, meta, _)| meta.visibility == Visibility::Public)
        .map(|(name, meta, pattern)| (name.to_owned(), public_metadata(meta, pattern)))
        .collect();
    let mut schema = Map::new();
    schema.insert("$schema".into(), Value::from(JSON_SCHEMA_DIALECT));
    schema.insert("type".into(), Value::from("object"));
    schema.insert("additionalProperties".into(), Value::Bool(false));
    schema.insert("properties".into(), Value::Object(properties));
    Value::Object(schema)
}

fn public_metadata(meta: &SpecMeta, pattern: Option<&str>) -> Value {
    let mut metadata = match serde_json::to_value(meta) {
        Ok(Value::Object(metadata)) => metadata,
        // SpecMeta is a plain struct of JSON-representable fields.
        other => unreachable!("spec metadata serializes to an object: {other:?}"),
    };
    if let Some(pattern) = pattern {
        metadata.insert("pattern".into(), Value::from(pattern));
    }
    Value::Object(metadata)
}

/// A key resolved like `ConfigRegistry.resolve`: the exact key first, then the
/// one matching pattern (the registry refuses overlapping patterns).
enum Resolved {
    Exact(&'static ExactKeySpec),
    Pattern(&'static PatternSpec),
}

impl Resolved {
    fn meta(&self) -> &'static SpecMeta {
        match self {
            Self::Exact(spec) => &spec.meta,
            Self::Pattern(spec) => &spec.meta,
        }
    }

    /// `config_key_secrecy` first, then `config_structured_reference_fields`.
    fn value_policy(&self, key: &str) -> ValuePolicy {
        match self {
            Self::Pattern(spec) if spec.reference_secrecy_for(key) => ValuePolicy::Reference,
            Self::Pattern(_) => ValuePolicy::Plain,
            Self::Exact(spec) if spec.meta.secrecy == Secrecy::Reference => ValuePolicy::Reference,
            Self::Exact(spec) => {
                let fields: Vec<String> = spec
                    .meta
                    .fields
                    .iter()
                    .filter(|(_, field)| field.secrecy == Secrecy::Reference)
                    .map(|(name, _)| name.clone())
                    .collect();
                if spec.meta.value_type == "array" && !fields.is_empty() {
                    ValuePolicy::MaskItems(fields)
                } else {
                    ValuePolicy::Plain
                }
            }
        }
    }
}

fn resolve(key: &str) -> Option<Resolved> {
    let contract = contract();
    if let Some(spec) = contract.exact_keys.iter().find(|spec| spec.key == key) {
        return Some(Resolved::Exact(spec));
    }
    contract
        .patterns
        .iter()
        .find(|spec| spec.matches(key))
        .map(Resolved::Pattern)
}

/// True when `key` addresses a value the contract stores as a `secret-marker `
/// reference: an exact key with `reference` secrecy, or a pattern key whose
/// pattern (or matched `{field}` segment) carries `reference` secrecy. These
/// are the only keys daemon-mode sources may fall through to a datastore
/// primary for — the daemon itself never serves them.
pub fn is_secret_reference_key(key: &str) -> bool {
    let contract = contract();
    contract
        .exact_keys
        .iter()
        .any(|spec| spec.meta.secrecy == Secrecy::Reference && spec.key == key)
        || contract
            .patterns
            .iter()
            .any(|spec| spec.matches(key) && spec.reference_secrecy_for(key))
}

pub fn runtime_contract_codec_vectors() -> &'static [CodecVector] {
    &contract().codec.vectors
}

pub fn invalid_dynamic_segments() -> &'static [String] {
    &contract().codec.invalid
}

pub fn encode_dynamic_segment(value: &str) -> Result<String, DynamicSegmentError> {
    if value.is_empty() {
        return Err(DynamicSegmentError::Empty);
    }
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if SAFE_SEGMENT_BYTES.contains(byte) {
            encoded.push(char::from(*byte));
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte >> 4));
            encoded.push(hex_digit(byte & 0x0f));
        }
    }
    Ok(encoded)
}

pub fn decode_dynamic_segment(value: &str) -> Result<String, DynamicSegmentError> {
    if value.is_empty() {
        return Err(DynamicSegmentError::Empty);
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(DynamicSegmentError::TruncatedEscape);
                }
                let high = decode_hex(bytes[index + 1])?;
                let low = decode_hex(bytes[index + 2])?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte if SAFE_SEGMENT_BYTES.contains(&byte) => {
                decoded.push(byte);
                index += 1;
            }
            _ => return Err(DynamicSegmentError::NonCanonical),
        }
    }
    let decoded = String::from_utf8(decoded).map_err(|_| DynamicSegmentError::InvalidUtf8)?;
    if encode_dynamic_segment(&decoded)? != value {
        return Err(DynamicSegmentError::NonCanonical);
    }
    Ok(decoded)
}

impl PatternSpec {
    fn matches(&self, key: &str) -> bool {
        let pattern_segments = self.pattern.split('.');
        let key_segments = key.split('.');
        if pattern_segments.clone().count() != key_segments.clone().count() {
            return false;
        }
        pattern_segments
            .zip(key_segments)
            .all(|(expected, actual)| {
                let Some(placeholder) = expected
                    .strip_prefix('{')
                    .and_then(|value| value.strip_suffix('}'))
                else {
                    return expected == actual;
                };
                let Ok(decoded) = decode_dynamic_segment(actual) else {
                    return false;
                };
                placeholder != "field"
                    || self.meta.fields.is_empty()
                    || self.meta.fields.contains_key(&decoded)
            })
    }

    /// Reference secrecy for an already-matched key: the pattern's own
    /// secrecy, or the secrecy of the field spec addressed by the `{field}`
    /// segment when the pattern declares per-field specs.
    fn reference_secrecy_for(&self, key: &str) -> bool {
        if self.meta.secrecy == Secrecy::Reference {
            return true;
        }
        self.pattern
            .split('.')
            .zip(key.split('.'))
            .any(|(expected, actual)| {
                expected == "{field}"
                    && decode_dynamic_segment(actual).is_ok_and(|decoded| {
                        self.meta
                            .fields
                            .get(&decoded)
                            .is_some_and(|field| field.secrecy == Secrecy::Reference)
                    })
            })
    }
}

fn contract() -> &'static RuntimeConfigContract {
    CONTRACT.get_or_init(|| {
        // The asset is generated from the Python registry and byte-checked in CI.
        let mut contract: RuntimeConfigContract = serde_json::from_str(CONTRACT_JSON)
            .unwrap_or_else(|error| {
                panic!("invalid embedded runtime configuration contract: {error}")
            });
        // This key is consumed by the native node installer. The Python contract stays generated.
        contract.exact_keys.push(ExactKeySpec {
            key: NODE_RELEASE_MANIFEST_MAX_BYTES_KEY.to_owned(),
            meta: SpecMeta {
                value_type: Value::String("integer".to_owned()),
                namespace: "gobby-daemon".to_owned(),
                secrecy: Secrecy::None,
                visibility: Visibility::Public,
                activation: Activation::Live,
                machine_export: false,
                default: Some(Value::from(1024 * 1024)),
                description: Some("Maximum bytes accepted for a node release manifest".to_owned()),
                fields: BTreeMap::new(),
                daemon_key: true,
                identity_field: None,
            },
        });
        contract
    })
}

fn decode_hex(value: u8) -> Result<u8, DynamicSegmentError> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => Err(DynamicSegmentError::InvalidEscape),
    }
}

fn hex_digit(value: u8) -> char {
    char::from(if value < 10 {
        b'0' + value
    } else {
        b'A' + (value - 10)
    })
}
