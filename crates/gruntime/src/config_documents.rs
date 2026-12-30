//! YAML export and revision-checked replacement of daemon overrides.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, State};
use axum::http::{Response, StatusCode};
use gobby_core::admission::Admission;
use gobby_core::config::{
    ValuePolicy, decode_dynamic_segment, export_policy, is_secret_reference_key,
    structured_identity_field,
};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::active_reads::{self, MASKED_SECRET, mask_reference_fields, unflatten};
use crate::config::{ActiveState, json_response};
use crate::config_patch::committed_response;
use crate::config_write::{self, ConfigWrite, ConfigWriteError};
use crate::endpoint_evidence::{
    ProbeRequired, Surface, clear_stale, reject_unprobed, reject_unverified,
};
use crate::json::{Json, py_eq};
use crate::pystr::repr;
use crate::pyyaml::safe_dump;
use crate::secret_write;
use crate::secrets::SecretStore;
use crate::validation::candidate::{
    ConfigPatch, REFERENCE, SecretUpdate, StoredConfig, document_candidate, secret_name,
};
use crate::validation::{ValueError, carrier, validate_value};
use crate::yaml::{self, YamlError};
use crate::{OPERATOR_CALLERS, RuntimeState};

pub(crate) const TEMPLATE_PATH: &str = "/api/config/template";
pub(crate) const EXPORT_PATH: &str = "/api/config/export";
pub(crate) const IMPORT_PATH: &str = "/api/config/import";

const ENDPOINT_PREFIX: &str = "ai.generation.endpoints.";
const MAX_REVISION: i64 = (1 << 53) - 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentRequest {
    expected_revision: i64,
    content: String,
}

fn parse_request(bytes: &[u8]) -> Option<DocumentRequest> {
    let request: DocumentRequest = serde_json::from_slice(bytes).ok()?;
    (0..=MAX_REVISION)
        .contains(&request.expected_revision)
        .then_some(request)
}

