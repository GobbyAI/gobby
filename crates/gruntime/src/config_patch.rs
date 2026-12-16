//! Public configuration values share one revision-guarded write for admitted callers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, FromRequest, Request as HttpRequest, State};
use axum::http::{Response, StatusCode, header::CONTENT_TYPE};
use axum::response::IntoResponse;
use gobby_core::admission::{Admission, Caller, json_media_type};
use gobby_core::config::{ValuePolicy, decode_dynamic_segment, public_policy};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{sleep, timeout};

use crate::config::{active_state, json_response};
use crate::config_documents::dynamic_segment_follows;
use crate::config_write::{self, Committed, ConfigWrite, ConfigWriteError, MAX_REVISION};
use crate::endpoint_evidence::{
    PREFIX, ProbeRequired, Surface, clear_stale, reject_unprobed, reject_unverified,
};
use crate::json::Json;
use crate::secrets::SecretStore;
use crate::validation::candidate::{ConfigPatch, StoredConfig};
use crate::validation::{ValueError, carrier};
use crate::{NativeConfigPatch, RuntimeState};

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

    let Admission::Admitted(caller) = admission else {
        return failure(
            DomainErrorClass::Forbidden,
            "route_not_permitted",
            "Configuration patch requires an admitted caller",
        );
    };
    let context = state.context.get();
    let source = match caller {
        Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => "user",
        Caller::Agent(_) => match decision.map(|Extension(decision)| decision) {
            Some(ConfigPatchDecision::Allow) => "agent",
            Some(ConfigPatchDecision::Deny(reason)) => {
                return failure(
                    DomainErrorClass::Forbidden,
                    "config_patch_forbidden",
                    reason
                        .as_deref()
                        .unwrap_or("Installed policy does not permit this configuration patch"),
                );
            }
            Some(ConfigPatchDecision::Unavailable) | None => return policy_unavailable(),
        },
        _ => {
            return failure(
                DomainErrorClass::Forbidden,
                "route_not_permitted",
                "Configuration patch requires an admitted caller",
            );
        }
    };

    let mut values = FlatValues::new();
    let entries = ordered_values(&body).unwrap_or_else(|| {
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
    // The guards name the first offending key in request order; the writer keeps
    // its sorted order.
    let (ordered, mut paths) = values
        .into_iter()
        .map(|(key, (value, path))| ((key.clone(), value), (key, path)))
        .unzip::<_, _, Vec<_>, BTreeMap<_, _>>();
    let mut values = ordered.clone();
    values.sort_by(|(left, _), (right, _)| left.cmp(right));
    for key in &request.unset {
        paths
            .entry(key.clone())
            .or_insert_with(|| key.split('.').map(str::to_owned).collect());
    }
    let patch = ConfigPatch {
        values,
        unset: request.unset,
        secrets: Vec::new(),
    };
    for key in patch.keys() {
        match public_policy(key) {
            Some(ValuePolicy::Plain) => {}
            Some(ValuePolicy::Reference | ValuePolicy::MaskItems(_)) => {
                return failure(
                    DomainErrorClass::Forbidden,
                    "secret_key_requires_secrets_route",
                    "Secret-classified keys require a secret-specific route",
                );
            }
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
    let result = if patch.keys().any(|key| key.starts_with(PREFIX)) {
        // Loaded now to keep a slow key derivation out of the locks.
        let _ = store.preload().await;
        pool.transaction(None, async |tx| {
            let snapshot = config_write::locked_snapshot(tx, &store).await?;
            let mut patch = patch.clone();
            // Python checks the revision before the evidence guards; a stale one is
            // left to the writer's conflict.
            if snapshot.revision == request.expected_revision {
                guard_endpoints(&mut patch, &ordered, &paths, &snapshot.stored)?;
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
            committed_response(&state, context, committed, |key| {
                public_policy(key).is_some()
            })
            .await
        }
        Err(PatchError::Probe(refusal)) => {
            json_response(StatusCode::UNPROCESSABLE_ENTITY, refusal.body())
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
                Err(ConfigWriteError::Invalid { message, key }) => {
                    let path = key.map_or_else(Vec::new, |key| {
                        paths
                            .get(&key)
                            .cloned()
                            .unwrap_or_else(|| key.split('.').map(str::to_owned).collect())
                    });
                    Ok(compare_refusal(
                        status,
                        &body,
                        "validation_error",
                        &message,
                        value_path(path),
                    ))
                }
                Err(_) => Ok(ProxiedCheck::Skipped),
            }
        })
        .await;
    result.unwrap_or(ProxiedCheck::Skipped)
}

fn value_path(path: Vec<String>) -> Vec<String> {
    std::iter::once("values".into()).chain(path).collect()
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
    let mut failed = BTreeMap::new();
    let mut pending = Vec::new();
    let mut status = "reconcile_failed";
    if let (Some(context), Ok(pool)) = (context, state.hub()) {
        let publisher = context.config_publisher();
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
        ConfigWriteError::Invalid { .. } => failure(
            DomainErrorClass::Validation,
            "validation_error",
            "Configuration values are invalid",
        ),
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
