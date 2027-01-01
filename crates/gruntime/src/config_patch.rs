//! Public configuration values share one revision-guarded write for admitted callers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, FromRequest, Request as HttpRequest, State};
use axum::http::{Response, StatusCode, header::CONTENT_TYPE};
use axum::response::IntoResponse;
use gobby_core::admission::{Admission, Caller, json_media_type};
use gobby_core::config::{
    ValuePolicy, decode_dynamic_segment, is_secret_reference_key, public_policy,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::family::{ConfigEpoch, ConfigEpochPublisher, FamilyContext};
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{sleep, timeout};

use crate::active_reads::{self, MASKED_SECRET};
use crate::config::{active_state, json_response};
use crate::config_documents::{dynamic_segment_follows, restore_structured};
use crate::config_write::{self, Committed, ConfigWrite, ConfigWriteError, MAX_REVISION};
use crate::endpoint_evidence::{
    PREFIX, ProbeRequired, Surface, clear_stale, reject_unprobed, reject_unverified,
};
use crate::json::Json;
use crate::secrets::SecretStore;
use crate::validation::candidate::{ConfigPatch, REFERENCE, SecretUpdate, StoredConfig};
use crate::validation::{ValueError, carrier};
use crate::{NativeConfigPatch, RuntimeFamily, RuntimeState};

/// The decision produced by the daemon for this admitted request alone.
#[derive(Clone)]
pub enum ConfigPatchDecision {
    Allow,
    Deny(Option<String>),
    Unavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    expected_revision: i64,
    #[serde(default)]
    values: Map<String, Value>,
    #[serde(default)]
    unset: BTreeSet<String>,
}

pub(crate) async fn patch(
    State(state): State<Arc<RuntimeState>>,
    Extension(_): Extension<NativeConfigPatch>,
    Extension(admission): Extension<Admission>,
    decision: Option<Extension<ConfigPatchDecision>>,
    request: HttpRequest,
) -> Response<Body> {
    if !request
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|value| json_media_type(value.as_bytes()))
    {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected a JSON body").into_response();
    }
    let body = match Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let request: Request = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) if error.is_data() => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid config patch body",
            )
                .into_response();
        }
        Err(_) => return (StatusCode::BAD_REQUEST, "Malformed JSON body").into_response(),
    };

    let authority = match admission {
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass,
        ) => Some(ConfigPatchAuthority::Operator),
        Admission::Admitted(Caller::Agent(_)) => Some(ConfigPatchAuthority::Decided(
            decision.map_or(ConfigPatchDecision::Unavailable, |Extension(decision)| {
                decision
            }),
        )),
        _ => None,
    };
    match authorize(authority) {
        Ok(source) => {
            let publisher = state.context.get().map(FamilyContext::config_publisher);
            apply(&state, publisher, source, request, &body).await
        }
        Err(refusal) => *refusal,
    }
}

/// Who a public configuration patch is made for.
pub enum ConfigPatchAuthority {
    /// An operator credential; the write is the user's.
    Operator,
    /// Any other verified caller, with the installed policy's decision for this call.
    Decided(ConfigPatchDecision),
}

/// The write's source for `authority`, or the refusal it answers.
fn authorize(authority: Option<ConfigPatchAuthority>) -> Result<&'static str, Box<Response<Body>>> {
    let refusal = match authority {
        Some(ConfigPatchAuthority::Operator) => return Ok("user"),
        Some(ConfigPatchAuthority::Decided(ConfigPatchDecision::Allow)) => return Ok("agent"),
        Some(ConfigPatchAuthority::Decided(ConfigPatchDecision::Deny(reason))) => failure(
            DomainErrorClass::Forbidden,
            "config_patch_forbidden",
            reason
                .as_deref()
                .unwrap_or("Installed policy does not permit this configuration patch"),
        ),
        Some(ConfigPatchAuthority::Decided(ConfigPatchDecision::Unavailable)) => {
            policy_unavailable()
        }
        None => failure(
            DomainErrorClass::Forbidden,
            "route_not_permitted",
            "Configuration patch requires an admitted caller",
        ),
    };
    Err(Box::new(refusal))
}

