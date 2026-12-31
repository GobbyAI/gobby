use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use gobby_code::node::hub::job_prune::{self, GlobalPruneOutcome, PruneEntry, PruneHub};
use gobby_core::config::{
    DaemonServedConfig, FalkorConfig, INDEXING_EXTRA_EXCLUDES_KEY, INDEXING_RESPECT_GITIGNORE_KEY,
    IndexingConfig, QdrantConfig, resolve_indexing_config_from_source, resolve_qdrant_config,
};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::PoolError;
use gobby_runtime::active_credentials::ActiveCredentials;
use gobby_runtime::config::ActiveState;
use serde_json::{Map, Value, json};

use super::graph::falkor_config;
use super::invalidate::{request_body, validation_errors};
use super::search::{active_flag, read_hub_identity};
use super::{detail, json_response};

const RETENTION_KEY: &str = "code_index.content_retention_days";
const DEFAULT_RETENTION_DAYS: u32 = 1;
const QDRANT_API_KEY: &str = "databases.qdrant.api_key";

pub(super) async fn serve(context: &FamilyContext, request: Request) -> Response {
    match run(context, request).await {
        Ok(outcome) => json_response(StatusCode::OK, &outcome),
        Err(response) => *response,
    }
}

async fn run(
    context: &FamilyContext,
    request: Request,
) -> Result<GlobalPruneOutcome, Box<Response>> {
    let input = PruneRequest::parse(request_body(request).await?)?;
    let prepared = prepare_prune(context, input.retention_days)
        .await?
        .ok_or_else(unavailable)?;
    let home = context.home().to_path_buf();

    // A prune may outlive the request and must not hold up Tokio runtime shutdown.
    let (finished, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("code-index-prune".into())
        .spawn(move || {
            let result = (|| {
                let (machine_id, database_url) = read_hub_identity(&home).map_err(|_| failed())?;
                let retention = prepared.retention;
                let hub = prepared.hub(&machine_id);
                job_prune::prune_all(
                    &database_url,
                    &hub,
                    retention,
                    PruneEntry::Wait,
                    input.force,
                )
                .map_err(|error| {
                    if error.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
                    }) {
                        detail(StatusCode::GATEWAY_TIMEOUT, "Code index prune timed out")
                    } else {
                        failed()
                    }
                })?
                .ok_or_else(failed)
            })();
            let _ = finished.send(result);
        })
        .map_err(|_| failed())?;
    result.await.map_err(|_| failed())?
}

pub(crate) struct PreparedPrune {
    pub(crate) retention: u32,
    falkor: Option<FalkorConfig>,
    qdrant: Option<QdrantConfig>,
    indexing: IndexingConfig,
}

impl PreparedPrune {
    pub(crate) fn hub(self, machine_id: &str) -> PruneHub<'_> {
        PruneHub {
            machine_id,
            falkor: self.falkor,
            qdrant: self.qdrant,
            indexing: self.indexing,
        }
    }
}

pub(crate) async fn prepare_prune(
    context: &FamilyContext,
    retention_days: Option<u64>,
) -> Result<Option<PreparedPrune>, Box<Response>> {
    let pool = context.serve_pool().ok_or_else(unavailable)?;
    let active = gobby_runtime::config::active_state(&pool, &deployment_token(context.home()))
        .await
        .map_err(|error| {
            if error.is::<PoolError>() {
                unavailable()
            } else {
                failed()
            }
        })?
        .ok_or_else(unavailable)?;
    let values = &active.document.active_values;
    if !active_flag(values, "code_index.enabled").map_err(|_| failed())? {
        return Ok(None);
    }
    let retention = match retention_days {
        Some(days) => i32::try_from(days)
            .map_err(|_| detail(StatusCode::BAD_REQUEST, "GC retention days exceed i32"))?
            as u32,
        None => configured_retention(values)?,
    };
    let falkor = falkor_config(context, pool, &active)
        .await
        .map_err(|_| unavailable())?;
    let mut source = served(
        &active,
        &[INDEXING_EXTRA_EXCLUDES_KEY, INDEXING_RESPECT_GITIGNORE_KEY],
    );
    let indexing = resolve_indexing_config_from_source(&mut source).map_err(|_| failed())?;
    let qdrant = qdrant_config(context, &active).await?;
    Ok(Some(PreparedPrune {
        retention,
        falkor,
        qdrant,
        indexing,
    }))
}

/// The published non-null values of `keys`, as a configuration source.
fn served(active: &ActiveState, keys: &[&str]) -> DaemonServedConfig {
    let values = &active.document.active_values;
    DaemonServedConfig::new(
        active.revision,
        keys.iter()
            .filter_map(|key| {
                let value = values.get(*key).filter(|value| !value.is_null())?;
                Some((
                    (*key).to_owned(),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                ))
            })
            .collect(),
    )
}

