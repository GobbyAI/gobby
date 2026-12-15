//! Provider target resolution and staging for an embedding switch.
//!
//! Every remote call goes through the [`AiHost`] seam with one captured [`EmbeddingBinding`].
//! Errors omit response bodies and credentials. Target resolution can report the configured
//! origin, while staging failures use [`StageError`] categories. Model setup uses each provider's
//! HTTP API (AI plan Decision 2, `25066-d1v2-a`) and never starts a server, spawns a process or
//! unloads a model.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use gobby_core::{
    embedding_generation::{EmbeddingGenerationSnapshot, SwitchJournal, SwitchPhase},
    postgres_pool::Pool,
};
use gobby_runtime::{embedding_switch::EmbeddingSwitchJournal, secrets::SecretStore};
use serde_json::{Value, json};

use super::{StageError, StageOutcome, StageRequest, catalog, coordinator::SwitchControl};
use crate::{
    config::EmbeddingBinding,
    host::{AiHost, HostRequest, HostResponse, HostTimeouts},
    llm::embed::vector,
};

/// `fingerprint_embedding_server`'s per-request timeout (src/gobby/utils/deps.py:446-451).
const FINGERPRINT_WAIT: Duration = Duration::from_millis(1500);
/// `vllm_served_model_ids` (src/gobby/agents/local_model.py:436-441) and
/// `_lmstudio_loaded_embedding_model` (src/gobby/ai/embedding_switch_service.py:365).
const LIST_WAIT: Duration = Duration::from_secs(10);
/// The LM Studio download and Ollama pull bound (AI plan Decision 2;
/// src/gobby/cli/installers/embedding.py:402,469).
const SETUP_WAIT: Duration = Duration::from_secs(600);
/// The LM Studio load bound (AI plan Decision 2; src/gobby/cli/installers/embedding.py:420).
const LOAD_WAIT: Duration = Duration::from_secs(120);
/// The interval between LM Studio download status reads; the first read is immediate.
const DOWNLOAD_POLL: Duration = Duration::from_secs(1);
/// The OpenAI SDK's default transport timeout used by Python's `EmbeddingService`
/// (`openai._constants.DEFAULT_TIMEOUT`: 600 s, connect 5 s).
const EMBEDDING_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(600),
};
/// `_semantic_smoke_test`'s margin and norm tolerance (src/gobby/cli/installers/embedding.py:673-739).
const SMOKE_MARGIN: f64 = 0.1;
const NORM_TOLERANCE: f64 = 0.1;

const SMOKE_QUERY: &str = "How do I connect to PostgreSQL?";
const SMOKE_RELATED: &str = "Database connection configuration and setup guide";
const SMOKE_UNRELATED: &str = "The weather is sunny today";

const LMSTUDIO_DEFAULT_BASE: &str = "http://localhost:1234/v1";
const OLLAMA_DEFAULT_BASE: &str = "http://localhost:11434/v1";