/// The public patch for a caller outside the HTTP route: the route's validation, guards,
/// writer and bodies, answered as the body's JSON.
pub struct ConfigPatcher {
    state: Arc<RuntimeState>,
    publisher: Arc<ConfigEpochPublisher>,
}

impl ConfigPatcher {
    /// A patcher over `pool` that publishes through `context`'s configuration publisher. It
    /// keeps only that publisher, since the context's extensions may own the patcher.
    pub fn new(pool: Arc<Pool>, context: &FamilyContext) -> Self {
        Self {
            state: RuntimeFamily::new(pool, context.home().to_owned()).state,
            publisher: context.config_publisher(),
        }
    }

    /// The masked public values the HTTP route answers, or its error's message.
    pub async fn values(&self) -> Result<Value, String> {
        let response = active_reads::values(State(Arc::clone(&self.state))).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default();
        if status == StatusCode::OK {
            return Ok(body);
        }
        let message = [&body["error"]["message"], &body["message"], &body["detail"]]
            .into_iter()
            .find_map(Value::as_str);
        Err(message.unwrap_or("Internal server error").to_owned())
    }

    /// The tool input schema of the patch's fields, as Python publishes it.
    pub fn input_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "expected_revision": {"anyOf": [{"type": "integer", "minimum": 0, "maximum": MAX_REVISION}]},
                "values": {"type": "object", "default": {}},
                "unset": {"type": "array", "items": {"type": "string"}, "default": []},
            },
            "required": ["expected_revision"],
            "additionalProperties": false,
        })
    }

    /// Patches with `arguments`, the HTTP body's fields, for `authority`.
    pub async fn patch(&self, authority: ConfigPatchAuthority, arguments: &Value) -> Value {
        let response = match authorize(Some(authority)) {
            Err(refusal) => *refusal,
            Ok(source) => {
                let body = arguments.to_string().into_bytes();
                match serde_json::from_slice::<Request>(&body) {
                    Ok(request) => {
                        let publisher = Some(Arc::clone(&self.publisher));
                        apply(&self.state, publisher, source, request, &body).await
                    }
                    Err(_) => failure(
                        DomainErrorClass::Validation,
                        "validation_error",
                        "Invalid config patch body",
                    ),
                }
            }
        };
        let bytes = to_bytes(response.into_body(), usize::MAX).await.ok();
        bytes
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| {
                json!({"error": {"code": "persistence_indeterminate", "message": "Configuration persistence outcome is indeterminate", "path": [], "retryable": false}})
            })
    }
}

