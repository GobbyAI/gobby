//! Replay node-local spool entries through the hub's authoritative decisions.
use super::{
    ingress::forward_claimed,
    ledger::{
        ENVELOPE_REPLAY_GRACE_SECONDS, Ledger, PROCESSED_MARKER_PRUNE_MAX_ENTRIES,
        PROCESSED_MARKER_RETENTION_SECONDS,
    },
    receipts,
};
#[cfg(all(test, unix))]
use crate::hook_spool::DrainClaim;
use crate::{
    heartbeat::HeartbeatHost,
    hook_spool::{
        self, SpoolIdentity, directory, hook_paths, prepare_drain, read_envelope, remove_if_present,
    },
    state::NodeServices,
};
use anyhow::{Context, Result};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gobby_core::durable_file::FileLock;
#[cfg(unix)]
use gobby_ingress::inbox::retention::{
    QUARANTINE_PRUNE_MAX_ENTRIES, QUARANTINE_RETENTION, QuarantineDirectory,
};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
};
use std::{
    fs, io,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
#[cfg(all(test, unix))]
use std::{
    fs::{File, OpenOptions},
    os::fd::AsRawFd,
    path::PathBuf,
};

const REPLAY: &str = "/api/nodes/hooks/replay";

/// Receipts settle before any hub replay decision, including for live envelopes.
pub async fn drain_once(node: &NodeServices, ledger: &Ledger) -> Result<()> {
    let inbox = ledger.inbox.clone();
    let Some(lock) = tokio::task::spawn_blocking(move || prepare_drain(&inbox)).await?? else {
        return Ok(());
    };
    let lock = Arc::new(lock);
    receipts::sweep_receipts(node, ledger).await?;
    let inbox = ledger.inbox.clone();
    let paths = tokio::task::spawn_blocking(move || hook_paths(&inbox)).await??;
    for path in paths {
        if let Err(error) = drain_file(node, ledger, &path, lock.clone()).await {
            tracing::warn!(
                target: "gobby.hooks",
                class = %receipts::receipt_failure_class(&error),
                "node hook drain retaining envelope"
            );
        }
    }
    Ok(())
}

pub async fn boot_release(ledger: &Ledger) -> Result<()> {
    ledger.release_previous_process().await?;
    Ok(())
}

pub async fn prune(ledger: &Ledger) -> Result<()> {
    ledger
        .prune(
            None,
            PROCESSED_MARKER_RETENTION_SECONDS,
            PROCESSED_MARKER_PRUNE_MAX_ENTRIES,
        )
        .await?;
    let inbox = ledger.inbox.clone();
    tokio::task::spawn_blocking(move || {
        let now = SystemTime::now();
        for entry in directory(&inbox)?.take(PROCESSED_MARKER_PRUNE_MAX_ENTRIES) {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".tmp")
                && !name.ends_with(".claimed.tmp")
                && entry.file_type()?.is_file()
            {
                let stale = now
                    .duration_since(entry.metadata()?.modified()?)
                    .unwrap_or_default()
                    > Duration::from_secs(3600);
                if stale {
                    remove_if_present(&entry.path())?;
                }
            }
        }
        Ok::<_, io::Error>(())
    })
    .await??;
    Ok(())
}

pub fn register_jobs(host: &mut HeartbeatHost, node: Arc<NodeServices>) -> Result<()> {
    #[cfg(unix)]
    {
        let drain_node = node.clone();
        host.register("node-hook-drain", Duration::from_secs(60), move || {
            let node = drain_node.clone();
            async move { drain_once(&node, &node.hook_ledger).await }
        })?;
    }
    host.register("node-hook-prune", Duration::from_secs(3600), move || {
        let ledger = node.hook_ledger.clone();
        async move { prune(&ledger).await }
    })?;
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct QuarantinePolicy {
    interval: Duration,
    retention: Duration,
    scan_limit: usize,
    sidecar_bytes: u64,
}

#[cfg(unix)]
impl QuarantinePolicy {
    fn from_settings(settings: &BTreeMap<String, String>) -> Self {
        let read = |key: &str, min, max, default| {
            settings
                .get(key)
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| (min..=max).contains(value))
                .unwrap_or(default)
        };
        Self {
            interval: Duration::from_secs(read(
                "hooks.quarantine_interval_seconds",
                5,
                31_536_000,
                3600,
            )),
            retention: Duration::from_secs(read(
                "hooks.quarantine_retention_seconds",
                1,
                31_536_000,
                QUARANTINE_RETENTION.as_secs(),
            )),
            scan_limit: read(
                "hooks.quarantine_scan_limit",
                1,
                QUARANTINE_PRUNE_MAX_ENTRIES as u64,
                QUARANTINE_PRUNE_MAX_ENTRIES as u64,
            ) as usize,
            sidecar_bytes: read("hooks.quarantine_sidecar_bytes", 128, 1_048_576, 65_536),
        }
    }
}