#[derive(Debug, thiserror::Error)]
enum DocumentError {
    #[error("Configuration document was refused")]
    Invalid { message: String, path: Vec<String> },
    #[error("Generation endpoint changes require the activation route")]
    ProbeRequired(ProbeRequired),
    #[error(transparent)]
    Write(#[from] ConfigWriteError),
}

impl From<ProbeRequired> for DocumentError {
    fn from(refusal: ProbeRequired) -> Self {
        Self::ProbeRequired(refusal)
    }
}

impl From<TransactionError> for DocumentError {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

fn invalid(key: Option<&str>, message: impl Into<String>) -> DocumentError {
    let mut path = vec!["content".to_owned()];
    if let Some(key) = key {
        path.extend(key.split('.').map(str::to_owned));
    }
    DocumentError::Invalid {
        message: message.into(),
        path,
    }
}

pub(crate) async fn replace(
    State(state): State<Arc<RuntimeState>>,
    admission: Option<Extension<Admission>>,
    bytes: Bytes,
) -> Response<Body> {
    if !admission
        .and_then(|Extension(admission)| admission.class())
        .is_some_and(|class| OPERATOR_CALLERS.contains(&class))
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "route_not_permitted",
            "Configuration document replacement requires an admitted operator",
            Vec::new(),
        );
    }
    let Some(request) = parse_request(&bytes) else {
        return invalid_request();
    };
    if let Err(answer) =
        active_reads::read(&state, active_reads::runtime_not_ready, replace_failed).await
    {
        return *answer;
    }
    let flat = match load_document(&request.content) {
        Ok(flat) => flat,
        Err(error) => return document_failure(error),
    };
    let Ok(pool) = state.hub() else {
        return replace_failed();
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let _ = store.preload().await;
    let result = pool
        .transaction(None, async |tx| {
            let snapshot = config_write::locked_snapshot(tx, &store).await?;
            if snapshot.revision != request.expected_revision {
                return Err(ConfigWriteError::Conflict {
                    expected: request.expected_revision,
                    actual: snapshot.revision,
                }
                .into());
            }
            let patch = prepare(tx, &store, flat, &snapshot.stored).await?;
            let write = ConfigWrite {
                patch: &patch,
                expected_revision: request.expected_revision,
                source: "user",
                allow_internal: false,
                namespace: Some("daemon"),
            };
            Ok(config_write::commit_in(tx, &store, &write).await?)
        })
        .await;
    match result {
        Ok(committed) => {
            committed_response(&state, state.context.get(), committed, includes_daemon_key).await
        }
        Err(error) => document_failure(error),
    }
}

fn includes_daemon_key(key: &str) -> bool {
    carrier()
        .resolve(key)
        .is_ok_and(|(spec, _)| spec.feeds_daemon())
}

fn load_document(content: &str) -> Result<Vec<(String, Json)>, DocumentError> {
    let tree = yaml::load(content).map_err(|error| match error {
        YamlError::NonStringKey(key) => invalid(Some(&key), "Configuration keys must be strings"),
        error => invalid(None, error.to_string()),
    })?;
    let mut flat = Vec::new();
    match tree {
        Json::Null => {}
        Json::Object(entries) => flatten(entries, "", &mut flat)?,
        _ => return Err(invalid(None, "YAML document must be a mapping")),
    }
    Ok(flat)
}

fn flatten(
    entries: Vec<(String, Json)>,
    prefix: &str,
    flat: &mut Vec<(String, Json)>,
) -> Result<(), DocumentError> {
    for (segment, value) in entries {
        if dynamic_segment_follows(prefix) {
            decode_dynamic_segment(&segment).map_err(|error| invalid(None, format!(
                "Dynamic configuration segment {} under {} is not canonically encoded: {error}",
                repr(&segment),
                if prefix.is_empty() { "<root>".to_owned() } else { repr(prefix) },
            )))?;
        }
        let key = if prefix.is_empty() {
            segment
        } else {
            format!("{prefix}.{segment}")
        };
        match value {
            Json::Object(entries) if !entries.is_empty() && !registered_leaf(&key)? => {
                flatten(entries, &key, flat)?;
            }
            value => {
                if let Some((_, previous)) = flat.iter_mut().find(|(name, _)| name == &key) {
                    *previous = value;
                } else {
                    flat.push((key, value));
                }
            }
        }
    }
    Ok(())
}

fn registered_leaf(key: &str) -> Result<bool, DocumentError> {
    match carrier().resolve(key) {
        Ok(_) => Ok(true),
        Err(ValueError::UnknownKey(_)) => Ok(false),
        Err(error) => Err(invalid(None, error.to_string())),
    }
}

pub(crate) fn dynamic_segment_follows(prefix: &str) -> bool {
    carrier()
        .specs()
        .iter()
        .filter(|spec| spec.is_pattern())
        .any(|spec| {
            let mut pattern = spec.key().split('.');
            let prefix_matches = prefix.split('.').filter(|s| !s.is_empty()).all(|segment| {
                pattern.next().is_some_and(|part| {
                    part == segment
                        || (part.starts_with('{')
                            && part != "{field}"
                            && decode_dynamic_segment(segment).is_ok())
                })
            });
            prefix_matches
                && pattern
                    .next()
                    .is_some_and(|part| part.starts_with('{') && part != "{field}")
        })
}

fn document_policy(key: &str) -> Result<ValuePolicy, DocumentError> {
    let (spec, _) = carrier().resolve(key).map_err(|error| match error {
        ValueError::UnknownKey(_) => invalid(
            Some(key),
            format!("Unknown configuration key {}", repr(key)),
        ),
        _ => ConfigWriteError::Ambiguous {
            key: key.to_owned(),
        }
        .into(),
    })?;
    if !spec.feeds_daemon() || spec.visibility() == "restricted" {
        return Err(invalid(
            Some(key),
            format!("Configuration key {} is not daemon-owned", repr(key)),
        ));
    }
    if spec.activation() == "managed" {
        return Err(invalid(
            Some(key),
            format!(
                "Configuration key {} requires managed activation",
                repr(key)
            ),
        ));
    }
    export_policy(key)
        .ok_or_else(|| ConfigWriteError::Internal("Missing document export policy".into()).into())
}

async fn prepare(
    tx: &Transaction<'_>,
    store: &SecretStore,
    flat: Vec<(String, Json)>,
    stored: &StoredConfig,
) -> Result<ConfigPatch, DocumentError> {
    let mut patch = ConfigPatch {
        values: Vec::new(),
        unset: Default::default(),
        secrets: Vec::new(),
    };
    let mut candidate = Vec::with_capacity(flat.len());
    // Python's `wire_values`: each key as the request states it, secrets as references.
    let mut wire = Vec::with_capacity(flat.len());
    for (key, mut value) in flat {
        match document_policy(&key)? {
            ValuePolicy::Reference => {
                let resolved = prepare_secret(tx, store, &key, &value, stored, &mut patch).await?;
                let stated = match &value {
                    Json::Str(text) if text == MASKED_SECRET => {
                        stored.value(&key).cloned().unwrap_or(Json::Null)
                    }
                    Json::Str(text) if text.is_empty() => Json::Null,
                    other => other.clone(),
                };
                wire.push((key.clone(), stated));
                candidate.push((key, resolved));
                continue;
            }
            ValuePolicy::MaskItems(fields) => {
                restore_structured(&key, &mut value, stored.value(&key), &fields).map_err(
                    |error| match error {
                        ConfigWriteError::Invalid { message, .. } => invalid(Some(&key), message),
                        error => DocumentError::Write(error),
                    },
                )?;
            }
            ValuePolicy::Plain => {}
        }
        wire.push((key.clone(), value.clone()));
        candidate.push((key.clone(), value.clone()));
        patch.values.push((key, value));
    }
    guard_endpoints(&mut patch, &mut candidate, &wire, stored)?;
    document_candidate(&candidate).map_err(|error| {
        invalid(
            None,
            format!("Complete configuration candidate is invalid: {error}"),
        )
    })?;
    Ok(patch)
}

/// `ConfigDocumentService`'s evidence guards, in its order. `wire` is the document as
/// stated; a namespace replace resets omitted keys and null ones.
fn guard_endpoints(
    patch: &mut ConfigPatch,
    candidate: &mut Vec<(String, Json)>,
    wire: &[(String, Json)],
    stored: &StoredConfig,
) -> Result<(), ProbeRequired> {
    let changed: Vec<(String, Json)> = wire
        .iter()
        .filter(|(key, value)| !stored.value(key).is_some_and(|before| py_eq(before, value)))
        .cloned()
        .collect();
    let omitted: BTreeSet<String> = stored
        .overrides
        .iter()
        .filter(|(key, _)| !wire.iter().any(|(named, _)| named == key))
        .map(|(key, _)| key.clone())
        .collect();
    let paths: BTreeMap<String, Vec<String>> = changed
        .iter()
        .map(|(key, _)| key)
        .chain(&omitted)
        .map(|key| (key.clone(), key.split('.').map(str::to_owned).collect()))
        .collect();
    reject_unverified(&changed, &paths, stored, Surface::Document)?;
    let mut reset = omitted.clone();
    reset.extend(
        wire.iter()
            .filter(|(_, value)| matches!(value, Json::Null))
            .map(|(key, _)| key.clone()),
    );
    for key in clear_stale(&mut patch.values, stored, &reset, &patch.secrets) {
        match candidate.iter_mut().find(|(name, _)| *name == key) {
            Some((_, value)) => *value = Json::Null,
            None => candidate.push((key, Json::Null)),
        }
    }
    reject_unprobed(&changed, &omitted, &paths, stored, Surface::Document)
}

async fn prepare_secret(
    tx: &Transaction<'_>,
    store: &SecretStore,
    key: &str,
    value: &Json,
    stored: &StoredConfig,
    patch: &mut ConfigPatch,
) -> Result<Json, DocumentError> {
    let value = if matches!(value, Json::Str(text) if text == MASKED_SECRET) {
        stored.value(key).unwrap_or(&Json::Null)
    } else {
        value
    };
    let text = match value {
        Json::Null => return Ok(Json::Null),
        Json::Str(text) if text.is_empty() => return Ok(Json::Null),
        Json::Str(text) => text,
        _ => {
            return Err(invalid(
                Some(key),
                "Secret configuration value must be a string",
            ));
        }
    };
    let plaintext = if let Some(name) = text.strip_prefix(REFERENCE) {
        let plaintext = secret_write::get(tx, store, name)
            .await
            .map_err(ConfigWriteError::from)?
            .ok_or_else(|| invalid(Some(key), "Secret reference cannot be resolved"))?;
        patch.values.push((key.to_owned(), value.clone()));
        plaintext
    } else {
        patch.secrets.push((
            key.to_owned(),
            SecretUpdate {
                plaintext: text.clone(),
                name: None,
                category: "general".into(),
                description: None,
            },
        ));
        text.clone()
    };
    Ok(Json::Str(plaintext))
}

fn object_field<'a>(value: &'a Json, name: &str) -> Option<&'a Json> {
    let Json::Object(entries) = value else {
        return None;
    };
    entries
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