/// The patch after its caller's authority is settled, from the request and its raw body,
/// published through `publisher` once committed.
async fn apply(
    state: &RuntimeState,
    publisher: Option<Arc<ConfigEpochPublisher>>,
    source: &'static str,
    request: Request,
    body: &[u8],
) -> Response<Body> {
    let mut values = FlatValues::new();
    let entries = ordered_values(body).unwrap_or_else(|| {
        request
            .values
            .into_iter()
            .map(|(key, value)| (key, Json::from(&value)))
            .collect()
    });
    if flatten_values(&mut values, &mut HashMap::new(), &mut Vec::new(), entries).is_err() {
        return failure(
            DomainErrorClass::Validation,
            "validation_error",
            "Unknown or ambiguous configuration key",
        );
    }
    let (ordered, mut paths) = values
        .into_iter()
        .map(|(key, (value, path))| ((key.clone(), value), (key, path)))
        .unzip::<_, _, Vec<_>, BTreeMap<_, _>>();
    let mut value_keys: Vec<_> = ordered.iter().map(|(key, _)| key).collect();
    value_keys.sort_unstable();
    let keys = || value_keys.iter().copied().chain(&request.unset);
    for key in &request.unset {
        paths
            .entry(key.clone())
            .or_insert_with(|| key.split('.').map(str::to_owned).collect());
    }
    if source != "user"
        && let Some(key) = keys().find(|key| {
            key.ends_with(".api_base")
                || matches!(
                    key.as_str(),
                    "voice.tts_crane_url" | "communications.webhook_base_url"
                )
                || (key.starts_with("skills.hubs.") && key.ends_with(".base_url"))
        })
    {
        return failure(
            DomainErrorClass::Forbidden,
            "config_patch_forbidden",
            &format!("Only an operator may modify configuration key {key}"),
        );
    }
    for key in keys() {
        match public_policy(key) {
            Some(ValuePolicy::Plain)
                if carrier()
                    .resolve(key)
                    .is_ok_and(|(spec, _)| spec.activation() == "managed") =>
            {
                return json_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"error": {
                        "code": "managed_activation_required",
                        "message": "Configuration key requires managed activation",
                        "path": invalid_path(&paths, Some(key)),
                        "retryable": false,
                        "action": "/api/embeddings/switch/start",
                    }}),
                );
            }
            Some(ValuePolicy::Reference | ValuePolicy::MaskItems(_)) if source != "user" => {
                return failure(
                    DomainErrorClass::Forbidden,
                    "secret_key_requires_secrets_route",
                    "Secret-classified keys require a secret-specific route",
                );
            }
            Some(_) => {}
            None if carrier().resolve(key).is_ok() => {
                return failure(
                    DomainErrorClass::Forbidden,
                    "config_key_forbidden",
                    "Configuration key is outside the public patch surface",
                );
            }
            None => {
                return failure(
                    DomainErrorClass::Validation,
                    "validation_error",
                    "Unknown configuration key",
                );
            }
        }
    }

    let mut values = Vec::new();
    let mut secrets = Vec::new();
    let mut endpoint_values = Vec::new();
    for (key, value) in ordered {
        if !is_secret_reference_key(&key) {
            if key.starts_with(PREFIX) {
                endpoint_values.push((key.clone(), value.clone()));
            }
            values.push((key, value));
            continue;
        }
        if key.starts_with(PREFIX) {
            // Probe admission needs the key's presence, never the submitted secret.
            endpoint_values.push((key.clone(), Json::Null));
        }
        let message = match value {
            Json::Str(value) if value == MASKED_SECRET => continue,
            Json::Str(value) if !value.starts_with(REFERENCE) => {
                secrets.push((
                    key,
                    SecretUpdate {
                        plaintext: value,
                        name: None,
                        category: "general".into(),
                        description: None,
                    },
                ));
                continue;
            }
            Json::Str(_) => "Secret references are not accepted as plaintext values",
            _ => "Secret configuration value must be a string",
        };
        return json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            value_error_body(message, invalid_path(&paths, Some(&key))),
        );
    }
    // The evidence guards retain request order. The writer keeps its sorted order.
    values.sort_by(|(left, _), (right, _)| left.cmp(right));
    let patch = ConfigPatch {
        values,
        unset: request.unset,
        secrets,
    };

    let Ok(pool) = state.hub() else {
        return failure(
            DomainErrorClass::Unavailable,
            "hub_unavailable",
            "Configuration storage is unavailable",
        );
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let write = ConfigWrite {
        patch: &patch,
        expected_revision: request.expected_revision,
        source,
        allow_internal: false,
        namespace: None,
    };
    let touches_endpoints =
        !endpoint_values.is_empty() || patch.unset.iter().any(|key| key.starts_with(PREFIX));
    let has_structured = patch
        .values
        .iter()
        .any(|(key, _)| matches!(public_policy(key), Some(ValuePolicy::MaskItems(_))));
    let result = if touches_endpoints || has_structured {
        // Loaded now to keep a slow key derivation out of the locks.
        let _ = store.preload().await;
        pool.transaction(None, async |tx| {
            let snapshot = config_write::locked_snapshot(tx, &store).await?;
            let mut patch = patch.clone();
            // Python checks the revision before the evidence guards; a stale one is
            // left to the writer's conflict.
            if snapshot.revision == request.expected_revision {
                for (key, value) in &mut patch.values {
                    if let Some(ValuePolicy::MaskItems(fields)) = public_policy(key) {
                        restore_structured(key, value, snapshot.stored.value(key), &fields)
                            .map_err(PatchError::Write)?;
                    }
                }
                if touches_endpoints {
                    guard_endpoints(&mut patch, &endpoint_values, &paths, &snapshot.stored)?;
                }
            }
            let write = ConfigWrite {
                patch: &patch,
                ..write
            };
            Ok(config_write::commit_in(tx, &store, &write).await?)
        })
        .await
    } else {
        config_write::commit(pool, &store, &write)
            .await
            .map_err(PatchError::Write)
    };
    match result {
        Ok(committed) => {
            let body = published_body(state, publisher, committed, |key| {
                public_policy(key).is_some()
            })
            .await;
            json_response(StatusCode::OK, body)
        }
        Err(PatchError::Probe(refusal)) => {
            json_response(StatusCode::UNPROCESSABLE_ENTITY, refusal.body())
        }
        Err(PatchError::Write(ConfigWriteError::Invalid { message, key })) => {
            invalid_value(&paths, &message, key.as_deref())
        }
        Err(PatchError::Write(error)) => write_failure(error),
    }
}

