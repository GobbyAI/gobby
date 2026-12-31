//! Replay one inbox file and apply its resulting spool disposition.

use super::{
    Core, DispatchOutcome, DrainWindow, Fatal, Hub, PassFault, Shape, fault_text, periodic,
    quarantine, session_key, shape, text, unlink, unrun,
};
use crate::hook_spool::{SpoolIdentity, read_bytes, spool_gone};
use anyhow::{Context, Result};
use gobby_core::durable_file::FileLock;
use gobby_ingress::replay_decision::{ReplayRequest, decide_admitted_replay};
use serde_json::Value;
use std::{collections::HashSet, path::Path, sync::Arc};

impl Core {
    /// One file; answers how many hooks it settled or refused for good. Any error retains
    /// the file for the next pass; a [`PassFault`] error also ends the current pass.
    pub(super) async fn drain_file(
        &self,
        hub: &Hub,
        path: &Path,
        window: DrainWindow<'_>,
        lock: &Arc<FileLock>,
        timed_out: &mut HashSet<String>,
    ) -> Result<u64> {
        let owned = path.to_owned();
        let (bytes, age, mut identity) =
            tokio::task::spawn_blocking(move || read_bytes(&owned)).await??;
        identity._drain_lock = Some(lock.clone());
        let attempt = match window {
            DrainWindow::Recovery(_) => None,
            DrainWindow::Periodic(attempt) => Some(attempt),
        };
        self.check_periodic(attempt)?;
        let Ok(envelope) = serde_json::from_slice::<Value>(&bytes) else {
            quarantine(path, "invalid_json", &identity).await?;
            return Ok(0);
        };
        let Some(shape) = shape(&envelope) else {
            quarantine(path, "invalid_envelope", &identity).await?;
            return Ok(0);
        };
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("invalid envelope filename")?;
        if let Shape::Receipt {
            receipt_id,
            generation,
        } = shape
        {
            self.settle_receipt_in_pass(
                hub,
                path,
                id,
                (receipt_id, generation),
                &identity,
                attempt,
            )
            .await?;
            return Ok(0);
        }
        if window.keeps(path) {
            return Ok(0);
        }
        let map = envelope.as_object().context("envelope is an object")?;
        let session = session_key(map);
        if session.is_some_and(|session| timed_out.contains(session)) {
            return Ok(0);
        }
        let live = self.ledger.is_active(id, None).await.fatal()?;
        let processed = self.ledger.is_processed(id).await.fatal()?;
        if self.ledger.is_refused(id).await.fatal()? {
            // The live door refused this hook's claim as another CLI's. It never runs; its
            // record is released only once the file has moved.
            let expected = self.ledger.marker(id).await.fatal()?;
            self.check_periodic(attempt)?;
            if !quarantine(path, "session_claimant_mismatch", &identity).await? {
                return Ok(0);
            }
            self.check_periodic(attempt)?;
            self.ledger
                .remove_spool_marker(id, expected, false, spool_gone(path))
                .await
                .fatal()?;
            return Ok(1);
        }
        let binding = match self.binding_on_hub(hub, map).await {
            Ok(binding) => binding,
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", "cannot recheck hook session: {error:#}");
                return Ok(0);
            }
        };
        let marked = match binding {
            Ok(binding)
                if unrun::event_type(map) == "session_end"
                    && text(map.get("response_capability")) == Some("hook-response.v1") =>
            {
                self.marked_end(id, binding, live, attempt).await?
            }
            _ => None,
        };
        let outcome = match (binding, marked) {
            (_, Some(outcome)) => outcome,
            (Ok(binding), None) => {
                let request = ReplayRequest {
                    envelope_id: id,
                    envelope: map,
                    age_seconds: age,
                    processed,
                    live,
                };
                let decision =
                    decide_admitted_replay(&self.pool, hub.id, request, binding.mutation_scope())
                        .await;
                let disposition = decision.disposition;
                if disposition != "execute" {
                    // The call closes before the file moves, so a crash between them retries.
                    if disposition == "archived" && unrun::event_type(map) == "after_tool" {
                        self.check_periodic(attempt)?;
                        let closed = self.dispatch.close_archived(&envelope, binding).await;
                        if closed.is_err() {
                            unrun::log_unclosed(map, age);
                            return Ok(0);
                        }
                    }
                    let settled = self
                        .apply(id, path, disposition, &identity, attempt)
                        .await?;
                    // An unlink settles nothing, so its file tells whether it went.
                    if settled > 0
                        || disposition == "unlink" && matches!(spool_gone(path)(), Ok(true))
                    {
                        unrun::log_unrun(&decision, map, age, binding.session);
                    }
                    return Ok(settled);
                }
                if hub.admits(text(
                    map.get("input_data")
                        .and_then(|data| data.get("machine_id")),
                )) {
                    self.check_periodic(attempt)?;
                    self.ledger.clear_stale(id, None).await.fatal()?;
                    self.check_periodic(attempt)?;
                    self.dispatch.dispatch(id, &envelope, binding).await
                } else {
                    DispatchOutcome::MachineMismatch
                }
            }
            (Err(DispatchOutcome::AuthRejected | DispatchOutcome::MachineMismatch), None)
                if processed =>
            {
                return self.apply(id, path, "unlink", &identity, attempt).await;
            }
            (Err(outcome), None) => outcome,
        };
        self.check_periodic(attempt)?;
        match outcome {
            DispatchOutcome::Settled => {
                // The dispatcher finalized the hook's marker, so a later pass finds it
                // processed. A producer's replacement is kept by identity. A failed mark or
                // unlink keeps the file and ends the pass, as Python's raise does
                // (`inbox.py:659`, `:673`).
                self.ledger
                    .mark_processed(id, None, text(map.get("hook_type")))
                    .await
                    .fatal()?;
                let disposition = decide_admitted_replay(
                    &self.pool,
                    hub.id,
                    ReplayRequest {
                        envelope_id: id,
                        envelope: map,
                        age_seconds: age,
                        processed: true,
                        live: false,
                    },
                    binding.ok().and_then(|binding| binding.mutation_scope()),
                )
                .await
                .disposition;
                match self.apply(id, path, disposition, &identity, attempt).await {
                    Err(error) if error.downcast_ref::<PassFault>().is_some() => Err(error),
                    Err(error) => {
                        tracing::warn!(
                            target: "gobby.hooks",
                            "hub hook drain retaining settled {}",
                            fault_text(path, &error)
                        );
                        Ok(1)
                    }
                    Ok(_) => Ok(1),
                }
            }
            DispatchOutcome::Duplicate
            | DispatchOutcome::Failed
            | DispatchOutcome::BindingChanged => Ok(0),
            DispatchOutcome::AdapterTimeout => {
                if let Some(session) = session {
                    timed_out.insert(session.to_owned());
                }
                Ok(0)
            }
            disposition @ (DispatchOutcome::AuthRejected | DispatchOutcome::Archived(_)) => {
                // Python order: quarantine, then release the processing claim by id once the
                // file has moved; a file the dispatcher replaced keeps both.
                let expected = self.ledger.marker(id).await.fatal()?;
                self.check_periodic(attempt)?;
                let reason = match disposition {
                    DispatchOutcome::Archived(reason) => reason,
                    _ => "replay_auth_rejected",
                };
                if !quarantine(path, reason, &identity).await? {
                    return Ok(0);
                }
                self.check_periodic(attempt)?;
                self.ledger
                    .remove_spool_marker(id, expected, true, || Ok(true))
                    .await
                    .fatal()?;
                Ok(1)
            }
            DispatchOutcome::MachineMismatch => {
                Ok(quarantine(path, "hook_machine_mismatch", &identity)
                    .await?
                    .into())
            }
        }
    }

