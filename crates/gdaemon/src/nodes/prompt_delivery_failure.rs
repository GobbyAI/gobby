//! Dormant hub handling of remote initial prompt-delivery failures.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::remote_stop::{
    mark_prompt_retry_in, prompt_failure_candidates_in, prompt_failure_recovery_in,
    prompt_failure_stop_pending_in, record_prompt_revoked_in, record_terminal_stopped_in,
};
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::termination::{
    RemotePromptFailure, RemotePromptFailureOutcome, settle_remote_prompt_delivery_failure,
};
use gobby_core::admission::{self, Admission, Caller, json_text, py_strip};
use gobby_core::degradation::redact_terminal_output;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::write_fence::StaleAuthority;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{Terminal, get_for_update};
use http_body_util::BodyExt;
use serde_json::{json, value::RawValue};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use super::HubNodes;
use super::{internal_api, remote_reconcile::fence_stop_epoch};
use crate::completion_delivery::{COUNT_PENDING_SUBSCRIBERS, RevokeRun};
use crate::node_commands::{
    CONTRACT_VERSION, CancelSignal, CommandFrame, CommandTag, PromptDeliveryFailureBody,
    PromptDeliveryFailureResult, ReplyFrame, StopExactCommand, StopExactCommandName,
    StopExactPayload,
};

const EFFECT_TIMEOUT_MS: u64 = 5_000;
const EFFECT_TIMEOUT: Duration = Duration::from_millis(EFFECT_TIMEOUT_MS);
// Bound both the number of database rows visited and the time a periodic pass
// can spend on slow nodes or a blocked completion handoff.
const REPLAY_BATCH_LIMIT: i64 = 16;
const REPLAY_PASS_TIMEOUT: Duration = Duration::from_secs(20);

/// One instance shared by prompt-failure admission and replay for the hub.
#[derive(Default)]
pub struct PromptFailureLanes(Mutex<BTreeMap<Uuid, Weak<AsyncMutex<()>>>>);

impl PromptFailureLanes {
    async fn lock(&self, run_id: Uuid) -> OwnedMutexGuard<()> {
        let lane = {
            let mut lanes = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lanes.retain(|_, lane| lane.strong_count() > 0);
            if let Some(lane) = lanes.get(&run_id).and_then(Weak::upgrade) {
                lane
            } else {
                let lane = Arc::new(AsyncMutex::new(()));
                lanes.insert(run_id, Arc::downgrade(&lane));
                lane
            }
        };
        lane.lock_owned().await
    }
}

pub struct PromptFailureServices<'a> {
    pub pool: &'a Pool,
    pub lanes: &'a PromptFailureLanes,
    pub nodes: Option<&'a HubNodes>,
    pub revoke: Option<&'a RevokeRun>,
    pub completion: &'a dyn CompletionDelivery,
    pub sessions: StatusSink,
    pub held_terminals: &'a [Uuid],
}

/// Replay the remaining effects of a committed remote prompt-delivery failure.
pub async fn replay_held_prompt_failure(
    services: &PromptFailureServices<'_>,
    run_id: Uuid,
) -> Result<(), RunReadError> {
    let _lane = services.lanes.lock(run_id).await;
    let fence =
        FenceCapture::current_for(services.pool).unwrap_or_else(|| services.pool.capture_fence());
    fence
        .clone()
        .scope(async {
            let effects = services
                .pool
                .fenced_transaction_until(deadline(), None, async |tx| {
                    let Some(record) = prompt_failure_recovery_in(tx, run_id).await? else {
                        return Ok::<_, RunReadError>(None);
                    };
                    let terminal =
                        locked_prompt_hold(tx, run_id)
                            .await?
                            .and_then(|(row, pending)| {
                                pending.then(|| TerminalIncarnation::from(&row))
                            });
                    let subscribers = pending_subscribers(tx, run_id).await?;
                    Ok((record.revoke_pending || terminal.is_some() || subscribers)
                        .then_some(terminal))
                })
                .await?;
            if let Some(terminal) = effects {
                finish_prompt_failure(services, &fence, run_id, terminal.as_ref(), true).await?;
            }
            Ok(())
        })
        .await
}