/// `ConfigValuesService.patch_flat`'s evidence guards, in its order.
fn guard_endpoints(
    patch: &mut ConfigPatch,
    ordered: &[(String, Json)],
    paths: &BTreeMap<String, Vec<String>>,
    stored: &StoredConfig,
) -> Result<(), ProbeRequired> {
    reject_unprobed(ordered, &patch.unset, paths, stored, Surface::Values)?;
    reject_unverified(ordered, paths, stored, Surface::Values)?;
    clear_stale(&mut patch.values, stored, &patch.unset, &patch.secrets);
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum PatchError {
    #[error("Generation endpoint changes require the activation route")]
    Probe(ProbeRequired),
    #[error(transparent)]
    Write(#[from] ConfigWriteError),
}

impl From<ProbeRequired> for PatchError {
    fn from(refusal: ProbeRequired) -> Self {
        Self::Probe(refusal)
    }
}

impl From<TransactionError> for PatchError {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

/// Flattened keys in the order Python's walk inserts them: a repeated key keeps its
/// first position and its last value and path.
type FlatValues = Vec<(String, (Json, Vec<String>))>;

enum FlattenError {
    Unknown(Vec<String>),
    Ambiguous,
}

fn flatten_values(
    flat: &mut FlatValues,
    positions: &mut HashMap<String, usize>,
    path: &mut Vec<String>,
    values: Vec<(String, Json)>,
) -> Result<(), FlattenError> {
    for (segment, value) in values {
        path.push(segment);
        let key = path.join(".");
        match (carrier().resolve(&key), value) {
            (Ok(_), value) => match positions.get(&key) {
                Some(&position) => flat[position].1 = (value, path.clone()),
                None => {
                    positions.insert(key.clone(), flat.len());
                    flat.push((key, (value, path.clone())));
                }
            },
            (Err(ValueError::UnknownKey(_)), Json::Object(children)) => {
                flatten_values(flat, positions, path, children)?;
            }
            (Err(ValueError::UnknownKey(_)), _) => {
                return Err(FlattenError::Unknown(path.clone()));
            }
            (Err(_), _) => return Err(FlattenError::Ambiguous),
        }
        path.pop();
    }
    Ok(())
}

/// The body's `values` entries in request order, as Python's `json.loads` keeps them.
fn ordered_values(body: &[u8]) -> Option<Vec<(String, Json)>> {
    let Ok(Json::Object(fields)) = crate::json::parse(body) else {
        return None;
    };
    Some(
        fields
            .into_iter()
            .find_map(|(name, value)| match value {
                Json::Object(entries) if name == "values" => Some(entries),
                _ => None,
            })
            .unwrap_or_default(),
    )
}

pub(crate) async fn check_proxied(
    state: &RuntimeState,
    request_bytes: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if !matches!(status, StatusCode::OK | StatusCode::UNPROCESSABLE_ENTITY) {
        return ProxiedCheck::Skipped;
    }
    let Ok(request) = serde_json::from_slice::<Request>(request_bytes) else {
        // FastAPI owns the request-model error response, including its input details.
        return ProxiedCheck::Skipped;
    };
    if !(0..=MAX_REVISION).contains(&request.expected_revision) {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("/".into());
    };
    let revision = if status == StatusCode::OK {
        let Some(revision) = body["revision"].as_i64() else {
            return ProxiedCheck::Mismatch("/revision".into());
        };
        revision
    } else {
        request.expected_revision
    };

    // The worker walks the original mapping order when selecting its first diagnostic.
    let Some(entries) = ordered_values(request_bytes) else {
        return ProxiedCheck::Skipped;
    };
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let result: Result<ProxiedCheck, ConfigWriteError> = pool
        .read_snapshot(async |tx| {
            let snapshot = config_write::compare_snapshot(tx, &store).await?;
            if snapshot.revision != revision {
                return Ok(ProxiedCheck::Skipped);
            }
            let mut values = FlatValues::new();
            match flatten_values(&mut values, &mut HashMap::new(), &mut Vec::new(), entries) {
                Ok(()) => {}
                Err(FlattenError::Ambiguous) => return Ok(ProxiedCheck::Skipped),
                Err(FlattenError::Unknown(path)) => {
                    if path.iter().enumerate().any(|(index, segment)| {
                        dynamic_segment_follows(&path[..index].join("."))
                            && decode_dynamic_segment(segment).is_err()
                    }) {
                        return Ok(ProxiedCheck::Skipped);
                    }
                    return Ok(compare_refusal(
                        status,
                        &body,
                        "validation_error",
                        "Unknown configuration key",
                        value_path(path),
                    ));
                }
            }
            // Endpoint keys meet the probe-evidence guards and clearing, which this
            // dry run does not model.
            for key in values.iter().map(|(key, _)| key).chain(&request.unset) {
                if key.starts_with("ai.generation.endpoints.")
                    || !matches!(public_policy(key), Some(ValuePolicy::Plain))
                    || carrier()
                        .resolve(key)
                        .is_ok_and(|(spec, _)| spec.activation() == "managed")
                {
                    return Ok(ProxiedCheck::Skipped);
                }
            }
            let (mut values, paths) = values
                .into_iter()
                .map(|(key, (value, path))| ((key.clone(), value), (key, path)))
                .unzip::<_, _, Vec<_>, BTreeMap<_, _>>();
            values.sort_by(|(left, _), (right, _)| left.cmp(right));
            let patch = ConfigPatch {
                values,
                unset: request.unset,
                secrets: Vec::new(),
            };
            match config_write::compare_patch(tx, &store, &patch, &snapshot).await {
                Ok(changed) if status == StatusCode::OK => {
                    if !changed.is_empty() {
                        return Ok(ProxiedCheck::Mismatch("/changed_keys".into()));
                    }
                    compare_receipt(tx, &body, &patch, request.expected_revision, revision).await
                }
                Ok(changed) if revision == MAX_REVISION && !changed.is_empty() => {
                    Ok(compare_refusal(
                        status,
                        &body,
                        "revision_exhausted",
                        "Configuration revision cannot be advanced",
                        vec!["expected_revision".into()],
                    ))
                }
                Ok(_) => Ok(ProxiedCheck::Mismatch("/status".into())),
                Err(ConfigWriteError::Invalid { message, key }) => Ok(compare_refusal(
                    status,
                    &body,
                    "validation_error",
                    &message,
                    invalid_path(&paths, key.as_deref()),
                )),
                Err(_) => Ok(ProxiedCheck::Skipped),
            }
        })
        .await;
    result.unwrap_or(ProxiedCheck::Skipped)
}

fn value_path(path: Vec<String>) -> Vec<String> {
    std::iter::once("values".into()).chain(path).collect()
}

/// Python's path for a refused value: the key as the request spelled it, else its segments.
fn invalid_path(paths: &BTreeMap<String, Vec<String>>, key: Option<&str>) -> Vec<String> {
    value_path(key.map_or_else(Vec::new, |key| {
        paths
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.split('.').map(str::to_owned).collect())
    }))
}

/// Python's 422 for a value the writer refused: its diagnostic, masked for a secret key.
fn invalid_value(
    paths: &BTreeMap<String, Vec<String>>,
    message: &str,
    key: Option<&str>,
) -> Response<Body> {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        invalid_value_body(paths, message, key),
    )
}

/// Build the public config write validation error with reference diagnostics redacted.
/// `paths` maps flat keys to their original request segments. Other keys are split on dots.
pub fn invalid_value_body(
    paths: &BTreeMap<String, Vec<String>>,
    message: &str,
    key: Option<&str>,
) -> Value {
    let key = key.filter(|key| !key.is_empty());
    let message = if key.is_some_and(is_secret_reference_key) {
        "Secret configuration value is invalid"
    } else {
        message
    };
    value_error_body(message, invalid_path(paths, key))
}

fn value_error_body(message: &str, path: Vec<String>) -> Value {
    json!({"error": {"code": "validation_error", "message": message, "path": path, "retryable": false}})
}

fn compare_refusal(
    status: StatusCode,
    body: &Value,
    code: &str,
    message: &str,
    path: Vec<String>,
) -> ProxiedCheck {
    if status != StatusCode::UNPROCESSABLE_ENTITY {
        return ProxiedCheck::Mismatch("/status".into());
    }
    let expected =
        json!({"error": {"code": code, "message": message, "path": path, "retryable": false}});
    for (field, pointer) in [
        ("code", "/error/code"),
        ("message", "/error/message"),
        ("path", "/error/path"),
        ("retryable", "/error/retryable"),
    ] {
        if body["error"][field] != expected["error"][field] {
            return ProxiedCheck::Mismatch(pointer.into());
        }
    }
    if body == &expected {
        ProxiedCheck::Verified
    } else {
        ProxiedCheck::Mismatch("/error".into())
    }
}

pub(crate) async fn compare_receipt(
    tx: &Transaction<'_>,
    body: &Value,
    patch: &ConfigPatch,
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
    let requested: BTreeSet<&str> = patch.keys().map(String::as_str).collect();
    if keys.len() != changed.len() || !keys.is_subset(&requested) {
        return Ok(mismatch());
    }
    if revision > MAX_REVISION || revision != expected_revision + i64::from(!keys.is_empty()) {
        return Ok(ProxiedCheck::Mismatch("/revision".into()));
    }
    if keys.is_empty() {
        return Ok(ProxiedCheck::Verified);
    }
    let rows = tx
        .query(
            "SELECT key FROM config_store WHERE revision = $1",
            &[&revision],
        )
        .await?;
    let written = rows
        .iter()
        .map(|row| row.try_get::<_, &str>(0))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(TransactionError::from)?;
    if !written.is_subset(&keys)
        || keys
            .difference(&written)
            .any(|key| !patch.unset.contains(*key))
    {
        return Ok(mismatch());
    }
    // A missing override cannot establish the revision that removed it.
    Ok(if written == keys {
        ProxiedCheck::Verified
    } else {
        ProxiedCheck::Skipped
    })
}

const CONFIG_WRITE_POLL_INTERVAL: Duration = Duration::from_millis(50);

enum PublicationReadError {
    Pending,
    Unavailable,
}

pub(crate) async fn committed_response(
    state: &RuntimeState,
    context: Option<&FamilyContext>,
    committed: Committed,
    includes_key: fn(&str) -> bool,
) -> Response<Body> {
    json_response(
        StatusCode::OK,
        committed_body(state, context, committed, includes_key).await,
    )
}

/// The write's 200 body once the committed revision is published or the wait ends.
pub(crate) async fn committed_body(
    state: &RuntimeState,
    context: Option<&FamilyContext>,
    committed: Committed,
    includes_key: fn(&str) -> bool,
) -> Value {
    let publisher = context.map(FamilyContext::config_publisher);
    published_body(state, publisher, committed, includes_key).await
}

/// [`committed_body`] through `publisher`, the context's configuration publisher.
async fn published_body(
    state: &RuntimeState,
    publisher: Option<Arc<ConfigEpochPublisher>>,
    committed: Committed,
    includes_key: fn(&str) -> bool,
) -> Value {
    let mut failed = BTreeMap::new();
    let mut pending = Vec::new();
    let mut status = "reconcile_failed";
    if let (Some(publisher), Ok(pool)) = (publisher, state.hub()) {
        let token = deployment_token(&state.home);
        let revision = committed.revision;
        let result = timeout(state.config_write_wait, async {
            loop {
                let result = publisher
                    .reload(|| async {
                        let active = active_state(pool, &token)
                            .await
                            .map_err(|_| PublicationReadError::Unavailable)?
                            .filter(|active| active.revision >= revision)
                            .ok_or(PublicationReadError::Pending)?;
                        pending = active
                            .document
                            .pending_restart_keys
                            .into_iter()
                            .filter(|key| includes_key(key))
                            .collect();
                        failed = active
                            .document
                            .failed_live_keys
                            .into_iter()
                            .filter(|(key, _)| includes_key(key))
                            .map(|(key, failure)| {
                                (
                                    key,
                                    json!({"revision": failure.revision, "subscriber": failure.subscriber}),
                                )
                            })
                            .collect();
                        Ok(ConfigEpoch {
                            revision: active.revision,
                            active_values: Arc::new(active.document.active_values),
                        })
                    })
                    .await;
                // Each reload takes a fresh read under the publisher's lock.
                // Release it between attempts so other readers can publish.
                match result {
                    Err(PublicationReadError::Pending) => sleep(CONFIG_WRITE_POLL_INTERVAL).await,
                    result => return result,
                }
            }
        })
        .await;
        if matches!(result, Ok(Ok(_))) {
            status = if !failed.is_empty() {
                "failed_live"
            } else if !pending.is_empty() {
                "pending_restart"
            } else {
                "applied"
            };
        }
    }
    if status == "reconcile_failed" {
        failed = committed
            .changed
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    json!({"revision": committed.revision, "subscriber": "runtime"}),
                )
            })
            .collect();
    }
    pending.sort_unstable();
    json!({
        "committed": true,
        "revision": committed.revision,
        "changed_keys": committed.changed,
        "apply_status": status,
        "pending_restart_keys": pending,
        "failed_live_keys": failed,
    })
}

