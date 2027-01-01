//! Dormant agent run detail and display-name routes.

use std::path::Path;

use axum::{
    body::Body,
    http::{HeaderValue, Method, Response, StatusCode, header::CONTENT_TYPE},
};
use chrono::Utc;
use gobby_core::{
    postgres_pool::{Pool, Transaction, TransactionError},
    route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    run_list_route::{LISTED, projection_with_timestamp_format, respond},
    run_sandbox_record::{LISTING_READ_BUDGET_BYTES, sandbox_detail_record},
    runs::RunReadError,
};

pub(crate) const DETAIL: RouteClaim = claim("/api/agents/runs/{}");
pub(crate) const NAME: RouteClaim = claim("/api/agents/runs/{}/name");

const fn claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Template(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RunRoute<'a> {
    Detail(&'a str),
    Name(&'a str),
}

impl<'a> RunRoute<'a> {
    pub(crate) fn from_path(path: &'a str) -> Option<Self> {
        let suffix = path.strip_prefix("/api/agents/runs/")?;
        match suffix.split_once('/') {
            Some((run_id, "name")) if !run_id.is_empty() => Some(Self::Name(run_id)),
            None if !suffix.is_empty() => Some(Self::Detail(suffix)),
            _ => None,
        }
    }

    pub(crate) async fn serve(self, pool: &Pool, home: &Path) -> Response<Body> {
        let (Self::Name(reference) | Self::Detail(reference)) = self;
        let missing = || {
            respond((
                StatusCode::NOT_FOUND,
                json!({
                    "detail": format!("Agent run '{reference}' not found"),
                }),
            ))
        };
        let Ok(id) = Uuid::parse_str(reference) else {
            return self.internal_error();
        };
        let run: Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> = match self {
            Self::Name(_) => pool
                .read_snapshot(async |tx| display_names(tx, id).await)
                .await
                .map_err(Into::into),
            Self::Detail(_) => detail(pool, home, id).await,
        };
        match run {
            Ok(Some(run)) => respond((StatusCode::OK, json!({"status": "success", "run": run}))),
            Ok(None) => missing(),
            Err(error) => {
                tracing::warn!(%error, "agent run read failed");
                self.internal_error()
            }
        }
    }

    fn internal_error(self) -> Response<Body> {
        match self {
            Self::Detail(_) => respond((
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Internal server error"}),
            )),
            Self::Name(_) => {
                let mut response = Response::new(Body::from("Internal Server Error"));
                *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                response
            }
        }
    }
}

async fn display_names(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Value>, RunReadError> {
    let row = tx.query_opt(
        "SELECT jsonb_build_object('run_id', id, 'agent_name', agent_name, 'workflow_name', workflow_name)
         FROM agent_runs WHERE id = $1",
        &[&id],
    ).await?;
    row.map(|row| {
        row.try_get(0)
            .map_err(TransactionError::from)
            .map_err(RunReadError::from)
    })
    .transpose()
}

async fn detail(
    pool: &Pool,
    home: &Path,
    id: Uuid,
) -> Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> {
    let Some((mut run, usage)) = pool
        .read_snapshot(async |tx| read_run(tx, id).await)
        .await?
    else {
        return Ok(None);
    };
    if let (Value::Object(run), Some(Value::Object(usage))) = (&mut run, usage) {
        run.extend(usage);
    }
    if let Some(Value::Object(variables)) = run
        .get_mut("resume_metadata_json")
        .and_then(|metadata| metadata.get_mut("initial_variables"))
    {
        variables.remove("prompt");
    }
    let home = home.to_path_buf();
    let run = tokio::task::spawn_blocking(move || {
        run["sandbox"] = with_sandbox_events(&run, &home);
        run
    })
    .await?;
    Ok(Some(run))
}

/// The public Python run projection and separate HTTP-only child usage enrichment.
pub async fn read_run(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<(Value, Option<Value>)>, RunReadError> {
    Ok(read_runs(tx, &[id])
        .await?
        .pop()
        .map(|(_, run, usage)| (run, usage)))
}

/// Project a set of run rows in the caller's snapshot. The caller owns their ordering.
pub async fn read_runs(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<Vec<(Uuid, Value, Option<Value>)>, RunReadError> {
    let query = format!(
        "WITH listed AS ({LISTED})
         SELECT listed.*, jsonb_build_object(
             'prompt', ar.prompt, 'result', ar.result, 'error', ar.error,
             'resume_metadata_json', ar.resume_metadata_json,
             'continuation_prompt', ar.continuation_prompt)
         FROM listed JOIN agent_runs ar ON ar.id = listed.id"
    );
    let now = Utc::now();
    tx.query(&query, &[&ids])
        .await?
        .iter()
        .map(|row| {
            let mut run = projection_with_timestamp_format(row, now, false)?;
            let fields: Value = row.try_get(16).map_err(TransactionError::from)?;
            if let (Value::Object(run), Value::Object(fields)) = (&mut run, fields) {
                run.extend(fields);
            }
            Ok((
                row.try_get(0).map_err(TransactionError::from)?,
                run,
                row.try_get(8).map_err(TransactionError::from)?,
            ))
        })
        .collect()
}

/// Resolve diagnostic metadata off the async executor.
pub fn with_sandbox(run: &Value, home: &Path) -> Value {
    let mut budget = LISTING_READ_BUDGET_BYTES;
    sandbox_detail_record(
        run["resume_metadata_json"].get("sandbox"),
        home,
        &mut budget,
        false,
    )
}

/// Resolve diagnostic metadata and bounded event bodies off the async executor.
pub fn with_sandbox_events(run: &Value, home: &Path) -> Value {
    let mut value = with_sandbox(run, home);
    if value.is_object() {
        value["violations"] = json!(crate::run_sandbox_record::recent_events(
            &run["resume_metadata_json"]["sandbox"],
            home,
        ));
    }
    value
}
