use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, header};
use bytes::Bytes;
use serde_json::{Value, json};

use crate::host::{AiHost, HostRequest, HostTimeouts};

use super::LocalContextRoute;
use super::observation::{
    CANONICAL_UNKNOWN, ENDPOINT_UNAVAILABLE, IDENTITY_CONFLICT, INVALID_METADATA,
    LocalContextInstance, LocalContextObservation, MODEL_NOT_FOUND, NOT_LOCAL, RUNTIME_UNKNOWN,
    positive_limit, text,
};

const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn collect(
    host: &dyn AiHost,
    route: &LocalContextRoute,
) -> LocalContextObservation {
    let mut observation = LocalContextObservation::new(route);
    if !route.is_local {
        observation.diagnostics.insert(NOT_LOCAL.into());
    } else {
        match route.protocol.as_str() {
            "openai-compatible" | "vllm" => catalog(host, route, &mut observation).await,
            "lmstudio" => lmstudio(host, route, &mut observation).await,
            "ollama" => ollama(host, route, &mut observation).await,
            _ => {
                observation.diagnostics.insert(INVALID_METADATA.into());
            }
        }
    }
    observation.calculate();
    observation
}

async fn request(
    host: &dyn AiHost,
    route: &LocalContextRoute,
    method: Method,
    url: String,
    payload: Option<Value>,
    status_key: &str,
    observation: &mut LocalContextObservation,
) -> Option<Value> {
    let mut headers = HeaderMap::new();
    if let Some(authorization) = &route.authorization {
        headers.insert(header::AUTHORIZATION, authorization.clone());
    }
    let body = if let Some(payload) = payload {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Bytes::from(payload.to_string())
    } else {
        Bytes::new()
    };
    let response = host
        .send(HostRequest {
            method,
            url,
            headers,
            body,
            timeouts: HostTimeouts {
                connect: TIMEOUT,
                read: TIMEOUT,
            },
        })
        .await;
    match response {
        Ok(response) if response.status.is_success() => {
            match serde_json::from_slice(&response.body) {
                Ok(value) => Some(value),
                Err(_) => {
                    observation.diagnostics.insert(INVALID_METADATA.into());
                    None
                }
            }
        }
        Ok(response) => {
            observation.diagnostics.insert(ENDPOINT_UNAVAILABLE.into());
            observation
                .provenance
                .insert(status_key.into(), response.status.as_u16().to_string());
            None
        }
        Err(_) => {
            observation.diagnostics.insert(ENDPOINT_UNAVAILABLE.into());
            None
        }
    }
}

async fn catalog(
    host: &dyn AiHost,
    route: &LocalContextRoute,
    observation: &mut LocalContextObservation,
) {
    let vllm = route.protocol == "vllm";
    let base = format!("{}/v1", route.identity_base);
    observation
        .provenance
        .insert("source".into(), "/v1/models".into());
    observation.provenance.insert(
        "api_base".into(),
        if vllm {
            base.clone()
        } else {
            route.api_base.clone()
        },
    );
    let Some(payload) = request(
        host,
        route,
        Method::GET,
        format!("{base}/models"),
        None,
        "http_status",
        observation,
    )
    .await
    else {
        return;
    };
    let (root, records) = if if vllm {
        payload["data"].is_array()
    } else {
        payload.get("data").is_some()
    } {
        ("data", &payload["data"])
    } else {
        ("models", &payload["models"])
    };
    let Some(records) = records.as_array() else {
        observation.diagnostics.insert(INVALID_METADATA.into());
        observation.diagnostics.insert(MODEL_NOT_FOUND.into());
        return;
    };
    let fields: &[&str] = if vllm {
        &["max_model_len"]
    } else {
        &["context_length", "context_window", "max_model_len"]
    };
    for (index, record) in records.iter().enumerate() {
        let path = format!("{root}[{index}]");
        let Some((id_field, id)) = ["id", "model", "name"]
            .into_iter()
            .find_map(|field| text(&record[field]).map(|id| (field, id)))
        else {
            observation.diagnostics.insert(INVALID_METADATA.into());
            continue;
        };
        if id != route.model_id {
            continue;
        }
        let mut instance = LocalContextInstance::new(&route.model_id);
        instance
            .provenance
            .insert("model_id".into(), format!("{path}.{id_field}"));
        let mut paths = Vec::new();
        let mut limits = Vec::new();
        for field in fields {
            let raw = &record[*field];
            if vllm || !raw.is_null() {
                paths.push(format!("{path}.{field}"));
            }
            if raw.is_null() {
                continue;
            }
            if let Some(limit) = positive_limit(raw) {
                limits.push(limit);
            } else {
                instance.diagnostics.insert(INVALID_METADATA.into());
            }
        }
        if !paths.is_empty() {
            instance
                .provenance
                .insert("runtime_limit".into(), paths.join(","));
        }
        if instance.diagnostics.is_empty() {
            instance.runtime_limit = limits.into_iter().min();
        }
        observation.instances.push(instance);
    }
    if observation.instances.is_empty() {
        observation.diagnostics.insert(MODEL_NOT_FOUND.into());
    }
}