pub(crate) fn restore_structured(
    key: &str,
    value: &mut Json,
    previous: Option<&Json>,
    fields: &[String],
) -> Result<(), ConfigWriteError> {
    let invalid = |message| ConfigWriteError::Invalid {
        message,
        key: Some(key.to_owned()),
    };
    let Json::Array(items) = value else {
        return Err(invalid(format!("{key} must be a list")));
    };
    let previous = match previous {
        Some(Json::Array(items)) => items.as_slice(),
        _ => &[],
    };
    let identity_field = structured_identity_field(key)
        .ok_or_else(|| ConfigWriteError::Internal("Missing structured identity field".into()))?;
    let mut identities = BTreeSet::new();
    for (index, item) in items.iter_mut().enumerate() {
        if !matches!(item, Json::Object(_)) {
            continue;
        }
        let Some(Json::Str(identity)) = object_field(item, identity_field)
            .filter(|value| matches!(value, Json::Str(text) if !text.is_empty()))
        else {
            return Err(invalid(format!(
                "{key}[{index}].{identity_field} must be a non-empty string"
            )));
        };
        if !identities.insert(identity.clone()) {
            return Err(invalid(format!(
                "{key} incoming items have duplicate {identity_field} {}",
                repr(identity)
            )));
        }
        let existing = previous.iter().find(|item| {
            matches!(object_field(item, identity_field), Some(Json::Str(candidate)) if candidate == identity)
        });
        let Json::Object(entries) = item else {
            continue;
        };
        for (field, value) in entries
            .iter_mut()
            .filter(|(field, _)| fields.contains(field))
        {
            if matches!(value, Json::Str(text) if text == MASKED_SECRET) {
                *value = existing
                    .and_then(|item| object_field(item, field))
                    .filter(|value| is_reference(value))
                    .cloned()
                    .ok_or_else(|| {
                        invalid(format!(
                            "{key}[{index}].{field} is masked but no persisted secret reference exists; provide $secret:NAME"
                        ))
                    })?;
            }
            if !matches!(value, Json::Null)
                && !matches!(value, Json::Str(text) if text.is_empty())
                && !is_reference(value)
            {
                return Err(invalid(format!(
                    "{key}[{index}].{field} must use a $secret:NAME reference; plaintext values cannot be persisted"
                )));
            }
        }
    }
    Ok(())
}

