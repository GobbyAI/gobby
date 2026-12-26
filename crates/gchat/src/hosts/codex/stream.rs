use std::time::{Duration, Instant};

use gobby_core::acp::ClientError;
use gobby_core::acp::codex::{CodexNotification, CodexTurnOptions};
use serde_json::Value;
use tokio::sync::watch;

use super::projection::Projection;
use super::session_launch::Connection;
use super::tool_projection::{Outcome, Tools};
use super::transcript::Transcript;
use crate::hosts::Callbacks;
use crate::turn_output::TurnStreamError;
use crate::ws_turn::{TurnCompletion, TurnOutput, TurnRequest};

pub(super) async fn run(
    connection: &Connection,
    request: &TurnRequest,
    output: &mut TurnOutput<'_>,
    callbacks: Callbacks,
    options: CodexTurnOptions,
    mut interrupted: watch::Receiver<bool>,
) -> Result<TurnCompletion, TurnStreamError> {
    let started = Instant::now();
    let thread = &connection.thread.id;
    let transcript = match (&connection.transcript_root, &connection.thread.path) {
        (Some(root), Some(path)) => {
            Transcript::capture(root.clone(), path.into(), thread.0.clone()).await
        }
        _ => None,
    };
    if !connection.authority.valid() || *interrupted.borrow() {
        return Err(TurnStreamError::Internal);
    }
    let hooks = callbacks
        .hooks(&request.request_id)
        .map_err(|_| TurnStreamError::Internal)?;
    let approvals = connection
        .approvals
        .begin(
            connection.authority.clone(),
            thread.0.clone(),
            request.request_id.clone(),
            callbacks.clone(),
        )
        .ok_or(TurnStreamError::Internal)?;
    let mut run = connection
        .client
        .run_turn(thread, options)
        .await
        .map_err(map_error)?;
    let turn = run.turn().id.clone();
    if turn.is_empty() || &run.turn().thread_id != thread {
        return Err(TurnStreamError::Internal);
    }
    callbacks
        .prompt_delivered(&request.request_id)
        .await
        .map_err(|_| TurnStreamError::OutputClosed)?;
    approvals.accept(&turn);

    let mut projection = Projection::default();
    let mut tools = Tools::default();
    let mut revoked = connection.authority.revocations();
    let mut completed = false;
    loop {
        let event = tokio::select! {
            biased;
            () = wait_for_signal(&mut revoked) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1), connection.client.flush_request_replies(),
                ).await;
                let _ = run.cancel().await;
                let _ = connection.client.stop().await;
                return Err(TurnStreamError::Internal);
            }
            () = wait_for_signal(&mut interrupted) => {
                let _ = run.cancel().await;
                return Err(TurnStreamError::OutputClosed);
            }
            event = run.next() => event,
        };
        let Some(event) = event else { break };
        let event = event.map_err(map_error)?;
        if !owns(&event, &thread.0, &turn) {
            continue;
        }
        if let Outcome::Refused = tools.event(&event, &approvals, &hooks, output).await? {
            let _ = run.cancel().await;
            return Err(TurnStreamError::Internal);
        }
        if event.method == "turn/completed" {
            let status = event.params["turn"]["status"]
                .as_str()
                .or_else(|| event.params["status"].as_str());
            completed = status == Some("completed");
        }
        projection.event(&event, output).await?;
    }
    if !completed {
        return Err(TurnStreamError::Internal);
    }
    projection.finish_wire_text(output).await?;
    if let Some(transcript) = transcript {
        let records = transcript.appended(turn).await;
        if let Outcome::Refused = tools
            .recover_transcript(&records, &approvals, &hooks, output)
            .await?
        {
            return Err(TurnStreamError::Internal);
        }
        projection.recover_transcript(&records, output).await?;
    }
    tools.finish_fallbacks(&hooks, output).await?;
    Ok(TurnCompletion {
        sdk_session_id: thread.0.clone(),
        tool_calls_count: tools.count,
        usage: projection.usage,
        context_window: projection.context_window,
        duration_ms: u64::try_from(started.elapsed().as_millis()).ok(),
    })
}

async fn wait_for_signal(signal: &mut watch::Receiver<bool>) {
    let _ = signal.wait_for(|changed| *changed).await;
}

fn owns(event: &CodexNotification, thread: &str, turn: &str) -> bool {
    let params = &event.params;
    let nested = &params["turn"];
    agrees(params.get("threadId"), nested.get("threadId"), thread)
        && agrees(params.get("turnId"), nested.get("id"), turn)
}

fn agrees(direct: Option<&Value>, nested: Option<&Value>, expected: &str) -> bool {
    direct.or(nested).is_some()
        && direct
            .into_iter()
            .chain(nested)
            .all(|value| value.as_str() == Some(expected))
}

fn map_error(error: ClientError) -> TurnStreamError {
    match error {
        ClientError::Timeout(_) => TurnStreamError::Timeout,
        ClientError::UnexpectedEof(_) | ClientError::Io(_) => TurnStreamError::Connection,
        _ => TurnStreamError::Internal,
    }
}