/// Resolves the provider, model, API base and dimension of a new switch journal, as Python's
/// `EmbeddingSwitchCoordinator.start`. Pure over `host` and `now`; persists nothing.
pub async fn resolve_target(
    request: StageRequest<'_>,
    binding: &EmbeddingBinding,
    host: &dyn AiHost,
    now: DateTime<Utc>,
    run_suffix: &str,
) -> Result<SwitchJournal, StageError> {
    let spec = catalog_spec(request.catalog_key).ok_or(StageError::InvalidModel)?;
    if let Some(api_base) = request.api_base {
        super::provider_key_for(binding, api_base)?;
    }
    let provider = match request.provider {
        Some(provider) => provider.to_owned(),
        None => {
            let base = binding
                .api_base
                .as_deref()
                .filter(|base| !base.is_empty())
                .ok_or_else(|| StageError::ProviderDetectionFailed("(unset api_base)".into()))?;
            fingerprint(host, base, super::provider_key_for(binding, base)?)
                .await
                .ok_or_else(|| {
                    let location = super::provider_origin(base).map_or_else(
                        || "(configured api_base)".into(),
                        |origin| origin.ascii_serialization(),
                    );
                    StageError::ProviderDetectionFailed(location)
                })?
                .to_owned()
        }
    };
    let (target_model, target_api_base, target_dim) = match provider.as_str() {
        "vllm" => {
            let api_base = request
                .api_base
                .or(binding.api_base.as_deref())
                .ok_or(StageError::Unavailable)?;
            let key = super::provider_key_for(binding, api_base)?;
            let served = served_model_ids(host, api_base, key).await?;
            let model = select_served_model(request.model, &served)?;
            let vector = embed(host, api_base, &model, key, "dim pre-flight").await?;
            if vector.len() != spec.dim as usize {
                return Err(StageError::DimensionMismatch);
            }
            (model, Some(api_base.to_owned()), spec.dim)
        }
        "lmstudio" => {
            let api_base = request.api_base.unwrap_or(LMSTUDIO_DEFAULT_BASE);
            let key = super::provider_key_for(binding, api_base)?;
            let model = match request.model {
                Some(model) => model.to_owned(),
                None => loaded_embedding_model(host, api_base).await?,
            };
            let vector = embed(host, api_base, &model, key, "dim probe").await?;
            if vector.is_empty() {
                return Err(StageError::InvalidResponse);
            }
            let dim = u32::try_from(vector.len()).map_err(|_| StageError::InvalidResponse)?;
            (model, Some(api_base.to_owned()), dim)
        }
        "ollama" | "openai" | "openai-compatible" => {
            let model = catalog::catalog_model_for_provider(request.catalog_key, &provider)
                .ok_or(StageError::InvalidModel)?;
            let api_base = (provider == "ollama").then(|| OLLAMA_DEFAULT_BASE.to_owned());
            if let Some(api_base) = api_base.as_deref() {
                super::provider_key_for(binding, api_base)?;
            }
            (model.to_owned(), api_base, spec.dim)
        }
        _ => return Err(StageError::UnsupportedProvider),
    };
    let stamp = now.to_rfc3339();
    Ok(SwitchJournal {
        run_id: format!("{target_dim}-{run_suffix}"),
        catalog_key: request.catalog_key.to_owned(),
        target_dim,
        target_model,
        target_query_prefix: spec.query_prefix,
        target_api_base,
        provider,
        phase: SwitchPhase::Staging,
        started_at: stamp.clone(),
        updated_at: stamp,
        old_catalog_id: None,
        old_dim: Some(binding.dim),
        old_physical_names: Default::default(),
        physical_names: Default::default(),
        caught_up_watermark: 0,
        error: None,
    })
}

/// Sets up the target model through its provider's API, probes its dimension and runs the
/// semantic smoke test. The abort request is checked after every remote call; an in-flight
/// call is awaited, never cancelled, and nothing is unloaded.
pub async fn stage(
    journal: SwitchJournal,
    binding: &EmbeddingBinding,
    host: &dyn AiHost,
    control: &SwitchControl,
) -> Result<StageOutcome, StageError> {
    match staged(journal, binding, host, control).await {
        Ok(journal) => Ok(StageOutcome::Building(Box::new(journal))),
        Err(Halt::Abort) => Ok(StageOutcome::Aborted),
        Err(Halt::Failed(error)) => Err(error),
    }
}

/// Runs [`stage`] and persists its result through the journal authority, as Python's runner:
/// building on success (`advance_phase`), aborted on an abort request, and on failure the
/// [`StageError`] category as `journal.error` with the phase left at staging
/// (`record_switch_error`).
pub async fn stage_and_record(
    journal: SwitchJournal,
    binding: &EmbeddingBinding,
    host: &dyn AiHost,
    control: &SwitchControl,
    pool: &Pool,
    secrets: &SecretStore,
) -> Result<StageOutcome, StageError> {
    let mut record = journal.clone();
    let outcome = stage(journal, binding, host, control).await;
    match &outcome {
        Ok(StageOutcome::Building(advanced)) => record = advanced.as_ref().clone(),
        Ok(StageOutcome::Aborted) => {
            record.phase = SwitchPhase::Aborted;
            record.error = None;
        }
        Err(error) => record.error = Some(error.to_string()),
    }
    record.updated_at = Utc::now().to_rfc3339();
    let revision = EmbeddingGenerationSnapshot::read(pool)
        .await
        .map_err(|_| StageError::Unavailable)?
        .revision;
    EmbeddingSwitchJournal::new(pool, secrets)
        .compare_and_set_switch_journal(revision, Some(&record.run_id), Some(&record))
        .await
        .map_err(|_| StageError::Unavailable)?;
    outcome
}

