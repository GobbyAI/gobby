//! Claim an inbox envelope and transfer ownership to the request without leaking its lease.

use gobby_core::hook_ledger::{EpochScope, Ledger};
use serde_json::Value;

use super::{ALREADY_PROCESSING, Lease, Pending};

enum Claimed {
    Owned(String),
    Answered(Value),
    Duplicate {
        status: String,
        reason: &'static str,
    },
}

/// What the claim task hands its caller: a claim inside the guard that settles it, or why the
/// claim was not taken.
pub(super) enum Taken {
    Owned(Pending),
    /// The envelope's stored terminal answer.
    Answered(Value),
    Duplicate {
        status: String,
        reason: &'static str,
    },
}

/// Runs [`claim_or_replay`] on a task of its own. Ledger writes finish on a blocking thread
/// even when the request is dropped, so a claim taken for a request that is gone would
/// otherwise outlive it while its owner process lives. The claim travels inside its
/// [`Pending`] guard: a value no request receives, unsent or unread, drops that guard, which
/// releases the claim, and a request that receives it adopts the guard.
pub(super) async fn claim_detached(
    ledger: &Ledger,
    id: &str,
    scope: EpochScope,
) -> std::io::Result<Taken> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (ledger, id) = (ledger.clone(), id.to_owned());
    tokio::spawn(async move {
        let taken = claim_or_replay(&ledger, &id, scope)
            .await
            .map(|claimed| match claimed {
                // With no worker, dropping this guard only releases the claim, so its hook
                // type stays empty until the request that receives it sets it.
                Claimed::Owned(token) => Taken::Owned(Pending {
                    lease: Some(Lease { ledger, id, token }),
                    worker: None,
                    hook_type: String::new(),
                    fence: None,
                }),
                Claimed::Answered(response) => Taken::Answered(response),
                Claimed::Duplicate { status, reason } => Taken::Duplicate { status, reason },
            });
        // An unsent value comes back here and drops; an unread one drops with the channel.
        drop(sender.send(taken));
    });
    receiver
        .await
        .unwrap_or_else(|_| Err(std::io::Error::other("hook envelope claim task ended")))
}

/// Claims the envelope, or answers its replay or its duplicate refusal.
async fn claim_or_replay(ledger: &Ledger, id: &str, scope: EpochScope) -> std::io::Result<Claimed> {
    if let Some(token) = ledger.claim(id).await? {
        return Ok(Claimed::Owned(token));
    }
    if let Some(response) = ledger
        .terminal_response_for_machine(id, scope.machine(), None)
        .await?
    {
        return Ok(Claimed::Answered(response));
    }
    let marker = ledger.marker(id).await?;
    if (marker.is_none() || ledger.clear_stale(id, None).await?)
        && let Some(token) = ledger.claim(id).await?
    {
        return Ok(Claimed::Owned(token));
    }
    let (status, reason) = match marker.as_ref().and_then(|value| value["status"].as_str()) {
        None => ("malformed_marker", "duplicate envelope marker malformed"),
        Some("processing") => ("processing", ALREADY_PROCESSING),
        Some(status) => (status, "duplicate envelope previously processed"),
    };
    Ok(Claimed::Duplicate {
        status: status.to_owned(),
        reason,
    })
}
