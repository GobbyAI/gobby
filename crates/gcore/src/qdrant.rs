//! Qdrant foundation adapter boundary.
//!
//! This module is available with the `qdrant` feature. Consumers should surface
//! missing or unreachable vector services as typed degradation unless a command
//! explicitly requires semantic search.

use crate::config::QdrantConfig;
use crate::degradation::ServiceState;
use serde_json::{Map, Value};
use std::{collections::BTreeMap, time::Duration};

const QDRANT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_UPSERT_BATCH_SIZE: usize = 128;
pub use reqwest::StatusCode;

mod naming;
pub use naming::{CollectionNameError, CollectionScope, collection_name};

#[derive(Debug, thiserror::Error)]
pub enum QdrantError {
    #[error("Qdrant {operation} failed{context}: HTTP {status}: {body}", context = http_status_context(collection, request))]
    HttpStatus {
        operation: &'static str,
        status: reqwest::StatusCode,
        body: String,
        collection: Option<String>,
        request: Option<String>,
    },
    #[error("Qdrant {operation} failed{context}: operation status `{operation_status}`", context = http_status_context(collection, request))]
    OperationStatus {
        operation: &'static str,
        operation_status: String,
        collection: Option<String>,
        request: Option<String>,
    },
}

fn http_status_context(collection: &Option<String>, request: &Option<String>) -> String {
    match (collection.as_deref(), request.as_deref()) {
        (Some(collection), Some(request)) => {
            format!(" for collection `{collection}` during `{request}`")
        }
        (Some(collection), None) => format!(" for collection `{collection}`"),
        (None, Some(request)) => format!(" during `{request}`"),
        (None, None) => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorCollectionSchema {
    pub size: usize,
    pub distance: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingVectorCollectionSchema {
    pub size: Option<usize>,
    pub distance: Option<String>,
}

/// Vector upsert request with opaque domain payload.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertRequest {
    pub id: String,
    pub vector: Vec<f32>,
    pub payload: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertResult {
    pub operation_id: Option<u64>,
    pub status: String,
}

/// Vector search request with opaque domain filter.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    pub vector: Vec<f32>,
    pub limit: usize,
    pub filter: Option<Value>,
}

/// Vector search result with score and opaque payload.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub id: String,
    pub score: f32,
    pub payload: Map<String, Value>,
}

/// Run a closure with Qdrant config, with typed degradation for missing config.
pub fn with_qdrant<T>(
    config: Option<&QdrantConfig>,
    default: T,
    f: impl FnOnce(&QdrantConfig) -> anyhow::Result<T>,
) -> anyhow::Result<(T, ServiceState)> {
    let Some(config) = config else {
        return Ok((default, ServiceState::NotConfigured));
    };
    if config.url.is_none() {
        return Ok((default, ServiceState::NotConfigured));
    }

    match f(config) {
        Ok(value) => Ok((value, ServiceState::Available)),
        Err(error) if is_qdrant_unreachable(&error) => Ok((
            default,
            ServiceState::Unreachable {
                message: error.to_string(),
            },
        )),
        Err(error) => Err(error),
    }
}

/// Execute a vector search via Qdrant REST API.
pub fn search(
    config: &QdrantConfig,
    collection: &str,
    request: SearchRequest,
) -> anyhow::Result<Vec<SearchHit>> {
    search_with_timeout(config, collection, request, QDRANT_TIMEOUT)
}

/// Search with the request budget of the owning search pipeline.
pub fn search_with_timeout(
    config: &QdrantConfig,
    collection: &str,
    request: SearchRequest,
    timeout: Duration,
) -> anyhow::Result<Vec<SearchHit>> {
    Ok(search_page_with_timeout(config, collection, &request, 0, timeout)?.hits)
}

/// A vector search page and the number of upstream positions it consumed.
#[derive(Debug)]
pub struct SearchPage {
    pub raw_count: usize,
    pub hits: Vec<SearchHit>,
}

/// Fetch a page without dropping positions occupied by malformed hits.
pub fn search_page_with_timeout(
    config: &QdrantConfig,
    collection: &str,
    request: &SearchRequest,
    offset: usize,
    timeout: Duration,
) -> anyhow::Result<SearchPage> {
    let data = search_response(config, collection, request, offset, timeout)?;
    let hits = response_hits(&data);
    Ok(SearchPage {
        raw_count: hits.len(),
        hits: hits.iter().filter_map(parse_search_hit).collect(),
    })
}

/// Search for scored point IDs without narrowing the response scores to `f32`.
pub fn search_scores_with_timeout(
    config: &QdrantConfig,
    collection: &str,
    request: SearchRequest,
    timeout: Duration,
) -> anyhow::Result<Vec<(String, f64)>> {
    let data = search_response(config, collection, &request, 0, timeout)?;
    Ok(response_hits(&data)
        .iter()
        .filter_map(parse_search_score)
        .collect())
}

fn search_response(
    config: &QdrantConfig,
    collection: &str,
    request: &SearchRequest,
    offset: usize,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let request_path = format!("{}/points/search", collection_request_path(collection));
    let req = qdrant_request(config, reqwest::Method::POST, &request_path)?.timeout(timeout);

    let mut body = serde_json::json!({
        "vector": request.vector,
        "limit": request.limit,
        "filter": request.filter,
        "with_payload": true,
    });
    if offset != 0 {
        body["offset"] = serde_json::json!(offset);
    }
    let resp = req.json(&body).send()?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp
            .text()
            .unwrap_or_else(|err| format!("<failed to read response body: {err}>"));
        return Err(QdrantError::HttpStatus {
            operation: "search",
            status,
            body,
            collection: Some(collection.to_string()),
            request: Some(format!("POST {request_path}")),
        }
        .into());
    }

    Ok(resp.json()?)
}