async fn lmstudio(
    host: &dyn AiHost,
    route: &LocalContextRoute,
    observation: &mut LocalContextObservation,
) {
    let base = &route.identity_base;
    const PATH: &str = "/api/v1/models";
    observation.provenance.insert("source".into(), PATH.into());
    observation
        .provenance
        .insert("api_base".into(), base.clone());
    let Some(payload) = request(
        host,
        route,
        Method::GET,
        format!("{base}{PATH}"),
        None,
        "http_status",
        observation,
    )
    .await
    else {
        return;
    };
    let Some(models) = payload["models"].as_array() else {
        observation.diagnostics.insert(INVALID_METADATA.into());
        return;
    };
    let mut matched = false;
    for (index, model) in models.iter().enumerate() {
        if model["key"].as_str() != Some(&route.model_id) {
            continue;
        }
        if model["type"] != "llm" {
            if model["type"] != "embedding" {
                observation.diagnostics.insert(INVALID_METADATA.into());
            }
            continue;
        }
        matched = true;
        let path = format!("{PATH}.models[{index}]");
        if let Some(instances) = model["loaded_instances"].as_array() {
            if instances.is_empty() {
                observation.instances.push(lmstudio_instance(
                    route,
                    model,
                    &Value::Null,
                    &path,
                    None,
                ));
            }
            for (position, record) in instances.iter().enumerate() {
                let instance_path = format!("{path}.loaded_instances[{position}]");
                let instance = lmstudio_instance(route, model, record, &path, Some(&instance_path));
                if instance.instance_id.is_none() {
                    observation.diagnostics.insert(INVALID_METADATA.into());
                }
                observation.instances.push(instance);
            }
        } else {
            observation.diagnostics.insert(INVALID_METADATA.into());
            observation
                .instances
                .push(lmstudio_instance(route, model, &Value::Null, &path, None));
        }
    }
    if !matched {
        observation.diagnostics.insert(MODEL_NOT_FOUND.into());
    }
    let eligible: Vec<_> = observation
        .instances
        .iter()
        .filter(|i| route.instance_id.is_none() || i.instance_id == route.instance_id)
        .collect();
    for field in ["revision", "selected_variant", "quantization"] {
        let values: BTreeSet<_> = eligible
            .iter()
            .filter_map(|i| i.provenance.get(field))
            .collect();
        if values.len() > 1 {
            observation.diagnostics.insert(IDENTITY_CONFLICT.into());
        }
    }
    let canonical: BTreeSet<_> = eligible.iter().map(|i| i.canonical_limit).collect();
    let digests: BTreeSet<_> = eligible.iter().map(|i| i.digest.as_ref()).collect();
    if canonical.len() == 1 {
        observation.canonical_limit = canonical.into_iter().next().flatten();
    }
    if digests.len() == 1 {
        observation.digest = digests.into_iter().next().flatten().cloned();
    }
}