fn is_reference(value: &Json) -> bool {
    matches!(value, Json::Str(text) if text.strip_prefix(REFERENCE).is_some_and(|name| !name.is_empty()))
}

pub(crate) async fn check_replacement(
    state: &RuntimeState,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if !matches!(status, StatusCode::OK | StatusCode::UNPROCESSABLE_ENTITY) {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("/".into());
    };
    let Some(request) = parse_request(request) else {
        return if status == StatusCode::UNPROCESSABLE_ENTITY
            && body == json!({"detail": "invalid config document request"})
        {
            ProxiedCheck::Verified
        } else {
            ProxiedCheck::Mismatch("/detail".into())
        };
    };
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let result: Result<ProxiedCheck, ConfigWriteError> = pool
        .read_snapshot(async |tx| {
            let snapshot = config_write::compare_snapshot(tx, &store).await?;
            let current = if status == StatusCode::OK {
                let Some(revision) = body["revision"].as_i64() else {
                    return Ok(ProxiedCheck::Mismatch("/revision".into()));
                };
                revision
            } else {
                request.expected_revision
            };
            if current != snapshot.revision {
                return Ok(ProxiedCheck::Skipped);
            }
            let flat = load_document(&request.content);
            if status == StatusCode::OK {
                let checked = match flat {
                    Ok(flat) => {
                        compare_written(
                            tx,
                            &body,
                            &flat,
                            &snapshot.stored,
                            request.expected_revision,
                            current,
                        )
                        .await?
                    }
                    Err(_) => ProxiedCheck::Mismatch("/changed_keys".into()),
                };
                return Ok(checked);
            }
            let checked = match flat {
                Ok(flat) => prepare(tx, &store, flat, &snapshot.stored)
                    .await
                    .map(|_| ()),
                Err(error) => Err(error),
            };
            let error = match checked {
                Err(error) => error,
                // Exhaustion depends on the writer finding an effective change.
                Ok(()) if current == MAX_REVISION => ConfigWriteError::Exhausted.into(),
                Ok(()) => return Ok(ProxiedCheck::Mismatch("/status".into())),
            };
            let exhaustion_unproven =
                matches!(error, DocumentError::Write(ConfigWriteError::Exhausted));
            let answer = document_failure(error);
            if answer.status() != status {
                return Ok(ProxiedCheck::Mismatch("/status".into()));
            }
            let answer = axum::body::to_bytes(answer.into_body(), 64 * 1024)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            Ok(
                match (answer.as_ref() == Some(&body), exhaustion_unproven) {
                    (false, _) => ProxiedCheck::Mismatch("/error".into()),
                    (true, true) => ProxiedCheck::Skipped,
                    (true, false) => ProxiedCheck::Verified,
                },
            )
        })
        .await;
    result.unwrap_or(ProxiedCheck::Skipped)
}

