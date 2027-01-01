use std::path::Path;

use axum::body::{Body, to_bytes};
use axum::http::{StatusCode, request::Parts};
use gobby_core::admission::{Caller, query_pairs};
use serde_json::{Value, json};
use uuid::Uuid;

use super::admission::{MERGE_ABORT, MERGE_APPLY, MERGE_PENDING, MERGE_RESOLVE, MERGE_START};
use super::resolve::Checkouts;
use crate::merge::operator::{self, Access, Scope};

pub(super) async fn serve(
    checkouts: &Checkouts,
    machine: Uuid,
    caller: &Caller,
    parts: &Parts,
    body: Body,
) -> (StatusCode, Value) {
    let path = parts.uri.path();
    let access = match caller {
        Caller::ApiKey {
            user_id,
            machine_id,
            ..
        } if Uuid::parse_str(machine_id).ok() == Some(machine) => match Uuid::parse_str(user_id) {
            Ok(user) => Access::ApiKey(user),
            Err(_) => return refused(),
        },
        Caller::BreakGlass => Access::BreakGlass,
        _ => return refused(),
    };
    let input = if path == MERGE_PENDING {
        Value::Object(
            query_pairs(parts.uri.query().unwrap_or_default())
                .into_iter()
                .map(|(key, value)| (key, Value::String(value)))
                .collect(),
        )
    } else {
        let Ok(bytes) = to_bytes(body, 16 * 1024).await else {
            return bad_request("Invalid merge request body");
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => value,
            _ => return bad_request("Invalid merge request body"),
        }
    };
    let Some(project) = input["project_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return bad_request("A valid project_id is required");
    };
    let Some(cwd) = input["cwd"]
        .as_str()
        .filter(|cwd| Path::new(cwd).is_absolute())
    else {
        return bad_request("An absolute checkout path is required");
    };
    let scope = Scope {
        machine,
        project,
        access,
    };
    let pool = &checkouts.pool;
    let checkout = match operator::locate(pool, scope, Path::new(cwd)).await {
        Ok(Some(checkout)) => checkout,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                json!({"detail": "Registered checkout not found"}),
            );
        }
        Err(_) => return unavailable(),
    };
    let result = match path {
        MERGE_PENDING => checkout.pending(pool).await,
        MERGE_START => {
            let (Some(source), Some(target), Some(strategy)) = (
                argument(&input, "source_branch"),
                argument(&input, "target_branch"),
                argument(&input, "strategy"),
            ) else {
                return bad_request("Source, target and strategy are required");
            };
            if !matches!(strategy, "auto" | "ai-only" | "human") {
                return bad_request("Invalid merge strategy");
            }
            checkout.start(pool, source, target, strategy).await
        }
        MERGE_RESOLVE => {
            let (Some(file), Some(strategy)) =
                (argument(&input, "file_path"), argument(&input, "strategy"))
            else {
                return bad_request("File path and strategy are required");
            };
            if !matches!(strategy, "ai" | "human") {
                return bad_request("Invalid conflict resolution strategy");
            }
            checkout
                .resolve(
                    pool,
                    file,
                    strategy,
                    #[cfg(unix)]
                    checkouts
                        .merge_resolver
                        .as_ref()
                        .and_then(|slot| slot.get())
                        .map(std::sync::Arc::as_ref),
                )
                .await
        }
        MERGE_APPLY => checkout.apply(pool).await,
        MERGE_ABORT => checkout.abort(pool).await,
        _ => return (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
    };
    match result {
        Ok(value) => (StatusCode::OK, value),
        Err(operator::Error::Refused) => refused(),
        #[cfg(unix)]
        Err(operator::Error::Unsettled) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Merge checkout outcome needs reconciliation. Retry the same command.",
                "state": "reconciliation_required"}),
        ),
        Err(_) => unavailable(),
    }
}

fn argument<'a>(input: &'a Value, name: &str) -> Option<&'a str> {
    input[name]
        .as_str()
        .filter(|text| !text.is_empty() && !text.contains('\0'))
}

fn bad_request(detail: &str) -> (StatusCode, Value) {
    (StatusCode::BAD_REQUEST, json!({"detail": detail}))
}

fn refused() -> (StatusCode, Value) {
    (
        StatusCode::FORBIDDEN,
        json!({"detail": "Merge operator authority refused"}),
    )
}

fn unavailable() -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Merge storage unavailable"}),
    )
}