    /// Applies a non-execute decision; answers whether it counts as replay progress.
    async fn apply(
        &self,
        id: &str,
        path: &Path,
        disposition: &str,
        identity: &SpoolIdentity,
        attempt: Option<&periodic::PeriodicAttempt>,
    ) -> Result<u64> {
        self.check_periodic(attempt)?;
        match disposition {
            "unlink" => {
                unlink(path, identity).await.fatal()?;
                Ok(0)
            }
            "requeued" => {
                let expected = self.ledger.marker(id).await.fatal()?;
                self.check_periodic(attempt)?;
                if unlink(path, identity).await.fatal()? {
                    self.check_periodic(attempt)?;
                    self.ledger
                        .remove_spool_marker(id, expected, false, spool_gone(path))
                        .await
                        .fatal()?;
                }
                Ok(0)
            }
            "archived" => Ok(quarantine(path, "superseded_hook", identity).await?.into()),
            "below_floor" => {
                self.release_claim(id, path, identity).await?;
                self.check_periodic(attempt)?;
                quarantine(path, "below_floor_response_capability", identity).await?;
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    async fn release_claim(&self, id: &str, path: &Path, identity: &SpoolIdentity) -> Result<()> {
        let expected = self.ledger.marker(id).await.fatal()?;
        let (path, identity) = (path.to_owned(), identity.clone());
        self.ledger
            .remove_spool_marker(id, expected, true, move || identity.matches(&path))
            .await
            .fatal()?;
        Ok(())
    }
}