/// Run one bounded recovery pass for the future startup and live worker.
/// Refused records retain their obligations and get an attempt time so one
/// batch of unreadable records cannot repeatedly precede later work.
pub async fn replay_prompt_failure_pass(
    services: &PromptFailureServices<'_>,
) -> Result<usize, RunReadError> {
    let fence = services.pool.capture_fence();
    fence.clone().scope(async {
        let pass_deadline = Instant::now() + REPLAY_PASS_TIMEOUT;
        let candidates = services.pool.fenced_transaction_until(deadline(), None, async |tx| {
            prompt_failure_candidates_in(tx, REPLAY_BATCH_LIMIT).await
        }).await?;
        let mut attempted = 0;
        for run_id in candidates {
            if Instant::now() >= pass_deadline {
                break;
            }
            check_capture(&fence)?;
            let marked = services.pool.fenced_transaction_until(deadline().min(pass_deadline), None, async |tx| {
                mark_prompt_retry_in(tx, run_id).await
            }).await?;
            if !marked {
                continue;
            }
            attempted += 1;
            match tokio::time::timeout_at(pass_deadline, replay_held_prompt_failure(services, run_id)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn_effects(run_id, &error),
                Err(_) => {
                    tracing::warn!(%run_id, "Remote prompt-delivery failure replay reached its pass deadline");
                    break;
                }
            }
        }
        Ok(attempted)
    }).await
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    request: Request<Body>,
    hub_machine: &str,
    services: Option<&PromptFailureServices<'_>>,
) -> Response {
    let (parts, body) = request.into_parts();
    let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission::of(&parts) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    let Ok(machine_id_parsed) = Uuid::parse_str(machine_id) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if machine_id == hub_machine {
        return detail(StatusCode::FORBIDDEN, "machine_is_local");
    }
    let body = match read_failure(body).await {
        Ok(body) => body,
        Err(code) => return detail(StatusCode::UNPROCESSABLE_ENTITY, code),
    };
    let Ok(run_id) = Uuid::parse_str(&body.run_id) else {
        return detail(StatusCode::NOT_FOUND, "run_not_found");
    };
    let Some(services) = services else {
        return internal_error();
    };

    let fence =
        FenceCapture::current_for(services.pool).unwrap_or_else(|| services.pool.capture_fence());
    let _lane = services.lanes.lock(run_id).await;
    fence
        .clone()
        .scope(async {
            if check_capture(&fence).is_err() {
                return internal_error();
            }
            let pane = body.pane.as_deref().unwrap_or_default();
            let reason = failure_reason(&body.code, &body.detail, pane);
            let failure = RemotePromptFailure {
                machine_id: machine_id_parsed,
                run_id,
                reason: &reason,
                held_terminals: services.held_terminals,
            };
            match settle_remote_prompt_delivery_failure(
                services.pool,
                services.sessions.clone(),
                &failure,
            )
            .await
            {
                Ok(RemotePromptFailureOutcome::NotFound) => {
                    detail(StatusCode::NOT_FOUND, "run_not_found")
                }
                Ok(RemotePromptFailureOutcome::Ineligible) => result(false),
                Ok(RemotePromptFailureOutcome::Settled { terminal }) => {
                    if let Err(error) =
                        finish_prompt_failure(services, &fence, run_id, terminal.as_ref(), false)
                            .await
                    {
                        warn_effects(run_id, &error);
                    }
                    result(true)
                }
                Err(_) => internal_error(),
            }
        })
        .await
}

fn warn_effects(run_id: Uuid, error: &RunReadError) {
    let class = match error {
        RunReadError::Decode { .. } => "invalid_record",
        RunReadError::Transaction(TransactionError::Stale(_)) => "stale_authority",
        _ => "storage_failure",
    };
    tracing::warn!(%run_id, class, "Remote prompt-delivery failure effects interrupted");
}

fn deadline() -> Instant {
    Instant::now() + EFFECT_TIMEOUT
}