fn lmstudio_instance(
    route: &LocalContextRoute,
    model: &Value,
    record: &Value,
    model_path: &str,
    path: Option<&str>,
) -> LocalContextInstance {
    let mut instance = LocalContextInstance::new(&route.model_id);
    instance.canonical_limit = positive_limit(&model["max_context_length"]);
    if instance.canonical_limit.is_none() {
        instance.diagnostics.insert(CANONICAL_UNKNOWN.into());
        if !model["max_context_length"].is_null() {
            instance.diagnostics.insert(INVALID_METADATA.into());
        }
    }
    instance.instance_id = text(&record["id"]).map(str::to_owned);
    let config = &record["config"];
    instance.runtime_limit = positive_limit(&config["context_length"]);
    if path.is_some() && (instance.instance_id.is_none() || !config.is_object()) {
        instance.diagnostics.insert(INVALID_METADATA.into());
    }
    if instance.runtime_limit.is_none() {
        instance.diagnostics.insert(RUNTIME_UNKNOWN.into());
        if !config["context_length"].is_null() {
            instance.diagnostics.insert(INVALID_METADATA.into());
        }
    }
    instance
        .provenance
        .insert("model_id".into(), format!("{model_path}.key"));
    instance.provenance.insert(
        "canonical_limit".into(),
        format!("{model_path}.max_context_length"),
    );
    if let Some(path) = path {
        instance.provenance.insert(
            "runtime_limit".into(),
            format!("{path}.config.context_length"),
        );
        instance
            .provenance
            .insert("instance_id".into(), format!("{path}.id"));
    }
    for field in ["digest", "revision", "selected_variant"] {
        let model_value = text(&model[field]);
        let record_value = text(&record[field]);
        if (!model[field].is_null() && model_value.is_none())
            || (!record[field].is_null() && record_value.is_none())
        {
            instance.diagnostics.insert(INVALID_METADATA.into());
        }
        if let Some(value) = record_value.or(model_value) {
            instance.provenance.insert(field.into(), value.into());
            let source_path = if record_value.is_some() {
                path.unwrap_or(model_path)
            } else {
                model_path
            };
            instance
                .provenance
                .insert(format!("{field}_source"), format!("{source_path}.{field}"));
        }
        if let (Some(model_value), Some(record_value)) = (model_value, record_value)
            && model_value != record_value
        {
            instance.diagnostics.insert(IDENTITY_CONFLICT.into());
        }
    }
    instance.digest = instance.provenance.get("digest").cloned();
    let quantization = &model["quantization"];
    if let Some(name) = text(&quantization["name"]) {
        instance
            .provenance
            .insert("quantization".into(), name.into());
    } else if !quantization.is_null()
        && (!quantization.is_object() || !quantization["name"].is_null())
    {
        instance.diagnostics.insert(INVALID_METADATA.into());
    }
    instance
}

async fn ollama(
    host: &dyn AiHost,
    route: &LocalContextRoute,
    observation: &mut LocalContextObservation,
) {
    let base = &route.identity_base;
    observation
        .provenance
        .insert("show_source".into(), "/api/show".into());
    observation
        .provenance
        .insert("runtime_source".into(), "/api/ps".into());
    observation
        .provenance
        .insert("api_base".into(), base.clone());
    let show = request(
        host,
        route,
        Method::POST,
        format!("{base}/api/show"),
        Some(json!({"model": route.model_id})),
        "show_http_status",
        observation,
    )
    .await;
    if observation.diagnostics.contains(ENDPOINT_UNAVAILABLE) {
        return;
    }
    if let Some(show) = show {
        ollama_show(&show, observation);
    } else {
        observation.diagnostics.insert(CANONICAL_UNKNOWN.into());
    }
    let Some(payload) = request(
        host,
        route,
        Method::GET,
        format!("{base}/api/ps"),
        None,
        "runtime_http_status",
        observation,
    )
    .await
    else {
        return;
    };
    let Some(models) = payload["models"].as_array() else {
        observation.diagnostics.insert(INVALID_METADATA.into());
        return;
    };
    for (index, record) in models.iter().enumerate() {
        if let Some(instance) = ollama_instance(route, observation, record, index) {
            observation.instances.push(instance);
        }
    }
    if observation.instances.is_empty() {
        observation.diagnostics.insert(MODEL_NOT_FOUND.into());
    }
    if observation.digest.is_none() {
        let digests: BTreeSet<_> = observation
            .instances
            .iter()
            .filter_map(|i| i.digest.as_ref())
            .collect();
        if digests.len() == 1 {
            observation.digest = digests.into_iter().next().cloned();
        }
    }
}