/// Run the node cut's initial quarantine pass and register the periodic follow-up.
#[cfg(unix)]
pub async fn register_quarantine_job(
    host: &mut HeartbeatHost,
    ledger: &Ledger,
    settings: &BTreeMap<String, String>,
) -> Result<()> {
    let policy = QuarantinePolicy::from_settings(settings);
    let periodic_ledger = ledger.clone();
    host.register("node-hook-quarantine-prune", policy.interval, move || {
        let ledger = periodic_ledger.clone();
        async move { prune_quarantined_hooks(&ledger, SystemTime::now(), policy).await }
    })?;
    if let Err(error) = prune_quarantined_hooks(ledger, SystemTime::now(), policy).await {
        tracing::warn!(target: "gobby.hooks", %error, "Initial node hook quarantine prune failed");
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Default)]
struct CancelPrune(Arc<AtomicBool>);

#[cfg(unix)]
impl Drop for CancelPrune {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[cfg(unix)]
async fn prune_quarantined_hooks(
    ledger: &Ledger,
    now: SystemTime,
    policy: QuarantinePolicy,
) -> Result<()> {
    let quarantine = ledger.inbox.join("quarantine");
    let cancel_on_drop = CancelPrune::default();
    let cancelled = Arc::clone(&cancel_on_drop.0);
    let result =
        tokio::task::spawn_blocking(move || match QuarantineDirectory::open(&quarantine) {
            Ok(directory) => directory.prune(
                now,
                policy.retention,
                policy.scan_limit,
                policy.sidecar_bytes,
                || cancelled.load(Ordering::Relaxed),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error),
        })
        .await
        .context("node hook quarantine prune task failed")?
        .context("could not prune node hook quarantine")?;
    if result.deleted > 0 {
        tracing::info!(
            target: "gobby.hooks",
            event = "hook_quarantine_pruned",
            examined = result.examined,
            deleted = result.deleted,
            backlog_remaining = result.truncated,
            "Pruned expired node hook quarantine files"
        );
    }
    Ok(())
}

async fn drain_file(
    node: &NodeServices,
    ledger: &Ledger,
    path: &Path,
    lock: Arc<FileLock>,
) -> Result<()> {
    let owned_path = path.to_owned();
    let (envelope, age, mut identity) =
        tokio::task::spawn_blocking(move || read_envelope(&owned_path)).await??;
    identity._drain_lock = Some(lock);
    if envelope["kind"] == "delivery-receipt" {
        return Ok(());
    }
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("invalid envelope filename")?;
    let live_path = path.to_owned();
    let fresh = tokio::task::spawn_blocking(move || {
        Ledger::is_fresh(&live_path, None, ENVELOPE_REPLAY_GRACE_SECONDS)
    })
    .await?;
    let live = fresh || ledger.is_active(id, None).await?;
    let processed = ledger.is_processed(id).await?;
    let disposition = replay(node, id, &envelope, age, processed, live).await?;
    if !identity.is_current(path).await? {
        return Ok(());
    }
    let Some(disposition) = disposition else {
        release_claim(ledger, id, path, &identity).await?;
        return quarantine(path, "replay_auth_rejected", &identity).await;
    };
    if disposition != Disposition::Execute {
        return apply(ledger, id, path, disposition, &identity).await;
    }
    ledger.clear_stale(id, None).await?;
    let request = request(node, "/api/hooks/execute", &envelope, Some(id)).await?;
    if !identity.is_current(path).await? {
        return Ok(());
    }
    let outcome = forward_claimed(node, ledger, id, request).await;
    if !identity.is_current(path).await? {
        return Ok(());
    }
    if outcome.response.status() == StatusCode::UNAUTHORIZED {
        release_claim(ledger, id, path, &identity).await?;
        return quarantine(path, "replay_auth_rejected", &identity).await;
    }
    if outcome.response.status().is_success() {
        // forward_claimed finalizes the owned claim before returning. It has no
        // HTTP delivery body, so dropping this outcome never releases a receipt.
        ledger
            .mark_processed(id, None, envelope["hook_type"].as_str())
            .await?;
        let disposition = replay(node, id, &envelope, age, true, false).await?;
        if !identity.is_current(path).await? {
            return Ok(());
        }
        match disposition {
            Some(disposition) => apply(ledger, id, path, disposition, &identity).await?,
            None => {
                release_claim(ledger, id, path, &identity).await?;
                quarantine(path, "replay_auth_rejected", &identity).await?;
            }
        }
    }
    Ok(())
}

async fn release_claim(
    ledger: &Ledger,
    id: &str,
    path: &Path,
    identity: &SpoolIdentity,
) -> Result<()> {
    let expected = ledger.marker(id).await?;
    #[cfg(all(test, unix))]
    tests::at_boundary(&ledger.inbox.join(format!("{id}.json")), "release");
    let (path, identity) = (path.to_owned(), identity.clone());
    ledger
        .remove_spool_marker(id, expected, true, move || identity.matches(&path))
        .await?;
    Ok(())
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    Retain,
    Requeued,
    Unlink,
    Archived,
    BelowFloor,
    Execute,
}

async fn apply(
    ledger: &Ledger,
    id: &str,
    path: &Path,
    disposition: Disposition,
    identity: &SpoolIdentity,
) -> Result<()> {
    if !identity.is_current(path).await? {
        return Ok(());
    }
    match disposition {
        Disposition::Retain | Disposition::Execute => Ok(()),
        Disposition::Requeued => {
            let expected = ledger.marker(id).await?;
            if unlink(path, identity).await? {
                #[cfg(all(test, unix))]
                tests::at_boundary(path, "forget");
                let path = path.to_owned();
                ledger
                    .remove_spool_marker(id, expected, false, move || {
                        match fs::symlink_metadata(&path) {
                            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                            Ok(_) => Ok(false),
                            Err(error) => Err(error),
                        }
                    })
                    .await?;
            }
            Ok(())
        }
        Disposition::Unlink => unlink(path, identity).await.map(|_| ()),
        Disposition::Archived => quarantine(path, "superseded_hook", identity).await,
        Disposition::BelowFloor => {
            release_claim(ledger, id, path, identity).await?;
            quarantine(path, "below_floor_response_capability", identity).await
        }
    }
}

pub(crate) async fn request(
    node: &NodeServices,
    route: &str,
    payload: &Value,
    id: Option<&str>,
) -> Result<Request<Body>> {
    let home = node
        .bootstrap_path
        .parent()
        .context("bootstrap has no parent")?
        .to_owned();
    let key = tokio::task::spawn_blocking(move || gobby_core::local_token::read_api_key_at(&home))
        .await??;
    let mut request = Request::builder()
        .method("POST")
        .uri(route)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json");
    if let Some(id) = id {
        request = request.header("x-gobby-envelope-id", id);
    }
    Ok(request.body(Body::from(serde_json::to_vec(payload)?))?)
}

async fn replay(
    node: &NodeServices,
    id: &str,
    envelope: &Value,
    age: f64,
    processed: bool,
    live: bool,
) -> Result<Option<Disposition>> {
    let request = request(
        node,
        REPLAY,
        &json!({"v":1, "envelope_id":id, "envelope":envelope,
        "age_seconds":age, "processed":processed, "live":live}),
        None,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let response = node.relay.forward(request).await;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(receipts::HookHubStatus(response.status()).into());
        }
        #[derive(Deserialize)]
        struct Decision {
            disposition: Disposition,
        }
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok(Some(
            serde_json::from_slice::<Decision>(&bytes)?.disposition,
        ))
    })
    .await?
}

/// The shared spool mechanics call this at each I/O boundary a test races.
fn boundary(_path: &Path, _boundary: &'static str) {
    #[cfg(all(test, unix))]
    tests::at_boundary(_path, _boundary);
}

async fn unlink(path: &Path, identity: &SpoolIdentity) -> Result<bool> {
    hook_spool::unlink(path, identity, boundary).await
}

async fn quarantine(path: &Path, reason: &'static str, identity: &SpoolIdentity) -> Result<()> {
    #[cfg(unix)]
    let result = hook_spool::node_quarantine::write(path, reason, identity, boundary).await;
    #[cfg(not(unix))]
    let result = hook_spool::quarantine(path, reason, identity, boundary).await;
    result.map(|_| ())
}

#[cfg(all(test, unix))]
#[path = "drain/tests.rs"]
mod tests;