fn policy_unavailable() -> Response<Body> {
    failure(
        DomainErrorClass::Unavailable,
        "config_policy_unavailable",
        "Configuration authorization policy is unavailable",
    )
}

pub(crate) fn write_failure(error: ConfigWriteError) -> Response<Body> {
    match error {
        ConfigWriteError::Conflict { expected, actual } => json_response(
            StatusCode::CONFLICT,
            json!({
                "error": {"code": "revision_conflict", "message": "Configuration revision is stale", "path": ["expected_revision"], "retryable": true, "expected_revision": expected, "actual_revision": actual}
            }),
        ),
        ConfigWriteError::Invalid { message, key } => {
            invalid_value(&BTreeMap::new(), &message, key.as_deref())
        }
        ConfigWriteError::Blocked(_) => failure(
            DomainErrorClass::Conflict,
            "config_write_blocked",
            "Configuration is held by a managed operation",
        ),
        // Python's `ConfigValuesError` names the member that cannot advance.
        ConfigWriteError::Exhausted => json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({
                "error": {"code": "revision_exhausted", "message": "Configuration revision cannot be advanced", "path": ["expected_revision"], "retryable": false}
            }),
        ),
        _ => failure(
            DomainErrorClass::Internal,
            "persistence_indeterminate",
            "Configuration persistence outcome is indeterminate",
        ),
    }
}

fn failure(class: DomainErrorClass, code: &str, message: &str) -> Response<Body> {
    let error = DomainError::new(class, message);
    let (status, body) = http::parts_with(&error, |error| {
        json!({
            "error": {"code": code, "message": error.message(), "path": [], "retryable": false}
        })
    });
    json_response(status, body)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::{body::to_bytes, http::StatusCode};
    use serde_json::{Value, json};

    use super::invalid_value;

    #[tokio::test]
    async fn invalid_value_treats_empty_key_as_unspecified() {
        let response = invalid_value(&BTreeMap::new(), "m", Some(""));

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(response.into_body(), 1024)
            .await
            .expect("config validation response body");
        let body: Value = serde_json::from_slice(&body).expect("config validation response JSON");
        // The Python values service treats an empty error key as unspecified.
        assert_eq!(
            body,
            json!({"error": {
                "code": "validation_error",
                "message": "m",
                "path": ["values"],
                "retryable": false,
            }}),
        );
    }
}