async fn compare_written(
    tx: &Transaction<'_>,
    body: &Value,
    flat: &[(String, Json)],
    stored: &StoredConfig,
    expected_revision: i64,
    revision: i64,
) -> Result<ProxiedCheck, ConfigWriteError> {
    let mismatch = || ProxiedCheck::Mismatch("/changed_keys".into());
    if body["committed"] != true {
        return Ok(ProxiedCheck::Mismatch("/committed".into()));
    }
    let Some(changed) = body["changed_keys"].as_array() else {
        return Ok(mismatch());
    };
    let Some(keys) = changed
        .iter()
        .map(Value::as_str)
        .collect::<Option<BTreeSet<_>>>()
    else {
        return Ok(mismatch());
    };
    if keys.len() != changed.len() || keys.iter().any(|key| !replaces_override(key)) {
        return Ok(mismatch());
    }
    if revision > MAX_REVISION || revision != expected_revision + i64::from(!keys.is_empty()) {
        return Ok(ProxiedCheck::Mismatch("/revision".into()));
    }
    for (key, named) in flat {
        let current = stored.value(key);
        let Ok(policy) = document_policy(key) else {
            return Ok(mismatch());
        };
        let matched = match policy {
            ValuePolicy::Reference => {
                let claimed_masked_write = keys.contains(key.as_str())
                    && matches!(named, Json::Str(text) if text == MASKED_SECRET);
                !claimed_masked_write && matches_written_secret(key, named, current, stored)
            }
            ValuePolicy::MaskItems(fields) => {
                let mut named = named.clone();
                restore_structured(key, &mut named, current, &fields).is_ok()
                    && matches_written_value(key, &named, current, &keys)?
            }
            ValuePolicy::Plain => matches_written_value(key, named, current, &keys)?,
        };
        if !matched {
            return Ok(mismatch());
        }
    }
    if stored
        .overrides
        .iter()
        .any(|(key, _)| replaces_override(key) && !flat.iter().any(|(named, _)| named == key))
    {
        return Ok(mismatch());
    }
    if !keys.is_empty() {
        // Existing rows prove which values were written at this revision. A replacement
        // deletion leaves no row, so its prior presence cannot be checked here.
        let rows = tx
            .query(
                "SELECT key FROM config_store WHERE revision = $1",
                &[&revision],
            )
            .await?;
        let mut written = rows
            .iter()
            .map(|row| row.try_get::<_, &str>(0))
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(TransactionError::from)?;
        written.retain(|key| replaces_override(key));
        if written.iter().any(|key| !keys.contains(key))
            || keys
                .iter()
                .any(|key| stored.value(key).is_some() && !written.contains(key))
        {
            return Ok(mismatch());
        }
        // Missing rows cannot prove a deletion. An endpoint write may also clear
        // stale probe evidence the document never names, which this check does not model.
        if written != keys || keys.iter().any(|key| key.starts_with(ENDPOINT_PREFIX)) {
            return Ok(ProxiedCheck::Skipped);
        }
    }
    Ok(ProxiedCheck::Verified)
}

