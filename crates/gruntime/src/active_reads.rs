//! `GET /api/config/values`, `/api/config/ui-settings` and `/api/config/tool-approvals/global`
//! over Python's published active state, projected and masked as `ConfigValuesService` does.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use gobby_core::config::{ValuePolicy, public_policy};
use gobby_core::domain_error::http::python::hub_unavailable;
use gobby_core::grant::deployment_token;
use gobby_core::json::{Json, Style, dumps};
use serde_json::{Map, Value, json};

use crate::RuntimeState;
use crate::config::{ActiveState, active_state, json_response, runtime_starting};
use crate::managed::is_pool_unavailable;
use crate::pystr::{str_of, strip};

/// Starlette's `JSONResponse.render`: `ensure_ascii=False`, `separators=(",", ":")`.
const STARLETTE: Style = Style {
    ensure_ascii: false,
    compact: true,
    sort_keys: false,
    allow_nan: false,
};

/// `gobby.config.secret_mask.MASKED_SECRET`.
pub(crate) const MASKED_SECRET: &str = "********";

const UI_SETTINGS_PREFIX: &str = "ui_settings.";
/// `configuration_ui_settings.UI_SETTINGS_KEYS`, in Python's order.
const UI_SETTINGS_KEYS: [&str; 11] = [
    "fontSize",
    "model",
    "theme",
    "readingDirection",
    "defaultChatMode",
    "sttEnabled",
    "ttsEnabled",
    "voiceInputMode",
    "planPendingVariant",
    "selectedProjectId",
    "selectedProvider",
];

/// `tool_approvals.GLOBAL_APPROVAL_RULES_CONFIG_KEY`.
const GLOBAL_APPROVAL_RULES_KEY: &str = "tool_approvals.global_rules";
/// `tool_approvals.DEFAULT_GLOBAL_APPROVAL_RULES`.
const DEFAULT_GLOBAL_APPROVAL_RULES: [&str; 4] = ["tool:Read", "tool:Glob", "tool:Grep", "tool:Ls"];
/// `tool_approvals.BUILT_IN_EXEMPTION_LABELS`.
const BUILT_IN_EXEMPTION_LABELS: [&str; 2] = ["mcp:gobby*:*", "tool:Bash (gcode only)"];

/// The published state, or the answer the route gives when it cannot be read.
pub(crate) async fn read(
    state: &RuntimeState,
    missing: fn() -> Response<Body>,
    failed: impl FnOnce() -> Response<Body>,
) -> Result<ActiveState, Box<Response<Body>>> {
    let read = match state.hub() {
        Ok(pool) => active_state(pool, &deployment_token(&state.home)).await,
        Err(outage) => Err(outage.into()),
    };
    match read {
        Ok(Some(active)) => Ok(active),
        Ok(None) => Err(Box::new(missing())),
        Err(error) if is_pool_unavailable(&*error) => {
            tracing::warn!(target: "gobby.runtime", "config active state read: hub temporarily unavailable");
            let (status, body) = hub_unavailable();
            Err(Box::new(json_response(status, body)))
        }
        // A row that does not parse is a native read failure (R18). A parse error's text can
        // quote the rejected stored value, so only its position is logged.
        Err(error) => {
            match error.downcast_ref::<serde_json::Error>() {
                Some(parse) => tracing::error!(
                    target: "gobby.runtime",
                    "config active state read failed: stored state does not parse at line {} column {}",
                    parse.line(),
                    parse.column(),
                ),
                None => tracing::error!(
                    target: "gobby.runtime",
                    "config active state read failed: {error}"
                ),
            }
            Err(Box::new(failed()))
        }
    }
}

/// `ConfigValuesService._snapshot` before the runtime holds a snapshot.
pub(crate) fn runtime_not_ready() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "error": {
                "code": "runtime_unavailable",
                "message": "Configuration runtime is not ready",
                "path": [],
                "retryable": true,
            },
        }),
    )
}

fn read_failure(detail: &str) -> Response<Body> {
    json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": detail}))
}