enum Halt {
    Abort,
    Failed(StageError),
}

impl From<StageError> for Halt {
    fn from(error: StageError) -> Self {
        Halt::Failed(error)
    }
}

fn checkpoint(control: &SwitchControl) -> Result<(), Halt> {
    if control.is_abort_requested() {
        Err(Halt::Abort)
    } else {
        Ok(())
    }
}

async fn staged(
    mut journal: SwitchJournal,
    binding: &EmbeddingBinding,
    host: &dyn AiHost,
    control: &SwitchControl,
) -> Result<SwitchJournal, Halt> {
    checkpoint(control)?;
    let target_api_base = journal.target_api_base.clone();
    let key = target_api_base
        .as_deref()
        .map(|base| super::provider_key_for(binding, base))
        .transpose()?
        .flatten();
    if let Some(api_base) = target_api_base.as_deref() {
        match journal.provider.as_str() {
            "lmstudio" => setup_lmstudio(&journal, api_base, host, control).await?,
            "ollama" => setup_ollama(&journal.target_model, api_base, host, control).await?,
            _ => {}
        }
    }
    // Python's `_resolve_embedding_provider` refuses a model with no API base before any
    // request unless it names an OpenAI cloud model, and a catalog target never does
    // (src/gobby/ai/embeddings.py:100-128), so its probe fails without contacting a host.
    let Some(api_base) = target_api_base else {
        return Err(StageError::DimensionMismatch.into());
    };
    let model = journal.target_model.clone();
    let text = document_text(&model, "x");
    let probe = embed(host, &api_base, &model, key, &text).await;
    checkpoint(control)?;
    if probe.map(|vector| vector.len()).ok() != Some(journal.target_dim as usize) {
        return Err(StageError::DimensionMismatch.into());
    }
    let query = match journal
        .target_query_prefix
        .as_deref()
        .filter(|p| !p.is_empty())
    {
        Some(prefix) => format!("{prefix}{SMOKE_QUERY}"),
        None if is_nomic(&model) => format!("search_query: {SMOKE_QUERY}"),
        None => SMOKE_QUERY.to_owned(),
    };
    let mut vectors = Vec::with_capacity(3);
    for text in [
        query,
        document_text(&model, SMOKE_RELATED),
        document_text(&model, SMOKE_UNRELATED),
    ] {
        let vector = embed(host, &api_base, &model, key, &text).await;
        checkpoint(control)?;
        vectors.push(vector.map_err(|_| StageError::SemanticSmoke)?);
    }
    if !smoke_passes(&vectors[0], &vectors[1], &vectors[2]) {
        return Err(StageError::SemanticSmoke.into());
    }
    journal.phase = SwitchPhase::Building;
    journal.updated_at = Utc::now().to_rfc3339();
    journal.error = None;
    Ok(journal)
}

async fn setup_lmstudio(
    journal: &SwitchJournal,
    api_base: &str,
    host: &dyn AiHost,
    control: &SwitchControl,
) -> Result<(), Halt> {
    let origin = provider_root(api_base);
    let listed = send(
        host,
        Method::GET,
        format!("{origin}/api/v1/models"),
        None,
        None,
        same(LIST_WAIT),
    )
    .await;
    checkpoint(control)?;
    let models = lmstudio_models(listed?)?;
    let target = journal.target_model.as_str();
    // The target is a model key or, from automatic selection, a loaded instance id
    // (`_lmstudio_loaded_embedding_model`, embedding_switch_service.py:365-392).
    fn instances(model: &Value) -> &[Value] {
        model
            .get("loaded_instances")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }
    let by_key = models
        .iter()
        .find(|model| model.get("key").and_then(Value::as_str) == Some(target));
    let by_instance = models.iter().any(|model| {
        instances(model)
            .iter()
            .any(|instance| instance.get("id").and_then(Value::as_str) == Some(target))
    });
    if by_instance || by_key.is_some_and(|model| !instances(model).is_empty()) {
        return Ok(());
    }
    if by_key.is_none() {
        download_lmstudio(&journal.catalog_key, &origin, host, control).await?;
    }
    let response = send(
        host,
        Method::POST,
        format!("{origin}/api/v1/models/load"),
        None,
        Some(&json!({"model": target})),
        same(LOAD_WAIT),
    )
    .await;
    checkpoint(control)?;
    if !response?.status.is_success() {
        return Err(StageError::ProviderSetup.into());
    }
    Ok(())
}