fn response_hits(data: &Value) -> &[Value] {
    data.get("result")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Retrieve raw vectors with a typed HTTP error for a missing collection.
pub fn retrieve_point_vectors(
    config: &QdrantConfig,
    collection: &str,
    ids: &[String],
    timeout: Duration,
) -> anyhow::Result<std::collections::BTreeMap<String, Vec<f32>>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let path = format!("{}/points", collection_request_path(collection));
    let response = qdrant_request(config, reqwest::Method::POST, &path)?
        .timeout(timeout)
        .json(&serde_json::json!({"ids": ids, "with_vector": true, "with_payload": false}))
        .send()?;
    let status = response.status();
    if !status.is_success() {
        return Err(qdrant_http_error(
            "retrieve points",
            status,
            response,
            collection,
            path,
        ));
    }
    let body: Value = response.json()?;
    let points = body["result"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("invalid Qdrant retrieve response"))?;
    Ok(points
        .iter()
        .filter_map(|point| {
            let id = parse_point_id(point.get("id")?)?;
            let vector = point["vector"]
                .as_array()?
                .iter()
                .map(|entry| {
                    let coordinate = entry.as_f64()? as f32;
                    coordinate.is_finite().then_some(coordinate)
                })
                .collect::<Option<Vec<_>>>()?;
            Some((id, vector))
        })
        .collect())
}

/// Count all points in a collection through Qdrant's exact count operation.
pub fn exact_point_count(config: &QdrantConfig, collection: &str) -> anyhow::Result<u64> {
    let path = format!("{}/points/count", collection_request_path(collection));
    let response = qdrant_request(config, reqwest::Method::POST, &path)?
        .json(&serde_json::json!({"exact": true}))
        .send()?;
    let status = response.status();
    if !status.is_success() {
        return Err(qdrant_http_error(
            "count points",
            status,
            response,
            collection,
            path,
        ));
    }
    let body: Value = response.json()?;
    body["result"]["count"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("invalid Qdrant count response"))
}

/// Ensure a Qdrant collection exists with the expected vector schema.
pub fn ensure_collection(
    config: &QdrantConfig,
    collection: &str,
    expected: VectorCollectionSchema,
) -> anyhow::Result<VectorCollectionSchema> {
    match collection_schema(config, collection)? {
        Some(found) => {
            ensure_compatible_collection(collection, &expected, &found)?;
            Ok(VectorCollectionSchema {
                size: found.size.unwrap_or(expected.size),
                distance: found.distance.unwrap_or_else(|| expected.distance.clone()),
            })
        }
        None => {
            create_collection(config, collection, &expected)?;
            Ok(expected)
        }
    }
}