async fn locked_prompt_hold(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<(Terminal, bool)>, RunReadError> {
    let Some(run) = tx
        .query_opt(
            "SELECT machine_id, terminal_id FROM agent_runs
             WHERE id = $1 AND status = 'error' FOR UPDATE",
            &[&run_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let Some(terminal_id) = run.get::<_, Option<Uuid>>(1) else {
        return Ok(None);
    };
    let Some(terminal) = get_for_update(tx, terminal_id).await? else {
        return Ok(None);
    };
    if Some(terminal.machine_id) != run.get::<_, Option<Uuid>>(0)
        || terminal.agent_run_id != Some(run_id)
    {
        return Ok(None);
    }
    Ok(prompt_failure_stop_pending_in(tx, run_id, &terminal)
        .await?
        .map(|pending| (terminal, pending)))
}

async fn pending_subscribers(tx: &Transaction<'_>, run_id: Uuid) -> Result<bool, RunReadError> {
    let row = tx.query_one(COUNT_PENDING_SUBSCRIBERS, &[&run_id]).await?;
    Ok(row.get::<_, i64>(0) > 0)
}

fn check_capture(fence: &FenceCapture) -> Result<(), RunReadError> {
    if fence.is_current() {
        return Ok(());
    }
    fence.note_refused();
    Err(TransactionError::from(StaleAuthority::revoked()).into())
}

async fn finish_prompt_failure(
    services: &PromptFailureServices<'_>,
    fence: &FenceCapture,
    run_id: Uuid,
    terminal: Option<&TerminalIncarnation>,
    replay: bool,
) -> Result<(), RunReadError> {
    let pool = services.pool;
    let Some(record) = pool
        .fenced_transaction_until(deadline(), None, async |tx| {
            prompt_failure_recovery_in(tx, run_id).await
        })
        .await?
    else {
        return Ok(());
    };
    let machine_id = record.machine_id;
    if let Some(revoke) = services.revoke.filter(|_| record.revoke_pending) {
        // Release database locks before calling the credential owner. A fresh
        // fenced transaction stores success against the same observed record.
        check_capture(fence)?;
        if matches!(
            tokio::time::timeout(EFFECT_TIMEOUT, revoke(run_id)).await,
            Ok(Ok(()))
        ) {
            pool.fenced_transaction_until(deadline(), None, async |tx| {
                record_prompt_revoked_in(tx, record).await
            })
            .await?;
        } else {
            tracing::warn!(%run_id, "Remote prompt-delivery failure revocation was not confirmed");
        }
    }
    if let Some(terminal) = terminal {
        let stop_owed = pool
            .fenced_transaction_until(deadline(), None, async |tx| {
                let held = locked_prompt_hold(tx, run_id).await?;
                Ok::<_, RunReadError>(held.is_some_and(|(row, pending)| {
                    pending
                        && row.machine_id == machine_id
                        && TerminalIncarnation::from(&row) == *terminal
                }))
            })
            .await?;
        if stop_owed {
            check_capture(fence)?;
            stop_exact(services, fence, run_id, machine_id, terminal).await?;
        }
    }
    let deliver = pool
        .fenced_transaction_until(deadline(), None, async |tx| {
            Ok::<_, RunReadError>(!replay || pending_subscribers(tx, run_id).await?)
        })
        .await?;
    check_capture(fence)?;
    if deliver
        && services
            .completion
            .deliver_completion(CompletionHandoff::Existing {
                run_id,
                message: None,
            })
            .await
            .is_err()
    {
        tracing::warn!(%run_id, "Remote prompt-delivery failure completion handoff was refused");
    }
    Ok(())
}

async fn stop_exact(
    services: &PromptFailureServices<'_>,
    fence: &FenceCapture,
    run_id: Uuid,
    machine_id: Uuid,
    terminal: &TerminalIncarnation,
) -> Result<(), RunReadError> {
    let epoch = terminal
        .host_epoch
        .as_deref()
        .filter(|epoch| !epoch.is_empty());
    let request_id = Uuid::new_v4();
    let reply = internal_api::dispatch(
        services.nodes,
        machine_id,
        request_id,
        CommandFrame::StopExact(StopExactCommand {
            frame_type: CommandTag,
            v: CONTRACT_VERSION,
            request_id: request_id.to_string(),
            command: StopExactCommandName,
            payload: StopExactPayload {
                run_id: run_id.to_string(),
                terminal_id: terminal.terminal_id.to_string(),
                expected_host_epoch: epoch.map(str::to_owned),
                signal: CancelSignal::Term,
            },
        }),
        EFFECT_TIMEOUT_MS,
    )
    .await;
    // A null-epoch request can fence a late spawn, but no reply can prove group death.
    if epoch.is_none()
        || !matches!(&reply, ReplyFrame::Ok(reply) if fence_stop_epoch(Ok(&reply.result)) == epoch)
    {
        tracing::warn!(%run_id, "Remote prompt-delivery failure terminal stop was not confirmed");
        return Ok(());
    }
    check_capture(fence)?;
    services
        .pool
        .fenced_transaction_until(deadline(), None, async |tx| {
            if let Some((row, true)) = locked_prompt_hold(tx, run_id).await?
                && row.machine_id == machine_id
                && TerminalIncarnation::from(&row) == *terminal
            {
                check_capture(fence)?;
                record_terminal_stopped_in(tx, run_id, &row).await?;
            }
            Ok(())
        })
        .await
}

async fn read_failure(body: Body) -> Result<PromptDeliveryFailureBody, &'static str> {
    const INVALID_BODY: &str = "invalid_body";
    let bytes = body.collect().await.map_err(|_| INVALID_BODY)?.to_bytes();
    let text = json_text(&bytes).ok_or(INVALID_BODY)?;
    let members: BTreeMap<String, &RawValue> =
        serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    let version = members.get("v").ok_or(INVALID_BODY)?.get();
    let digits = version.strip_prefix('-').unwrap_or(version);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID_BODY);
    }
    if version.parse::<u64>().ok() != Some(CONTRACT_VERSION) {
        return Err("unsupported_version");
    }
    // The Python JSON decoder retains the last value of repeated keys.
    let value = serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    serde_json::from_value(value).map_err(|_| INVALID_BODY)
}

pub(crate) fn failure_reason(code: &str, detail: &str, pane: &str) -> String {
    const MAX_PANE_CHARS: usize = 1024;
    const TRUNCATED: &str = "[truncated]\n";
    let code = redact_terminal_output(code);
    let detail = redact_terminal_output(detail);
    let pane = redact_terminal_output(pane);
    let pane = redact_terminal_output(py_strip(&pane));
    let length = pane.chars().count();
    if length == 0 {
        format!("{code}: {detail}\nPane output:\n<unavailable>")
    } else if length > MAX_PANE_CHARS {
        let start = pane
            .char_indices()
            .nth(length - MAX_PANE_CHARS + TRUNCATED.len())
            .map_or(0, |(offset, _)| offset);
        format!(
            "{code}: {detail}\nPane output:\n{TRUNCATED}{}",
            &pane[start..]
        )
    } else {
        format!("{code}: {detail}\nPane output:\n{pane}")
    }
}

fn result(failed: bool) -> Response {
    Json(PromptDeliveryFailureResult { failed }).into_response()
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "detail": code }))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