fn ollama_show(show: &Value, observation: &mut LocalContextObservation) {
    if !show.is_object() {
        observation
            .diagnostics
            .extend([CANONICAL_UNKNOWN.into(), INVALID_METADATA.into()]);
        return;
    }
    observation.provenance.insert(
        "architecture".into(),
        "/api/show.model_info.general.architecture".into(),
    );
    observation.digest = text(&show["digest"]).map(str::to_owned);
    if let Some(digest) = &observation.digest {
        observation
            .provenance
            .insert("digest".into(), digest.clone());
        observation
            .provenance
            .insert("digest_source".into(), "/api/show.digest".into());
    } else if !show["digest"].is_null() {
        observation.diagnostics.insert(INVALID_METADATA.into());
    }
    let info = &show["model_info"];
    if !info.is_object() {
        observation.diagnostics.insert(INVALID_METADATA.into());
    }
    if let Some(architecture) = text(&info["general.architecture"]) {
        let key = format!("{architecture}.context_length");
        observation.provenance.insert(
            "canonical_limit".into(),
            format!("/api/show.model_info.{key}"),
        );
        observation.canonical_limit = positive_limit(&info[&key]);
        if observation.canonical_limit.is_none() && !info[&key].is_null() {
            observation.diagnostics.insert(INVALID_METADATA.into());
        }
    } else if !info["general.architecture"].is_null() {
        observation.diagnostics.insert(INVALID_METADATA.into());
    }
    if observation.canonical_limit.is_none() {
        observation.diagnostics.insert(CANONICAL_UNKNOWN.into());
    }
}

fn ollama_instance(
    route: &LocalContextRoute,
    observation: &LocalContextObservation,
    record: &Value,
    index: usize,
) -> Option<LocalContextInstance> {
    let names: Vec<_> = ["model", "name"]
        .into_iter()
        .filter_map(|field| text(&record[field]).map(|name| (field, name)))
        .collect();
    let (field, name) = names
        .iter()
        .find(|(_, name)| same_model(name, &route.model_id))?;
    let path = format!("/api/ps.models[{index}]");
    let mut instance = LocalContextInstance::new(&route.model_id);
    for field in ["model", "name", "digest"] {
        if !record[field].is_null() && text(&record[field]).is_none() {
            instance.diagnostics.insert(INVALID_METADATA.into());
        }
    }
    if names.iter().any(|(_, other)| !same_model(name, other)) {
        instance.diagnostics.insert(IDENTITY_CONFLICT.into());
    }
    instance.canonical_limit = observation.canonical_limit;
    if instance.canonical_limit.is_none() {
        instance.diagnostics.insert(CANONICAL_UNKNOWN.into());
    }
    instance.runtime_limit = positive_limit(&record["context_length"]);
    if instance.runtime_limit.is_none() {
        instance.diagnostics.insert(RUNTIME_UNKNOWN.into());
        if !record["context_length"].is_null() {
            instance.diagnostics.insert(INVALID_METADATA.into());
        }
    }
    let runtime_digest = text(&record["digest"]);
    instance.digest = runtime_digest
        .map(str::to_owned)
        .or_else(|| observation.digest.clone());
    if let (Some(runtime), Some(show)) = (runtime_digest, observation.digest.as_deref())
        && runtime != show
    {
        instance.diagnostics.insert(IDENTITY_CONFLICT.into());
    }
    instance
        .provenance
        .insert("model_id".into(), format!("{path}.{field}"));
    instance
        .provenance
        .insert("native_model_id".into(), (*name).into());
    instance
        .provenance
        .insert("runtime_limit".into(), format!("{path}.context_length"));
    for field in ["canonical_limit", "architecture"] {
        if let Some(source) = observation.provenance.get(field) {
            instance.provenance.insert(field.into(), source.clone());
        }
    }
    if let Some(show_digest) = &observation.digest {
        instance
            .provenance
            .insert("show_digest".into(), show_digest.clone());
        instance
            .provenance
            .insert("show_digest_source".into(), "/api/show.digest".into());
    }
    if let Some(digest) = runtime_digest {
        instance
            .provenance
            .insert("runtime_digest".into(), digest.into());
        instance
            .provenance
            .insert("runtime_digest_source".into(), format!("{path}.digest"));
    }
    if let Some(digest) = &instance.digest {
        instance.provenance.insert("digest".into(), digest.clone());
        instance.provenance.insert(
            "digest_source".into(),
            if runtime_digest.is_some() {
                format!("{path}.digest")
            } else {
                "/api/show.digest".into()
            },
        );
    }
    Some(instance)
}

fn same_model(left: &str, right: &str) -> bool {
    left == right
        || left.strip_suffix(":latest") == Some(right)
        || right.strip_suffix(":latest") == Some(left)
}
