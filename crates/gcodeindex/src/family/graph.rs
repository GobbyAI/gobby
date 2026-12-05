use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gobby_code::node::hub::graph_views::{self, BlastTarget, GraphPayload, GraphView};
use gobby_code::node::{NodeScope, hub::HubScope};
use gobby_core::config::{DaemonServedConfig, FalkorConfig, resolve_falkordb_config};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::config::{self, ActiveState};
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};

use super::search::{active_flag, integer_text, read_hub_identity};
use super::{detail, graph_failure};

pub(super) enum Input {
    Overview,
    File(String),
    Neighbors(String),
    BlastRadius,
}

pub(super) async fn serve(context: &FamilyContext, query: Option<&str>, input: Input) -> Response {
    match read(context, query.unwrap_or_default(), input).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => *response,
    }
}

async fn read(
    context: &FamilyContext,
    query: &str,
    input: Input,
) -> Result<GraphPayload, Box<Response>> {
    if matches!(&input, Input::Neighbors(id) if id.contains('/')) {
        return Err(detail(StatusCode::NOT_FOUND, "Not Found"));
    }
    let args = GraphArgs::parse(query, &input)?;
    let (pool, active) = graph_state(context, "Code graph not available").await?;
    if matches!(input, Input::BlastRadius) && args.symbol_id.is_some() == args.file_path.is_some() {
        return Err(detail(
            StatusCode::BAD_REQUEST,
            "Provide exactly one of symbol_id or file_path",
        ));
    }
    let (hub, scope) = graph_project(context, &pool, &active, args.project_id.as_deref()).await?;
    args.validate(&input)?;
    let falkor = falkor_config(context, pool, &active).await?;
    tokio::task::spawn_blocking(move || {
        graph_views::read(&hub, &scope, falkor, args.view(&input)?)
            .map_err(|_| graph_failure("read graph view"))
    })
    .await
    .map_err(|_| graph_failure("join graph worker"))?
}

pub(super) async fn graph_state(
    context: &FamilyContext,
    unavailable_message: &str,
) -> Result<(Arc<Pool>, ActiveState), Box<Response>> {
    let unavailable = || detail(StatusCode::SERVICE_UNAVAILABLE, unavailable_message);
    let pool = context.serve_pool().ok_or_else(unavailable)?;
    let active = config::active_state(&pool, &deployment_token(context.home()))
        .await
        .map_err(|_| graph_failure("read published configuration"))?
        .ok_or_else(unavailable)?;
    if !active_flag(&active.document.active_values, "code_index.enabled").map_err(graph_failure)? {
        return Err(unavailable());
    }
    Ok((pool, active))
}

pub(super) async fn graph_project(
    context: &FamilyContext,
    pool: &Pool,
    active: &ActiveState,
    project_id: Option<&str>,
) -> Result<(HubScope, NodeScope), Box<Response>> {
    let project_id = project_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| detail(StatusCode::BAD_REQUEST, "project_id is required"))?;
    if !active_flag(&active.document.active_values, "code_index.graph_enabled")
        .map_err(graph_failure)?
    {
        return Err(detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Code graph not available",
        ));
    }

    let home = context.home().to_path_buf();
    let (machine_id, database_url) = tokio::task::spawn_blocking(move || read_hub_identity(&home))
        .await
        .map_err(|_| graph_failure("join hub identity reader"))?
        .map_err(graph_failure)?;
    let client = pool
        .get()
        .await
        .map_err(|_| graph_failure("get serve connection"))?;
    let row = client
        .query_opt(
            "SELECT project_id::text, root_path FROM code_indexed_project_states
             WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
            &[&machine_id, &project_id],
        )
        .await
        .map_err(|_| graph_failure("read hub project selector"))?;
    drop(client);
    let missing = || {
        detail(
            StatusCode::NOT_FOUND,
            &format!("Code index project not found: {project_id}"),
        )
    };
    let row = row.ok_or_else(missing)?;
    let root = row
        .try_get::<_, Option<String>>(1)
        .map_err(|_| graph_failure("read hub project root"))?
        .filter(|root| !root.is_empty())
        .ok_or_else(missing)?;
    let hub = HubScope {
        machine_id,
        database_url,
        project_id: row
            .try_get(0)
            .map_err(|_| graph_failure("read hub project id"))?,
        overlay_project_id: None,
    };
    let scope = NodeScope {
        root,
        parent_root: None,
    };

    Ok((hub, scope))
}