async fn download_lmstudio(
    catalog_key: &str,
    origin: &str,
    host: &dyn AiHost,
    control: &SwitchControl,
) -> Result<(), Halt> {
    let spec = catalog_spec(catalog_key).ok_or(StageError::InvalidModel)?;
    let (Some(repo), Some(quant)) = (spec.gguf_repo, spec.quant) else {
        return Err(StageError::ProviderSetup.into());
    };
    let deadline = tokio::time::Instant::now() + SETUP_WAIT;
    let started = send(
        host,
        Method::POST,
        format!("{origin}/api/v1/models/download"),
        None,
        Some(&json!({"model": format!("https://huggingface.co/{repo}"), "quantization": quant})),
        same(SETUP_WAIT),
    )
    .await;
    checkpoint(control)?;
    let started = success_json(started?, StageError::ProviderSetup)?;
    match started.get("status").and_then(Value::as_str) {
        Some("already_downloaded" | "completed") => return Ok(()),
        Some("failed") => return Err(StageError::ProviderSetup.into()),
        _ => {}
    }
    // The job id becomes one path segment of the status URL.
    let job = started
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|job| {
            !job.is_empty()
                && *job != "."
                && *job != ".."
                && job
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
        .ok_or(StageError::InvalidResponse)?;
    let mut first = true;
    loop {
        if !first {
            tokio::time::sleep_until((tokio::time::Instant::now() + DOWNLOAD_POLL).min(deadline))
                .await;
        }
        first = false;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(StageError::ProviderSetup.into());
        }
        let status = send(
            host,
            Method::GET,
            format!("{origin}/api/v1/models/download/status/{job}"),
            None,
            None,
            same(remaining),
        )
        .await;
        checkpoint(control)?;
        let status = success_json(status?, StageError::ProviderSetup)?;
        match status.get("status").and_then(Value::as_str) {
            Some("completed") => return Ok(()),
            Some("downloading" | "paused") => {}
            Some("failed") => return Err(StageError::ProviderSetup.into()),
            _ => return Err(StageError::InvalidResponse.into()),
        }
    }
}

async fn setup_ollama(
    tag: &str,
    api_base: &str,
    host: &dyn AiHost,
    control: &SwitchControl,
) -> Result<(), Halt> {
    let origin = provider_root(api_base);
    let listed = send(
        host,
        Method::GET,
        format!("{origin}/api/tags"),
        None,
        None,
        same(LIST_WAIT),
    )
    .await;
    checkpoint(control)?;
    let listed = listed?;
    if listed.status == StatusCode::NOT_FOUND {
        return Err(StageError::UnsupportedApi.into());
    }
    let tags = success_json(listed, StageError::ProviderSetup)?;
    let models = tags
        .get("models")
        .and_then(Value::as_array)
        .ok_or(StageError::InvalidResponse)?;
    let present = models.iter().any(|model| {
        ["name", "model"]
            .iter()
            .any(|field| model.get(field).and_then(Value::as_str) == Some(tag))
    });
    if present {
        return Ok(());
    }
    let pulled = send(
        host,
        Method::POST,
        format!("{origin}/api/pull"),
        None,
        Some(&json!({"model": tag, "stream": true})),
        same(SETUP_WAIT),
    )
    .await;
    checkpoint(control)?;
    let pulled = pulled?;
    if !pulled.status.is_success() {
        return Err(StageError::ProviderSetup.into());
    }
    // The streamed pull is newline-delimited JSON ending in `{"status":"success"}`.
    let mut last = None;
    for line in pulled.body.split(|byte| *byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let event: Value = serde_json::from_slice(line).map_err(|_| StageError::InvalidResponse)?;
        if event.get("error").is_some() {
            return Err(StageError::ProviderSetup.into());
        }
        last = event
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if last.as_deref() != Some("success") {
        return Err(StageError::ProviderSetup.into());
    }
    Ok(())
}

/// Python's `fingerprint_embedding_server`: LM Studio's native route first, then Ollama's tags,
/// then `/v1/models`, where an `owned_by: "vllm"` entry names vLLM.
async fn fingerprint(host: &dyn AiHost, api_base: &str, key: Option<&str>) -> Option<&'static str> {
    let origin = super::provider_origin(api_base)?.ascii_serialization();
    for (path, provider) in [("/api/v1/models", "lmstudio"), ("/api/tags", "ollama")] {
        let response = send(
            host,
            Method::GET,
            format!("{origin}{path}"),
            key,
            None,
            same(FINGERPRINT_WAIT),
        )
        .await;
        if response.is_ok_and(|response| response.status == StatusCode::OK) {
            return Some(provider);
        }
    }
    let response = send(
        host,
        Method::GET,
        format!("{origin}/v1/models"),
        key,
        None,
        same(FINGERPRINT_WAIT),
    )
    .await
    .ok()?;
    if response.status != StatusCode::OK {
        return None;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&response.body) else {
        return Some("openai-compatible");
    };
    let vllm = payload
        .get("data")
        .and_then(Value::as_array)
        .is_some_and(|data| {
            data.iter()
                .any(|entry| entry.get("owned_by").and_then(Value::as_str) == Some("vllm"))
        });
    Some(if vllm { "vllm" } else { "openai-compatible" })
}