/// The published Qdrant store with its key opened, `None` when none is configured. A
/// configured key that does not open is refused, never sent as a keyless request.
pub(crate) async fn qdrant_config(
    context: &FamilyContext,
    active: &ActiveState,
) -> Result<Option<QdrantConfig>, Box<Response>> {
    let mut source = served(active, &["databases.qdrant.url", QDRANT_API_KEY]);
    let mut qdrant = resolve_qdrant_config(&mut source);
    if let Some(config) = &mut qdrant
        && config.api_key.is_none()
        && active
            .document
            .active_values
            .get(QDRANT_API_KEY)
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    {
        let key = stored_qdrant_key(context, active.revision).await;
        config.api_key = Some(key.ok_or_else(unavailable)?);
    }
    Ok(qdrant)
}

/// The Qdrant key sealed in the configuration its caller read, while that one is still active.
async fn stored_qdrant_key(context: &FamilyContext, revision: i64) -> Option<String> {
    context
        .extension::<ActiveCredentials>()?
        .resolve(revision, &[QDRANT_API_KEY])
        .await
        .ok()?
        .remove(QDRANT_API_KEY)?
        .filter(|key| !key.is_empty())
}

fn configured_retention(values: &Map<String, Value>) -> Result<u32, Box<Response>> {
    match values.get(RETENTION_KEY) {
        None => Ok(DEFAULT_RETENTION_DAYS),
        Some(value) => value
            .as_i64()
            .and_then(|days| i32::try_from(days).ok())
            .filter(|days| *days > 0)
            .map(|days| days as u32)
            .ok_or_else(failed),
    }
}

#[derive(Default)]
struct PruneRequest {
    force: bool,
    retention_days: Option<u64>,
}

impl PruneRequest {
    fn parse(body: Value) -> Result<Self, Box<Response>> {
        if body.is_null() {
            return Ok(Self::default());
        }
        let Some(fields) = body.as_object() else {
            return Err(validation_errors(vec![json!({
                "type": "model_attributes_type", "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": body,
            })]));
        };
        let mut errors = Vec::new();
        let force = match fields.get("force").map(parse_force).transpose() {
            Ok(force) => force.unwrap_or_default(),
            Err(error) => {
                errors.push(error);
                false
            }
        };
        let retention_days = match fields
            .get("retention_days")
            .filter(|value| !value.is_null())
            .map(parse_days)
            .transpose()
        {
            Ok(days) => days,
            Err(error) => {
                errors.push(error);
                None
            }
        };
        if errors.is_empty() {
            Ok(Self {
                force,
                retention_days,
            })
        } else {
            Err(validation_errors(errors))
        }
    }
}

fn parse_force(input: &Value) -> Result<bool, Value> {
    let parsed = if let Some(value) = input.as_bool() {
        return Ok(value);
    } else if let Some(value) = input.as_str() {
        match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "on" | "yes" | "y" => return Ok(true),
            "0" | "false" | "f" | "off" | "no" | "n" => return Ok(false),
            _ => "bool_parsing",
        }
    } else if let Some(value) = input.as_f64() {
        if value == 0.0 || value == 1.0 {
            return Ok(value == 1.0);
        }
        if value.fract() == 0.0 {
            "bool_parsing"
        } else {
            "bool_type"
        }
    } else {
        "bool_type"
    };
    let message = if parsed == "bool_parsing" {
        "Input should be a valid boolean, unable to interpret input"
    } else {
        "Input should be a valid boolean"
    };
    Err(json!({"type": parsed, "loc": ["body", "force"], "msg": message, "input": input}))
}

fn parse_days(input: &Value) -> Result<u64, Value> {
    let number = if let Some(value) = input.as_bool() {
        Some(i128::from(value))
    } else if let Some(value) = input.as_u64() {
        Some(i128::from(value))
    } else if let Some(value) = input.as_i64() {
        Some(i128::from(value))
    } else if let Some(value) = input.as_f64() {
        if value.fract() != 0.0 {
            return Err(retention_error(
                "int_from_float",
                "Input should be a valid integer, got a number with a fractional part",
                input,
            ));
        }
        Some(value as i128)
    } else if let Some(value) = input.as_str() {
        let value = value.trim();
        value.parse().ok().or_else(|| {
            let (whole, fraction) = value.split_once('.')?;
            if !fraction.is_empty() && fraction.bytes().all(|digit| digit == b'0') {
                whole.parse().ok()
            } else {
                None
            }
        })
    } else {
        return Err(retention_error(
            "int_type",
            "Input should be a valid integer",
            input,
        ));
    };
    let number = number.ok_or_else(|| {
        retention_error(
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
            input,
        )
    })?;
    if number < 1 {
        return Err(
            json!({"type": "greater_than_equal", "loc": ["body", "retention_days"],
            "msg": "Input should be greater than or equal to 1", "input": input, "ctx": {"ge": 1}}),
        );
    }
    // Keep large valid JSON integers distinguishable from an invalid body for the handler's 400.
    Ok(u64::try_from(number).unwrap_or(u64::MAX))
}

fn retention_error(kind: &str, message: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": ["body", "retention_days"], "msg": message, "input": input})
}

fn unavailable() -> Box<Response> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Code index pruner not available",
    )
}

fn failed() -> Box<Response> {
    tracing::error!("code-index prune worker could not complete");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Code index prune failed")
}