/// Return the collection vector schema, or `None` when the collection is absent.
pub fn collection_schema(
    config: &QdrantConfig,
    collection: &str,
) -> anyhow::Result<Option<ExistingVectorCollectionSchema>> {
    let request_path = collection_request_path(collection);
    let resp = qdrant_request(config, reqwest::Method::GET, &request_path)?.send()?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(qdrant_http_error(
            "get collection",
            status,
            resp,
            collection,
            request_path,
        ));
    }

    let data: Value = resp.json()?;
    Ok(Some(parse_collection_schema(&data)))
}

/// Return the current point count for a collection, or `None` when absent or unavailable.
pub fn collection_point_count(
    config: &QdrantConfig,
    collection: &str,
) -> anyhow::Result<Option<u64>> {
    let request_path = collection_request_path(collection);
    let resp = qdrant_request(config, reqwest::Method::GET, &request_path)?.send()?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(qdrant_http_error(
            "get collection",
            status,
            resp,
            collection,
            request_path,
        ));
    }

    let data: Value = resp.json()?;
    Ok(parse_collection_point_count(&data))
}

/// Delete all points matching a Qdrant filter.
pub fn delete_points_by_filter(
    config: &QdrantConfig,
    collection: &str,
    filter: Value,
) -> anyhow::Result<()> {
    delete_selected(config, collection, &serde_json::json!({ "filter": filter }))
}

/// Delete points by ID. Points in a missing collection are already deleted.
pub fn delete_points(
    config: &QdrantConfig,
    collection: &str,
    ids: &[String],
) -> anyhow::Result<()> {
    delete_selected(config, collection, &serde_json::json!({ "points": ids }))
}

/// Merge `payload` into each point's payload, leaving its other keys and its vector alone.
pub fn set_payload(
    config: &QdrantConfig,
    collection: &str,
    ids: &[String],
    payload: &Map<String, Value>,
) -> anyhow::Result<()> {
    let body = serde_json::json!({ "payload": payload, "points": ids });
    write_points(config, collection, "set payload", "payload", &body)
}

fn delete_selected(
    config: &QdrantConfig,
    collection: &str,
    selector: &Value,
) -> anyhow::Result<()> {
    let result = write_points(config, collection, "delete points", "delete", selector);
    if let Err(error) = &result
        && let Some(QdrantError::HttpStatus { status, .. }) = error.downcast_ref()
        && *status == StatusCode::NOT_FOUND
    {
        return Ok(());
    }
    result
}

/// Run a point write and require Qdrant to report it completed.
fn write_points(
    config: &QdrantConfig,
    collection: &str,
    operation: &'static str,
    action: &str,
    body: &Value,
) -> anyhow::Result<()> {
    let request_path = format!(
        "{}/points/{action}?wait=true",
        collection_request_path(collection)
    );
    let resp = qdrant_request(config, reqwest::Method::POST, &request_path)?
        .json(body)
        .send()?;
    let status = resp.status();
    if !status.is_success() {
        return Err(qdrant_http_error(
            operation,
            status,
            resp,
            collection,
            request_path,
        ));
    }

    let data: Value = resp.json()?;
    let operation_status = match data.get("result").map(|result| result.get("status")) {
        None => "<missing result>".to_string(),
        Some(None) => "<missing>".to_string(),
        Some(Some(Value::String(status))) if status == "completed" => return Ok(()),
        Some(Some(Value::String(status))) => status.clone(),
        Some(Some(status)) => status.to_string(),
    };
    Err(QdrantError::OperationStatus {
        operation,
        operation_status,
        collection: Some(collection.to_string()),
        request: Some(format!("POST {request_path}")),
    }
    .into())
}

/// Delete a whole Qdrant collection. Missing collections are already purged.
pub fn delete_collection(config: &QdrantConfig, collection: &str) -> anyhow::Result<()> {
    let request_path = collection_request_path(collection);
    let resp = qdrant_request(config, reqwest::Method::DELETE, &request_path)?.send()?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(());
    }
    if !status.is_success() {
        return Err(qdrant_http_error(
            "delete collection",
            status,
            resp,
            collection,
            request_path,
        ));
    }
    Ok(())
}

/// One operation in a Qdrant alias update request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasAction<'a> {
    Create {
        alias_name: &'a str,
        collection_name: &'a str,
    },
    Delete {
        alias_name: &'a str,
    },
}