fn replaces_override(key: &str) -> bool {
    carrier()
        .resolve(key)
        .is_ok_and(|(spec, _)| spec.feeds_daemon() && spec.activation() != "managed")
}

fn matches_written_value(
    key: &str,
    named: &Json,
    current: Option<&Json>,
    changed: &BTreeSet<&str>,
) -> Result<bool, ConfigWriteError> {
    let Ok(expected) = validate_value(key, named) else {
        return Ok(false);
    };
    let default;
    let current = match current {
        Some(value) => Some(value),
        None if changed.contains(key) => None,
        None => {
            default = config_write::default_value(key)?;
            default.as_ref()
        }
    };
    Ok(current
        .and_then(|value| validate_value(key, value).ok())
        .is_some_and(|actual| py_eq(&actual, &expected)))
}

fn matches_written_secret(
    key: &str,
    named: &Json,
    current: Option<&Json>,
    stored: &StoredConfig,
) -> bool {
    let binding = stored.bindings.get(key);
    match named {
        Json::Null => current.is_none(),
        Json::Str(text) if text.is_empty() => current.is_none(),
        Json::Str(text) if text == MASKED_SECRET => {
            current.is_none() || binding.is_some_and(|binding| binding.plaintext.is_some())
        }
        Json::Str(text) if text.starts_with(REFERENCE) => {
            binding.is_some_and(|binding| binding.reference == *text && binding.plaintext.is_some())
        }
        Json::Str(text) => binding.is_some_and(|binding| {
            binding.reference == format!("{REFERENCE}{}", secret_name(key))
                && binding.plaintext.as_deref() == Some(text.as_str())
        }),
        _ => false,
    }
}

fn invalid_request() -> Response<Body> {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": "invalid config document request"}),
    )
}

fn error_response(
    status: StatusCode,
    code: &str,
    message: &str,
    path: Vec<String>,
) -> Response<Body> {
    json_response(
        status,
        json!({"error": {
            "code": code, "message": message, "path": path,
            "retryable": matches!(status, StatusCode::CONFLICT | StatusCode::SERVICE_UNAVAILABLE),
        }}),
    )
}