fn ok(body: &Json) -> Response<Body> {
    let text = dumps(body, STARLETTE).expect("a stored value holds no NaN or infinity");
    let mut response = Response::new(Body::from(text));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn object(entries: Vec<(&str, Json)>) -> Json {
    Json::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub(crate) async fn values(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    let active = match read(&state, runtime_not_ready, || {
        read_failure("Internal server error")
    })
    .await
    {
        Ok(active) => active,
        Err(answer) => return *answer,
    };
    let document = &active.document;
    let (desired, desired_set) = public_projection(&document.desired_values);
    let (active_values, active_set) = public_projection(&document.active_values);
    let (Some(desired), Some(active_values)) = (unflatten(desired), unflatten(active_values))
    else {
        // Python's `unflatten_config` raises, and the app handler answers the ValueError.
        tracing::error!(target: "gobby.runtime", "config values: conflicting scalar and nested keys");
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"status": "error", "message": "Internal server error", "error_logged": true}),
        );
    };
    let secret_keys: BTreeSet<&String> = desired_set.keys().chain(active_set.keys()).collect();
    let secret_set = secret_keys
        .into_iter()
        .map(|key| {
            let flag = |set: &BTreeMap<String, bool>| Json::Bool(set.get(key) == Some(&true));
            let entry = object(vec![
                ("desired", flag(&desired_set)),
                ("active", flag(&active_set)),
            ]);
            (key.clone(), entry)
        })
        .collect();
    let mut pending: Vec<&String> = document
        .pending_restart_keys
        .iter()
        .filter(|key| public_policy(key).is_some())
        .collect();
    pending.sort();
    let failed_live = document
        .failed_live_keys
        .iter()
        .filter(|(key, _)| public_policy(key).is_some())
        .map(|(key, failure)| {
            let entry = object(vec![
                ("revision", Json::Int(failure.revision.to_string())),
                ("subscriber", Json::Str(failure.subscriber.clone())),
            ]);
            (key.clone(), entry)
        })
        .collect();
    ok(&object(vec![
        ("revision", Json::Int(active.revision.to_string())),
        ("desired", desired),
        ("active", active_values),
        ("secret_set", Json::Object(secret_set)),
        (
            "pending_restart_keys",
            Json::Array(pending.into_iter().cloned().map(Json::Str).collect()),
        ),
        ("failed_live_keys", Json::Object(failed_live)),
    ]))
}

/// `ConfigValuesService._public_projection`: the public keys, a set secret reference masked
/// and an unset one `null`, with each reference key's set flag.
fn public_projection(values: &Map<String, Value>) -> (Vec<(String, Json)>, BTreeMap<String, bool>) {
    let mut projected = Vec::new();
    let mut secret_set = BTreeMap::new();
    for (key, value) in values {
        let Some(policy) = public_policy(key) else {
            continue;
        };
        let shown = match policy {
            ValuePolicy::Plain => Json::from(value),
            ValuePolicy::Reference => {
                let is_set = value
                    .as_str()
                    .is_some_and(|text| text.starts_with("$secret:"));
                secret_set.insert(key.clone(), is_set);
                if is_set {
                    Json::Str(MASKED_SECRET.to_owned())
                } else {
                    Json::Null
                }
            }
            ValuePolicy::MaskItems(fields) => mask_structured_references(value, &fields),
        };
        projected.push((key.clone(), shown));
    }
    (projected, secret_set)
}

/// `voice_secrets.mask_structured_references`: each object item of a list has its set
/// reference fields masked. A stored value that is not a list, or a list item that is not an
/// object, could hold an unmasked reference, so it is served as `null` (fail closed).
fn mask_structured_references(value: &Value, fields: &[String]) -> Json {
    let Json::Array(mut items) = Json::from(value) else {
        return Json::Null;
    };
    for item in &mut items {
        let Json::Object(entries) = item else {
            *item = Json::Null;
            continue;
        };
        mask_reference_fields(entries, fields);
    }
    Json::Array(items)
}

pub(crate) fn mask_reference_fields(entries: &mut [(String, Json)], fields: &[String]) {
    for (name, field) in entries {
        if fields.contains(name)
            && !matches!(field, Json::Null)
            && !matches!(field, Json::Str(text) if text.is_empty())
        {
            *field = Json::Str(MASKED_SECRET.to_owned());
        }
    }
}