/// Apply all alias operations in one Qdrant request.
pub fn update_aliases(config: &QdrantConfig, actions: &[AliasAction<'_>]) -> anyhow::Result<()> {
    const PATH: &str = "/collections/aliases";
    const OPERATION: &str = "update aliases";
    let actions = actions
        .iter()
        .map(|action| match action {
            AliasAction::Create {
                alias_name,
                collection_name,
            } => serde_json::json!({ "create_alias": { "alias_name": alias_name, "collection_name": collection_name } }),
            AliasAction::Delete { alias_name } => {
                serde_json::json!({ "delete_alias": { "alias_name": alias_name } })
            }
        })
        .collect::<Vec<_>>();
    let response = qdrant_request(config, reqwest::Method::POST, PATH)?
        .json(&serde_json::json!({ "actions": actions }))
        .send()?;
    let data: Value = checked_global_response(response, OPERATION, PATH)?.json()?;
    if data.get("result").and_then(Value::as_bool) != Some(true) {
        return Err(QdrantError::OperationStatus {
            operation: OPERATION,
            operation_status: "alias operations were not acknowledged".to_string(),
            collection: None,
            request: Some(format!("POST {PATH}")),
        }
        .into());
    }
    Ok(())
}

/// Read the alias-to-physical-collection mapping.
pub fn list_aliases(config: &QdrantConfig) -> anyhow::Result<BTreeMap<String, String>> {
    const PATH: &str = "/aliases";
    let response = qdrant_request(config, reqwest::Method::GET, PATH)?.send()?;
    let data: Value = checked_global_response(response, "list aliases", PATH)?.json()?;
    let aliases = data
        .get("result")
        .and_then(|result| result.get("aliases"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("Qdrant alias listing is missing the result.aliases array")
        })?;
    aliases
        .iter()
        .map(|alias| {
            let field = |key| {
                alias
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Qdrant alias listing contains an entry without a string {key}"
                        )
                    })
            };
            Ok((field("alias_name")?, field("collection_name")?))
        })
        .collect()
}

/// Lists every collection name from Qdrant in deterministic order.
pub fn list_collections(config: &QdrantConfig) -> anyhow::Result<Vec<String>> {
    const REQUEST_PATH: &str = "/collections";
    let resp = qdrant_request(config, reqwest::Method::GET, REQUEST_PATH)?.send()?;
    let data: Value = checked_global_response(resp, "list collections", REQUEST_PATH)?.json()?;
    let collection_values = data
        .get("result")
        .and_then(|result| result.get("collections"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Qdrant collection listing response is missing the result.collections array"
            )
        })?;
    let mut collections = collection_values
        .iter()
        .map(|collection| {
            collection
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Qdrant collection listing response contains an entry without a string name"
                    )
                })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    collections.sort_unstable();
    collections.dedup();
    Ok(collections)
}

/// Create a collection, verifying its schema if a concurrent creator won.
pub fn create_collection(
    config: &QdrantConfig,
    collection: &str,
    schema: &VectorCollectionSchema,
) -> anyhow::Result<()> {
    let request_path = collection_request_path(collection);
    let body = serde_json::json!({
        "vectors": {
            "size": schema.size,
            "distance": schema.distance,
        },
    });
    let resp = qdrant_request(config, reqwest::Method::PUT, &request_path)?
        .json(&body)
        .send()?;
    let status = resp.status();
    if status == StatusCode::CONFLICT {
        let conflict =
            qdrant_http_error("create collection", status, resp, collection, request_path);
        // Another writer may create the collection between our GET and PUT.
        // A conflict is usable only after verifying the installed schema.
        return match collection_schema(config, collection)? {
            Some(found) => ensure_compatible_collection(collection, schema, &found),
            None => Err(conflict),
        };
    }
    if !status.is_success() {
        return Err(qdrant_http_error(
            "create collection",
            status,
            resp,
            collection,
            request_path,
        ));
    }
    Ok(())
}

