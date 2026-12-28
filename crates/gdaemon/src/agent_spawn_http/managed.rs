use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{FenceCapture, Transaction};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;

use crate::agent_spawn::{SpawnError, SpawnSlot};

use super::{Failure, Input, RouteContext, store};

const STARTUP_UNCONFIRMED: &str =
    "Agent startup could not be confirmed. Please check the run before retrying.";

pub(super) async fn spawn(
    ctx: &RouteContext<'_>,
    task: &store::Task,
    mut input: Input,
) -> Result<Value, Failure> {
    let host = ctx
        .family
        .extension::<SpawnSlot>()
        .and_then(|slot| slot.borrow().clone())
        .ok_or_else(|| Failure::bad("Agent runner unavailable"))?;
    let local = store::local_machine(ctx)?;
    if let Some(preamble) = store::preamble(ctx.pool, &input.args.agent, Some(task.project)).await?
    {
        input.args.prompt = format!("{preamble}\n\n---\n\n{}", input.args.prompt);
    }
    external_write_paths(input.args.extra_write_paths.as_deref().unwrap_or_default()).await?;
    let launcher = launcher(ctx, local, task.project, input.args.machine.as_deref()).await?;
    let caller = match ctx.caller {
        Caller::Browser { .. } => ToolCaller::Browser {
            user_id: launcher.owner.to_string(),
        },
        _ => ToolCaller::ApiKey {
            user_id: launcher.owner.to_string(),
        },
    };
    let session = launcher.session.to_string();
    let tool_context = ToolContext {
        caller: Some(caller),
        project_id: Some(task.project.to_string()),
        session_id: Some(session.clone()),
        machine_id: Some(local.to_string()),
        ..ToolContext::default()
    };
    input.args.parent_session_id = Some(session);
    input.args.task_id = Some(task.id.to_string());
    input.args.machine = Some(launcher.target.to_string());
    ctx.verify_write().await?;
    let reply = host
        .spawn(&tool_context, input.args)
        .await
        .map_err(|error| match error {
            SpawnError::Unavailable => Failure::lease(),
            SpawnError::Failed if FenceCapture::current_refused() => Failure::lease(),
            SpawnError::Failed => Failure::internal(),
        })?;
    if reply["success"] != true {
        if reply["error_code"] == "spawn_in_doubt" {
            let mut failure = Failure::routed(STARTUP_UNCONFIRMED, "spawn_in_doubt");
            failure.status = axum::http::StatusCode::SERVICE_UNAVAILABLE;
            failure.body["run_id"] = reply["run_id"].clone();
            failure.body["terminal_id"] = reply["terminal_id"].clone();
            return Err(failure);
        }
        let error = reply["error"].as_str().unwrap_or("Unknown spawn error");
        return match reply["error_code"].as_str() {
            Some(code) => {
                let mut failure = Failure::routed(error, code);
                if !reply["stage"].is_null() {
                    failure.body["stage"] = reply["stage"].clone();
                }
                Err(failure)
            }
            None => Err(Failure::bad(error)),
        };
    }
    let local_launch = reply["status"] == "starting";
    let mut projected = Map::from_iter([
        ("success".to_owned(), json!(true)),
        ("claim".to_owned(), reply["claim"].clone()),
        ("run_id".to_owned(), reply["run_id"].clone()),
        (
            "child_session_id".to_owned(),
            reply["child_session_id"].clone(),
        ),
    ]);
    if local_launch {
        let run = reply["run_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(Failure::internal)?;
        let pid = wait_for_start(ctx, run).await.map_err(|failure| {
            let mut failure = if failure.status == axum::http::StatusCode::BAD_REQUEST {
                failure
            } else {
                startup_unconfirmed()
            };
            failure.body["run_id"] = reply["run_id"].clone();
            failure.body["child_session_id"] = reply["child_session_id"].clone();
            failure
        })?;
        if let Some(pid) = pid {
            projected.insert("pid".into(), json!(pid));
        }
        for key in [
            "checkout_mode",
            "branch_name",
            "message",
            "reasoning",
            "external_write_grant",
        ] {
            if let Some(value) = reply.get(key).filter(|value| !value.is_null()) {
                projected.insert(key.into(), value.clone());
            }
        }
    }
    ctx.task_updated(&input.task_ref).await;
    Ok(Value::Object(projected))
}

async fn external_write_paths(paths: &[String]) -> Result<(), Failure> {
    if paths.is_empty() {
        return Ok(());
    }
    for path in paths {
        tokio::fs::canonicalize(path)
            .await
            .map_err(|_| Failure::bad("Could not resolve an external write root"))?;
    }
    // Admitted HTTP credentials are unbound. A launcher created for the request cannot
    // establish external write authority on the caller's behalf.
    Err(Failure::bad(
        "External write paths require an authorized grant",
    ))
}

struct Launcher {
    session: Uuid,
    target: Uuid,
    owner: Uuid,
}

async fn machine(tx: &Transaction<'_>, reference: &str) -> Result<(Uuid, Uuid), Failure> {
    let uuid = reference.parse::<Uuid>().ok();
    let rows = tx.query(
        "SELECT id, owner_user_id FROM machines WHERE id = $1 OR hostname = $2 ORDER BY id LIMIT 2",
        &[&uuid, &reference],
    ).await?;
    let [row] = rows.as_slice() else {
        return Err(Failure::routed(
            "Launch machine was not found or is ambiguous",
            "machine_not_found",
        ));
    };
    let owner = row
        .try_get::<_, Option<Uuid>>(1)?
        .ok_or_else(machine_not_owned)?;
    Ok((row.try_get(0)?, owner))
}

fn machine_not_owned() -> Failure {
    Failure::routed(
        "Target and origin have different owners",
        "machine_not_owned",
    )
}

async fn launcher(
    ctx: &RouteContext<'_>,
    local: Uuid,
    project: Uuid,
    target: Option<&str>,
) -> Result<Launcher, Failure> {
    ctx.pool.fenced_transaction(None, async |tx| {
        ctx.lease()?;
        let owner: Uuid = tx.query_opt("SELECT owner_user_id FROM machines WHERE id = $1 FOR NO KEY UPDATE", &[&local]).await?
            .map(|row| row.try_get::<_, Option<Uuid>>(0)).transpose()?.flatten().ok_or_else(machine_not_owned)?;
        if !ctx.owns_machine(owner) {
            return Err(machine_not_owned());
        }
        if let Some(origin) = ctx.origin {
            let (_, origin_owner) = machine(tx, &origin.to_string()).await?;
            if owner != origin_owner {
                return Err(machine_not_owned());
            }
        }
        let target = if let Some(reference) = target {
            let (target, target_owner) = machine(tx, reference).await?;
            if owner != target_owner {
                return Err(machine_not_owned());
            }
            target
        } else {
            local
        };
        if target == local && tx.query_opt(
            "SELECT 1 FROM project_checkouts WHERE project_id = $1 AND machine_id = $2",
            &[&project, &local],
        ).await?.is_none() {
            return Err(Failure::bad("checkout_unresolved: no local project checkout"));
        }

        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended('web-launcher:' || $1::uuid::text || ':' || $2::uuid::text, 0))",
            &[&project, &local],
        ).await?;
        ctx.lease()?;
        let session = if let Some(row) = tx.query_opt(
            "SELECT id FROM sessions WHERE project_id = $1 AND machine_id = $2
             AND source = 'web_launcher' AND status = 'active' AND agent_run_id IS NULL
             AND parent_session_id IS NULL AND COALESCE(agent_depth, 0) = 0
             ORDER BY updated_at DESC, id LIMIT 1 FOR UPDATE",
            &[&project, &local],
        ).await? {
            let id: Uuid = row.try_get(0)?;
            ctx.lease()?;
            tx.execute("UPDATE sessions SET updated_at = now() WHERE id = $1", &[&id]).await?;
            id
        } else {
            let external = format!("web_launcher-{project}-{}", Uuid::new_v4());
            store::register(tx, &external, "web_launcher", project, local).await?
        };
        ctx.lease()?;
        Ok(Launcher { session, target, owner })
    }).await
}

async fn wait_for_start(ctx: &RouteContext<'_>, run: Uuid) -> Result<Option<i32>, Failure> {
    let deadline = Instant::now() + Duration::from_secs(30);
    timeout_at(deadline, async {
        loop {
            ctx.lease()?;
            let row = {
                let db = ctx.pool.get().await.map_err(|_| Failure::internal())?;
                db.query_opt("SELECT status, pid FROM agent_runs WHERE id = $1", &[&run])
                    .await?
            }
            .ok_or_else(Failure::internal)?;
            match row.try_get::<_, &str>(0)? {
                "running" | "success" => return Ok(row.try_get(1)?),
                "pending" | "starting" | "queued" => sleep(Duration::from_millis(25)).await,
                "error" | "timeout" | "cancelled" => {
                    return Err(Failure::bad("Agent launch failed before startup"));
                }
                _ => return Err(Failure::internal()),
            }
        }
    })
    .await
    .map_err(|_| startup_unconfirmed())?
}

fn startup_unconfirmed() -> Failure {
    Failure::detail(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        STARTUP_UNCONFIRMED,
    )
}