/// `config_store.unflatten_config`: dotted keys nested in (depth, key) order; `None` when a
/// key sits under another key's scalar.
pub(crate) fn unflatten(mut flat: Vec<(String, Json)>) -> Option<Json> {
    flat.sort_by(|(left, _), (right, _)| {
        (left.matches('.').count(), left).cmp(&(right.matches('.').count(), right))
    });
    let mut terminals: BTreeSet<String> = BTreeSet::new();
    let mut root: Vec<(String, Json)> = Vec::new();
    for (key, value) in flat {
        let parts: Vec<&str> = key.split('.').collect();
        let prefixes = (1..parts.len()).map(|length| parts[..length].join("."));
        if prefixes
            .into_iter()
            .any(|prefix| terminals.contains(&prefix))
        {
            return None;
        }
        terminals.insert(key.clone());
        let (leaf, branch) = parts.split_last().expect("split yields one part");
        let mut current = &mut root;
        for part in branch {
            let index = match current.iter().position(|(name, _)| name == part) {
                Some(index) => index,
                None => {
                    current.push(((*part).to_owned(), Json::Object(Vec::new())));
                    current.len() - 1
                }
            };
            let Json::Object(next) = &mut current[index].1 else {
                return None;
            };
            current = next;
        }
        match current.iter_mut().find(|(name, _)| name == leaf) {
            Some(slot) => slot.1 = value,
            None => current.push(((*leaf).to_owned(), value)),
        }
    }
    Some(Json::Object(root))
}

pub(crate) async fn ui_settings(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    let active = match read(&state, runtime_starting, || {
        read_failure("Internal server error")
    })
    .await
    {
        Ok(active) => active,
        Err(answer) => return *answer,
    };
    let stored = &active.document.active_values;
    let settings = UI_SETTINGS_KEYS
        .iter()
        .filter_map(|key| {
            let value = stored.get(&format!("{UI_SETTINGS_PREFIX}{key}"))?;
            (!value.is_null()).then(|| ((*key).to_owned(), Json::from(value)))
        })
        .collect();
    ok(&Json::Object(settings))
}

pub(crate) async fn global_approvals(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    let active = match read(&state, runtime_starting, || {
        read_failure("Failed to load approval rules")
    })
    .await
    {
        Ok(active) => active,
        Err(answer) => return *answer,
    };
    let strings = |rules: &[&str]| {
        Json::Array(
            rules
                .iter()
                .map(|rule| Json::Str((*rule).to_owned()))
                .collect(),
        )
    };
    // `get_global_approval_rules`: a stored list, each item `str()`-coerced, trimmed and
    // deduplicated; anything else is the defaults.
    let rules = match active.document.active_values.get(GLOBAL_APPROVAL_RULES_KEY) {
        Some(Value::Array(items)) => {
            let mut seen = BTreeSet::new();
            let mut rules = Vec::new();
            for item in items {
                let text = str_of(&Json::from(item));
                let rule = strip(&text);
                if !rule.is_empty() && seen.insert(rule.to_owned()) {
                    rules.push(Json::Str(rule.to_owned()));
                }
            }
            Json::Array(rules)
        }
        _ => strings(&DEFAULT_GLOBAL_APPROVAL_RULES),
    };
    ok(&object(vec![
        ("rules", rules),
        ("default_rules", strings(&DEFAULT_GLOBAL_APPROVAL_RULES)),
        ("built_in_exemptions", strings(&BUILT_IN_EXEMPTION_LABELS)),
    ]))
}

#[cfg(test)]
mod tests {
    use gobby_core::json::Json;
    use serde_json::json;

    use super::{mask_structured_references, unflatten};

    fn entries(pairs: &[(&str, i64)]) -> Vec<(String, Json)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), Json::Int(value.to_string())))
            .collect()
    }

    #[test]
    fn unflatten_nests_by_depth_then_key_and_refuses_a_scalar_parent() {
        let nested = unflatten(entries(&[("b.y", 2), ("a", 1), ("b.x", 3)])).expect("no conflict");
        assert_eq!(nested, Json::from(&json!({"a": 1, "b": {"x": 3, "y": 2}})),);
        assert_eq!(unflatten(entries(&[("a", 1), ("a.b", 2)])), None);
    }

    #[test]
    fn structured_masking_skips_unset_fields_and_serves_no_malformed_shape() {
        let fields = ["api_key".to_owned()];
        let value = json!([
            {"api_key": "plain", "x": 1}, {"api_key": ""}, {"api_key": null}, 3, "plain",
        ]);
        assert_eq!(
            mask_structured_references(&value, &fields),
            Json::from(&json!([
                {"api_key": "********", "x": 1}, {"api_key": ""}, {"api_key": null}, null, null,
            ])),
        );
        // A stored value that is not a list of objects is never served as stored.
        for malformed in [json!("plain"), json!({"api_key": "plain"}), json!(3)] {
            assert_eq!(mask_structured_references(&malformed, &fields), Json::Null);
        }
    }
}