/// Execute a batch vector upsert via Qdrant REST API.
pub fn upsert(
    config: &QdrantConfig,
    collection: &str,
    points: Vec<UpsertRequest>,
) -> anyhow::Result<UpsertResult> {
    let points: Vec<Value> = points
        .into_iter()
        .map(|point| {
            serde_json::json!({
                "id": point.id,
                "vector": point.vector,
                "payload": point.payload,
            })
        })
        .collect();
    let body = serde_json::json!({ "points": points });

    let collection_path = encoded_collection(collection);
    let request_path = format!("/collections/{collection_path}/points?wait=true");
    let req = qdrant_request(config, reqwest::Method::PUT, &request_path)?;

    let resp = req.json(&body).send()?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp
            .text()
            .unwrap_or_else(|err| format!("<failed to read response body: {err}>"));
        return Err(QdrantError::HttpStatus {
            operation: "upsert",
            status,
            body,
            collection: Some(collection.to_string()),
            request: Some(format!("PUT {request_path}")),
        }
        .into());
    }

    let data: Value = resp.json()?;
    let result = parse_upsert_result(&data)?;
    if result.status != "completed" {
        return Err(QdrantError::OperationStatus {
            operation: "upsert",
            operation_status: result.status,
            collection: Some(collection.to_string()),
            request: Some(format!("PUT {request_path}")),
        }
        .into());
    }

    Ok(result)
}

pub fn upsert_batched(
    config: &QdrantConfig,
    collection: &str,
    points: Vec<UpsertRequest>,
) -> anyhow::Result<usize> {
    upsert_batched_with_size(config, collection, points, DEFAULT_UPSERT_BATCH_SIZE)
}

pub fn upsert_batched_with_size(
    config: &QdrantConfig,
    collection: &str,
    points: Vec<UpsertRequest>,
    batch_size: usize,
) -> anyhow::Result<usize> {
    if points.is_empty() {
        return Ok(0);
    }

    let batch_size = batch_size.max(1);
    let mut upserted = 0;
    let mut remaining = points.into_iter();
    loop {
        let batch = remaining.by_ref().take(batch_size).collect::<Vec<_>>();
        if batch.is_empty() {
            break;
        }
        let requested = batch.len();
        upsert(config, collection, batch)?;
        upserted += requested;
    }

    Ok(upserted)
}

fn parse_upsert_result(data: &Value) -> anyhow::Result<UpsertResult> {
    let result = data
        .get("result")
        .ok_or_else(|| anyhow::anyhow!("Qdrant upsert response did not include result"))?;
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Qdrant upsert response did not include result.status"))?
        .to_string();
    let operation_id = result.get("operation_id").and_then(Value::as_u64);
    Ok(UpsertResult {
        operation_id,
        status,
    })
}

fn parse_search_hit(hit: &Value) -> Option<SearchHit> {
    let (id, score) = parse_search_score(hit)?;
    let payload = hit
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    Some(SearchHit {
        id,
        score: score as f32,
        payload,
    })
}

fn parse_search_score(hit: &Value) -> Option<(String, f64)> {
    let id = parse_point_id(hit.get("id")?)?;
    let score = hit.get("score")?.as_f64()?;
    Some((id, score))
}

fn parse_point_id(id: &Value) -> Option<String> {
    match id {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn parse_collection_schema(data: &Value) -> ExistingVectorCollectionSchema {
    let vectors = data.pointer("/result/config/params/vectors");
    let size = vectors
        .and_then(|vectors| vectors.get("size"))
        .and_then(Value::as_u64)
        .and_then(|size| usize::try_from(size).ok());
    let distance = vectors
        .and_then(|vectors| vectors.get("distance"))
        .and_then(Value::as_str)
        .map(str::to_string);
    ExistingVectorCollectionSchema { size, distance }
}

fn parse_collection_point_count(data: &Value) -> Option<u64> {
    data.pointer("/result/points_count")
        .and_then(Value::as_u64)
        .or_else(|| {
            data.pointer("/result/vectors_count")
                .and_then(Value::as_u64)
        })
}

fn ensure_compatible_collection(
    collection: &str,
    expected: &VectorCollectionSchema,
    found: &ExistingVectorCollectionSchema,
) -> anyhow::Result<()> {
    if found.size != Some(expected.size)
        || found.distance.as_deref() != Some(expected.distance.as_str())
    {
        anyhow::bail!(
            "Qdrant collection `{collection}` has incompatible schema: expected size {} distance {}, found size {:?} distance {:?}",
            expected.size,
            expected.distance,
            found.size,
            found.distance
        );
    }
    Ok(())
}

fn is_qdrant_unreachable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|error| error.is_connect() || error.is_timeout())
            || matches!(
                cause.downcast_ref::<QdrantError>(),
                // Qdrant 4xx responses are caller/configuration errors; only 5xx
                // responses represent service-side unavailability.
                Some(QdrantError::HttpStatus { status, .. }) if status.is_server_error()
            )
    })
}

