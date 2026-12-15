//! Public configuration values share one revision-guarded write for admitted callers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, FromRequest, Request as HttpRequest, State};
use axum::http::{Response, StatusCode, header::CONTENT_TYPE};
use axum::response::IntoResponse;
use gobby_core::admission::{Admission, Caller, json_media_type};
use gobby_core::config::{ValuePolicy, public_policy};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::grant::deployment_token;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::{active_state, json_response};
use crate::config_write::{self, Committed, ConfigWrite, ConfigWriteError};
use crate::json::Json;
use crate::secrets::SecretStore;
use crate::validation::candidate::ConfigPatch;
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

    let mut values = BTreeMap::new();
    if let Err(response) = flatten_values(&mut values, "", request.values) {
        return *response;
    }
    let patch = ConfigPatch {
        values: values.into_iter().collect(),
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
        // Activation owns both the probe evidence and its association with the endpoint.
        if key.starts_with("ai.generation.endpoints.") {
            return failure(
                DomainErrorClass::Forbidden,
                "probe_required",
                "Generation endpoint changes require the activation route",
            );
        }
    }

    let Ok(pool) = state.hub() else {
        return failure(
            DomainErrorClass::Unavailable,
            "hub_unavailable",
            "Configuration storage is unavailable",
        );
    };
    let write = ConfigWrite {
        patch: &patch,
        expected_revision: request.expected_revision,
        source,
        allow_internal: false,
        namespace: None,
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    match config_write::commit(pool, &store, &write).await {
        Ok(committed) => {
            committed_response(&state, context, committed, |key| {
                public_policy(key).is_some()
            })
            .await
        }
        Err(error) => write_failure(error),
    }
}

fn flatten_values(
    flat: &mut BTreeMap<String, Json>,
    prefix: &str,
    values: Map<String, Value>,
) -> Result<(), Box<Response<Body>>> {
    for (segment, value) in values {
        let key = if prefix.is_empty() {
            segment
        } else {
            format!("{prefix}.{segment}")
        };
        match (carrier().resolve(&key), value) {
            (Ok(_), value) => {
                flat.insert(key, Json::from(&value));
            }
            (Err(ValueError::UnknownKey(_)), Value::Object(children)) => {
                flatten_values(flat, &key, children)?
            }
            (Err(_), _) => {
                return Err(Box::new(failure(
                    DomainErrorClass::Validation,
                    "validation_error",
                    "Unknown or ambiguous configuration key",
                )));
            }
        }
    }
    Ok(())
}

pub(crate) async fn committed_response(
    state: &RuntimeState,
    context: Option<&FamilyContext>,
    committed: Committed,
    includes_key: fn(&str) -> bool,
) -> Response<Body> {
    let mut failed = BTreeMap::new();
    let mut pending = Vec::new();
    let mut status = "reconcile_failed";
    if let (Some(context), Ok(pool)) = (context, state.hub()) {
        let publisher = context.config_publisher();
        let token = deployment_token(&state.home);
        let revision = committed.revision;
        let pending_keys = &mut pending;
        let failed_keys = &mut failed;
        let result: Result<_, Box<dyn std::error::Error + Send + Sync>> = publisher
            .reload(move || async move {
                let active = active_state(pool, &token)
                    .await?
                    .filter(|active| active.revision >= revision)
                    .ok_or_else(|| {
                        std::io::Error::other("committed configuration is not published")
                    })?;
                *pending_keys = active
                    .document
                    .pending_restart_keys
                    .into_iter()
                    .filter(|key| includes_key(key))
                    .collect();
                *failed_keys = active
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
        if result.is_ok() {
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
    json_response(
        StatusCode::OK,
        json!({
            "committed": true,
            "revision": committed.revision,
            "changed_keys": committed.changed,
            "apply_status": status,
            "pending_restart_keys": pending,
            "failed_live_keys": failed,
        }),
    )
}

fn policy_unavailable() -> Response<Body> {
    failure(
        DomainErrorClass::Unavailable,
        "config_policy_unavailable",
        "Configuration authorization policy is unavailable",
    )
}

fn write_failure(error: ConfigWriteError) -> Response<Body> {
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
        ConfigWriteError::Exhausted => failure(
            DomainErrorClass::Validation,
            "revision_exhausted",
            "Configuration revision cannot be advanced",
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