/// Python's `vllm_served_model_ids` with `parse_vllm_served_records(...).model_ids()`.
async fn served_model_ids(
    host: &dyn AiHost,
    api_base: &str,
    key: Option<&str>,
) -> Result<Vec<String>, StageError> {
    let response = send(
        host,
        Method::GET,
        format!("{}/v1/models", provider_root(api_base)),
        key,
        None,
        same(LIST_WAIT),
    )
    .await?;
    let payload = success_json(response, StageError::Unavailable)?;
    let records = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .ok_or(StageError::InvalidResponse)?;
    let mut ids: Vec<String> = Vec::new();
    for record in records {
        let id = ["id", "model", "name"].iter().find_map(|field| {
            record
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
        });
        if let Some(id) = id
            && !ids.iter().any(|seen| seen == id)
        {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

/// Python's `select_vllm_served_model`: auto takes exactly one served model, an explicit one
/// must be served.
fn select_served_model(requested: Option<&str>, served: &[String]) -> Result<String, StageError> {
    match requested.map(str::trim).unwrap_or("auto") {
        "auto" => match served {
            [one] => Ok(one.clone()),
            [] => Err(StageError::NoLoadedModel),
            _ => Err(StageError::MultipleLoadedModels),
        },
        model if served.iter().any(|id| id == model) => Ok(model.to_owned()),
        _ => Err(StageError::InvalidModel),
    }
}

/// Python's `_lmstudio_loaded_embedding_model`: the one loaded embedding instance.
async fn loaded_embedding_model(host: &dyn AiHost, api_base: &str) -> Result<String, StageError> {
    let response = send(
        host,
        Method::GET,
        format!("{}/api/v1/models", provider_root(api_base)),
        None,
        None,
        same(LIST_WAIT),
    )
    .await?;
    let models = lmstudio_models(response)?;
    let loaded: Vec<&str> = models
        .iter()
        .filter(|model| model.get("type").and_then(Value::as_str) == Some("embedding"))
        .filter_map(|model| model.get("loaded_instances").and_then(Value::as_array))
        .flatten()
        .filter_map(|instance| instance.get("id").and_then(Value::as_str))
        .collect();
    match loaded.as_slice() {
        [one] => Ok((*one).to_owned()),
        _ => Err(StageError::LmStudioLoadedModelCount(loaded.len())),
    }
}

fn lmstudio_models(response: HostResponse) -> Result<Vec<Value>, StageError> {
    if response.status == StatusCode::NOT_FOUND {
        return Err(StageError::UnsupportedApi);
    }
    let payload = success_json(response, StageError::ProviderSetup)?;
    match payload.get("models") {
        Some(Value::Array(models)) => Ok(models.clone()),
        _ => Err(StageError::InvalidResponse),
    }
}

/// One `POST {api_base}/embeddings` with a single string input, as gcore's `embed_one`.
async fn embed(
    host: &dyn AiHost,
    api_base: &str,
    model: &str,
    key: Option<&str>,
    input: &str,
) -> Result<Vec<f64>, StageError> {
    let response = send(
        host,
        Method::POST,
        format!("{}/embeddings", api_base.trim_end_matches('/')),
        key,
        Some(&json!({"model": model, "input": [input], "encoding_format": "base64"})),
        EMBEDDING_TIMEOUTS,
    )
    .await?;
    let payload = success_json(response, StageError::InvalidResponse)?;
    payload
        .get("data")
        .and_then(Value::as_array)
        .and_then(|data| data.first())
        .and_then(|item| item.get("embedding"))
        .and_then(vector)
        .ok_or(StageError::InvalidResponse)
}

async fn send(
    host: &dyn AiHost,
    method: Method,
    url: String,
    key: Option<&str>,
    body: Option<&Value>,
    timeouts: HostTimeouts,
) -> Result<HostResponse, StageError> {
    let mut headers = HeaderMap::new();
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        let mut value =
            HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| StageError::Unavailable)?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }
    let body = match body {
        Some(body) => {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Bytes::from(serde_json::to_vec(body).map_err(|_| StageError::Unavailable)?)
        }
        None => Bytes::new(),
    };
    host.send(HostRequest {
        method,
        url,
        headers,
        body,
        timeouts,
    })
    .await
    .map_err(|_| StageError::Unavailable)
}

fn success_json(response: HostResponse, failure: StageError) -> Result<Value, StageError> {
    if !response.status.is_success() {
        return Err(failure);
    }
    serde_json::from_slice(&response.body).map_err(|_| StageError::InvalidResponse)
}

fn same(wait: Duration) -> HostTimeouts {
    HostTimeouts {
        connect: wait,
        read: wait,
    }
}

/// `api_base` with a trailing `/v1` removed (AI plan Decision 2; Python's `_vllm_origin`).
fn provider_root(api_base: &str) -> String {
    let base = api_base.trim().trim_end_matches('/');
    base.strip_suffix("/v1")
        .map_or(base, |root| root.trim_end_matches('/'))
        .to_owned()
}

/// `scheme://netloc` of `api_base`, as `urlparse` in `fingerprint_embedding_server`.
fn is_nomic(model: &str) -> bool {
    model.to_lowercase().contains("nomic")
}

/// Python's `_apply_prefix` for a document text.
fn document_text(model: &str, text: &str) -> String {
    if is_nomic(model) {
        format!("search_document: {text}")
    } else {
        text.to_owned()
    }
}

fn smoke_passes(query: &[f64], related: &[f64], unrelated: &[f64]) -> bool {
    if query.is_empty() || related.is_empty() || unrelated.is_empty() {
        return false;
    }
    if cosine(query, related) <= cosine(query, unrelated) + SMOKE_MARGIN {
        return false;
    }
    [query, related, unrelated]
        .iter()
        .all(|vector| (norm(vector) - 1.0).abs() <= NORM_TOLERANCE)
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (norm_a, norm_b) = (norm(a), norm(b));
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>() / (norm_a * norm_b)
}

fn norm(vector: &[f64]) -> f64 {
    vector.iter().map(|x| x * x).sum::<f64>().sqrt()
}

struct CatalogSpec {
    dim: u32,
    query_prefix: Option<String>,
    gguf_repo: Option<String>,
    quant: Option<String>,
}

fn catalog_spec(key: &str) -> Option<CatalogSpec> {
    let summary = catalog::catalog_summary();
    let spec = summary
        .iter()
        .find(|spec| spec.get("key").and_then(Value::as_str) == Some(key))?;
    let text = |field: &str| spec.get(field).and_then(Value::as_str).map(str::to_owned);
    Some(CatalogSpec {
        dim: u32::try_from(spec.get("dim")?.as_u64()?).ok()?,
        query_prefix: text("query_prefix"),
        gguf_repo: text("gguf_repo"),
        quant: text("quant"),
    })
}