pub(super) async fn falkor_config(
    context: &FamilyContext,
    pool: Arc<Pool>,
    active: &ActiveState,
) -> Result<Option<FalkorConfig>, Box<Response>> {
    const HOST: &str = "databases.falkordb.host";
    const PORT: &str = "databases.falkordb.port";
    const PASSWORD: &str = "databases.falkordb.password";
    let values = &active.document.active_values;
    let settings: BTreeMap<_, _> = [HOST, PORT]
        .into_iter()
        .filter_map(|key| {
            let value = values.get(key)?;
            let value = value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_u64().map(|value| value.to_string()))?;
            Some((key.to_owned(), value))
        })
        .collect();
    let mut source = DaemonServedConfig::new(active.revision, settings);
    let Some(mut falkor) = resolve_falkordb_config(&mut source) else {
        return Ok(None);
    };
    if let Some(value) = values.get(PASSWORD).filter(|value| !value.is_null()) {
        let password = value
            .as_str()
            .ok_or_else(|| graph_failure("decode Falkor credentials"))?;
        falkor.password = if let Some(name) = password.strip_prefix("$secret:") {
            Some(
                SecretStore::new(pool, context.home().to_path_buf())
                    .secret(name)
                    .await
                    .map_err(|_| graph_failure("open Falkor credentials"))?
                    .ok_or_else(|| graph_failure("resolve Falkor credentials"))?,
            )
        } else {
            Some(password.to_owned())
        };
    }
    Ok(Some(falkor))
}

struct GraphArgs {
    project_id: Option<String>,
    file_path: Option<String>,
    symbol_id: Option<String>,
    depth: Option<usize>,
    limit: Option<usize>,
}

impl GraphArgs {
    fn parse(query: &str, input: &Input) -> Result<Self, Box<Response>> {
        let mut fields: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
        let mut errors = Vec::new();
        let depth = if matches!(input, Input::BlastRadius) {
            integer("depth", fields.remove("depth").as_deref(), 3, &mut errors)
        } else {
            None
        };
        let limit = match input {
            Input::Overview => 200,
            Input::Neighbors(_) => 50,
            Input::BlastRadius => 100,
            Input::File(_) => 0,
        };
        let limit = if matches!(input, Input::File(_)) {
            None
        } else {
            integer(
                "limit",
                fields.remove("limit").as_deref(),
                limit,
                &mut errors,
            )
        };
        if !errors.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": errors})),
            )
                .into_response()
                .into());
        }
        let mut field = |key| {
            fields
                .remove(key)
                .filter(|value| !value.is_empty())
                .map(|value| value.into_owned())
        };
        Ok(Self {
            project_id: field("project_id"),
            file_path: field("file_path"),
            symbol_id: field("symbol_id"),
            depth,
            limit,
        })
    }

    fn validate(&self, input: &Input) -> Result<(), Box<Response>> {
        match input {
            Input::File(path) => validate_value("file_path", path),
            Input::Neighbors(id) => validate_value("symbol_id", id),
            Input::BlastRadius => {
                if let Some(path) = &self.file_path {
                    validate_value("file_path", path)?;
                }
                if let Some(id) = &self.symbol_id {
                    validate_value("symbol_id", id)?;
                }
                Ok(())
            }
            Input::Overview => Ok(()),
        }
    }

    fn view<'a>(&'a self, input: &'a Input) -> Result<GraphView<'a>, Box<Response>> {
        let limit = || self.limit.ok_or_else(|| graph_failure("graph limit"));
        Ok(match input {
            Input::Overview => GraphView::Overview { limit: limit()? },
            Input::File(path) => GraphView::File(path),
            Input::Neighbors(symbol_id) => GraphView::Neighbors {
                symbol_id,
                limit: limit()?,
            },
            Input::BlastRadius => GraphView::BlastRadius {
                target: match (&self.file_path, &self.symbol_id) {
                    (Some(path), None) => BlastTarget::File(path),
                    (None, Some(id)) => BlastTarget::Symbol(id),
                    _ => return Err(graph_failure("resolve blast radius target")),
                },
                depth: self.depth.ok_or_else(|| graph_failure("graph depth"))?,
                limit: limit()?,
            },
        })
    }
}

fn integer(
    name: &str,
    raw: Option<&str>,
    default: usize,
    errors: &mut Vec<Value>,
) -> Option<usize> {
    let Some(raw) = raw else { return Some(default) };
    match integer_text(raw) {
        Some(integer) => integer.parse().ok(),
        None => {
            errors.push(json!({
                "type": "int_parsing", "loc": ["query", name],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": raw,
            }));
            None
        }
    }
}

pub(super) fn validate_value(name: &str, value: &str) -> Result<(), Box<Response>> {
    let drive_root = matches!(value.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic());
    let unc_share = value.strip_prefix("\\\\").is_some_and(|rest| {
        let mut parts = rest.split(['/', '\\']);
        matches!((parts.next(), parts.next()), (Some(host), Some(share)) if !host.is_empty() && !share.is_empty())
    });
    let reason = if value.starts_with('/') || drive_root || unc_share {
        "value must not be an absolute path"
    } else if value.split(['/', '\\']).any(|part| part == "..") {
        "value must not contain '..' segments"
    } else {
        return Ok(());
    };
    Err(detail(
        StatusCode::BAD_REQUEST,
        &format!("Invalid {name}: {reason}"),
    ))
}