fn encoded_collection(collection: &str) -> String {
    urlencoding::encode(collection).into_owned()
}

fn collection_request_path(collection: &str) -> String {
    format!("/collections/{}", encoded_collection(collection))
}

fn qdrant_request(
    config: &QdrantConfig,
    method: reqwest::Method,
    path: &str,
) -> anyhow::Result<reqwest::blocking::RequestBuilder> {
    let url = config
        .url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Qdrant URL not configured"))?
        .trim_end_matches('/');
    let client = crate::loopback::dial_localhost_as_loopback(reqwest::blocking::Client::builder())
        .timeout(QDRANT_TIMEOUT)
        // reqwest keeps custom headers on a redirect, so following one could send
        // the api-key to another origin.
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut req = client.request(method, format!("{url}{path}"));
    if let Some(key) = &config.api_key {
        req = req.header("api-key", key);
    }
    Ok(req)
}

fn qdrant_http_error(
    operation: &'static str,
    status: StatusCode,
    resp: reqwest::blocking::Response,
    collection: &str,
    request_path: String,
) -> anyhow::Error {
    let body = resp
        .text()
        .unwrap_or_else(|err| format!("<failed to read response body: {err}>"));
    QdrantError::HttpStatus {
        operation,
        status,
        body,
        collection: Some(collection.to_string()),
        request: Some(format!("{} {request_path}", operation_method(operation))),
    }
    .into()
}

fn checked_global_response(
    response: reqwest::blocking::Response,
    operation: &'static str,
    path: &str,
) -> anyhow::Result<reqwest::blocking::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response
        .text()
        .unwrap_or_else(|error| format!("<failed to read response body: {error}>"));
    Err(QdrantError::HttpStatus {
        operation,
        status,
        body,
        collection: None,
        request: Some(format!("{} {path}", operation_method(operation))),
    }
    .into())
}

fn operation_method(operation: &str) -> &'static str {
    match operation {
        "get collection" => "GET",
        "list aliases" | "list collections" => "GET",
        "create collection" => "PUT",
        "delete collection" => "DELETE",
        "delete points" => "POST",
        "search" => "POST",
        "upsert" => "PUT",
        _ => "POST",
    }
}

/// `GET {url}/healthz` with `timeout`, following no redirect, and returns the response status.
/// The path, its trailing slashes removed as Python's `rstrip('/')` removes them, is joined to the
/// parsed URL's path and its query is kept; environment proxies are bypassed for an `http` URL
/// that carries userinfo or a query.
pub fn healthz(url: &str, timeout: Duration) -> anyhow::Result<StatusCode> {
    let mut target = reqwest::Url::parse(url)?;
    target.set_fragment(None);
    if target.cannot_be_a_base() {
        anyhow::bail!("the Qdrant URL cannot carry a path");
    }
    let path = format!("{}/healthz", target.path().trim_end_matches('/'));
    target.set_path(&path);
    // reqwest sends userinfo as a Basic `Authorization` header, which a plain-HTTP forward proxy
    // would receive, and a query can carry a key; such a URL is dialed directly.
    let direct = target.scheme() == "http"
        && (!target.username().is_empty()
            || target.password().is_some()
            || target.query().is_some());
    let mut builder =
        crate::loopback::dial_localhost_as_loopback(reqwest::blocking::Client::builder())
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
    if direct {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(reqwest::Error::without_url)?;
    let response = client
        .get(target)
        .send()
        .map_err(reqwest::Error::without_url)?;
    Ok(response.status())
}

/// A Qdrant URL for a log line: scheme, host, port and path without userinfo, query or
/// fragment, or `<redacted Qdrant URL>` when the value is not an `http` or `https` URL with a host.
pub fn display_url(url: &str) -> String {
    const REDACTED: &str = "<redacted Qdrant URL>";
    // Without `://` the parser may read the value as an opaque URL whose path holds userinfo.
    if !url.contains("://") {
        return REDACTED.to_owned();
    }
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return REDACTED.to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || parsed.set_username("").is_err()
        || parsed.set_password(None).is_err()
    {
        return REDACTED.to_owned();
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

#[cfg(test)]
mod tests;