fn replace_failed() -> Response<Body> {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persistence_indeterminate",
        "Configuration persistence outcome is indeterminate",
        Vec::new(),
    )
}

fn document_failure(error: DocumentError) -> Response<Body> {
    match error {
        DocumentError::Invalid { message, path } => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            &message,
            path,
        ),
        DocumentError::ProbeRequired(refusal) => {
            json_response(StatusCode::UNPROCESSABLE_ENTITY, refusal.body())
        }
        DocumentError::Write(ConfigWriteError::Conflict { expected, actual }) => json_response(
            StatusCode::CONFLICT,
            json!({"error": {
                "code": "revision_conflict", "message": "Configuration revision is stale",
                "path": ["expected_revision"], "retryable": true,
                "expected_revision": expected, "actual_revision": actual,
            }}),
        ),
        DocumentError::Write(ConfigWriteError::Exhausted) => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "revision_exhausted",
            "Configuration revision cannot be advanced",
            vec!["expected_revision".into()],
        ),
        DocumentError::Write(ConfigWriteError::Blocked(message)) => error_response(
            StatusCode::CONFLICT,
            "embedding_mutation_blocked",
            &message,
            vec!["content".into()],
        ),
        DocumentError::Write(ConfigWriteError::Invalid { message, key }) => {
            let path = key
                .as_deref()
                .map(|key| key.split('.').map(str::to_owned).collect())
                .unwrap_or_default();
            let message = if key.as_deref().is_some_and(is_secret_reference_key) {
                "Secret configuration value is invalid"
            } else {
                &message
            };
            error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_error",
                message,
                path,
            )
        }
        DocumentError::Write(_) => replace_failed(),
    }
}

pub(crate) async fn export(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    match read(&state).await {
        Ok(active) => match export_content(&active) {
            Some(content) => json_response(
                StatusCode::OK,
                json!({"revision": active.revision, "content": content}),
            ),
            None => export_failed(),
        },
        Err(answer) => *answer,
    }
}

pub(crate) async fn check_export(
    state: &RuntimeState,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if status != StatusCode::OK {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("/".into());
    };
    let Some(revision) = body["revision"].as_i64() else {
        return ProxiedCheck::Mismatch("/revision".into());
    };
    let Ok(active) = read(state).await else {
        return ProxiedCheck::Skipped;
    };
    if active.revision != revision {
        return ProxiedCheck::Skipped;
    }
    match export_content(&active) {
        Some(content) if Some(content.as_str()) == body["content"].as_str() => {
            ProxiedCheck::Verified
        }
        _ => ProxiedCheck::Mismatch("/content".into()),
    }
}

async fn read(state: &RuntimeState) -> Result<ActiveState, Box<Response<Body>>> {
    active_reads::read(state, active_reads::runtime_not_ready, export_failed).await
}

fn export_content(active: &ActiveState) -> Option<String> {
    let flat = active
        .document
        .desired_overrides
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), export_value(value, export_policy(key)?))))
        .collect();
    unflatten(flat).map(|tree| safe_dump(&tree))
}

fn export_value(value: &Value, policy: ValuePolicy) -> Json {
    let mut value = Json::from(value);
    match policy {
        ValuePolicy::Reference
            if !matches!(&value, Json::Null)
                && !matches!(&value, Json::Str(text) if text.is_empty()) =>
        {
            Json::Str(MASKED_SECRET.into())
        }
        ValuePolicy::MaskItems(fields) => {
            if let Json::Array(items) = &mut value {
                for item in items {
                    if let Json::Object(entries) = item {
                        mask_reference_fields(entries, &fields);
                    }
                }
            }
            value
        }
        _ => value,
    }
}

fn export_failed() -> Response<Body> {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({
            "error": {
                "code": "persistence_indeterminate",
                "message": "Configuration export failed",
                "path": [],
                "retryable": false,
            },
        }),
    )
}
