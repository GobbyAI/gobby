use std::path::Path;
use std::sync::Arc;

use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_plans::expansion::derive_manifest_entries;
use gobby_plans::guarded_files::{FileError, PlanFolder, StagedPlan};
use gobby_plans::review::store::{self, ReviewEvidence};
use gobby_plans::review::{
    EvidenceError, canonical_digest, render_checkpoint, render_manifest, sha256,
    validate_round_result, verify_reviewed,
};
use gobby_plans::validation::validate_implementation_structure;
use serde_json::{Value, json};

use super::access::{Caller, ReviewFile, block, file_error, invalid_path, require_project};
use super::{ReviewRequest, Verb, row_id};

fn fail(code: &'static str, message: &'static str) -> EvidenceError {
    EvidenceError::refusal(code, message)
}

fn stale() -> EvidenceError {
    fail(
        "stale_plan_evidence",
        "reviewed plan bytes changed before publication",
    )
}

fn publication_error(error: FileError) -> EvidenceError {
    match error {
        FileError::Changed => stale(),
        other => file_error(other),
    }
}

struct Manifest {
    entries: Vec<Value>,
    digest: String,
    rendered: Vec<u8>,
}

fn derive(path: &Path, source: &[u8], routing: &Value) -> Result<Manifest, EvidenceError> {
    let routing = routing.as_object().ok_or_else(|| {
        fail(
            "invalid_routing_decisions",
            "routing_decisions must be an object",
        )
    })?;
    let structure = validate_implementation_structure(path, source, None).map_err(|_| {
        fail(
            "invalid_plan_snapshot",
            "plan does not have a valid implementation structure",
        )
    })?;
    let entries = derive_manifest_entries(&structure, routing).map_err(|reason| {
        EvidenceError::with_details(
            "invalid_routing_decisions",
            "manifest routing is invalid",
            json!({"diagnostics": [{"code": "invalid_routing_decisions", "message": reason}]}),
        )
    })?;
    let rendered = render_manifest(path, source, &entries)?;
    let digest = canonical_digest(&json!(entries))?;
    Ok(Manifest {
        entries,
        digest,
        rendered,
    })
}

pub(super) fn derive_review(record: &ReviewEvidence, routing: &Value) -> Value {
    match derive(Path::new(&record.plan_path), &record.snapshot, routing) {
        Ok(manifest) => json!({
            "ok": true, "status": "valid", "routing_decisions": routing,
            "manifest_entries": manifest.entries, "manifest_digest": manifest.digest,
            "entry_count": manifest.entries.len()
        }),
        Err(error) => {
            let answer = error.answer();
            let diagnostics = answer.get("diagnostics").cloned().unwrap_or_else(
                || json!([{"code": answer["error"], "message": answer["message"]}]),
            );
            json!({"ok": true, "status": "invalid", "routing_decisions": routing, "diagnostics": diagnostics})
        }
    }
}

async fn handoff_file(
    tx: &Transaction<'_>,
    context: &ToolContext,
    caller: &Caller,
    args: &Value,
) -> Result<ReviewFile, EvidenceError> {
    require_project(tx, context, caller, args).await?;
    let path = args["plan_path"].as_str().ok_or_else(invalid_path)?;
    ReviewFile::open(tx, context, caller, Path::new(path)).await
}

pub(super) async fn derive_handoff(
    tx: &Transaction<'_>,
    context: &ToolContext,
    caller: &Caller,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let file = handoff_file(tx, context, caller, args).await?;
    let routing = args["routing_decisions"].clone();
    block(move || {
        let manifest = derive(&file.absolute(), &file.bytes, &routing)?;
        Ok(json!({"ok": true, "routing_decisions": routing,
            "manifest_entries": manifest.entries, "manifest_digest": manifest.digest,
            "entry_count": manifest.entries.len(), "source_plan_hash": sha256(&file.bytes),
            "rendered_plan_hash": sha256(&manifest.rendered)}))
    })
    .await
}

pub(super) async fn apply_handoff(
    pool: &Arc<Pool>,
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
    caller: &Caller,
    args: &Value,
    guard: &mut Option<Arc<PlanFolder>>,
) -> Result<Value, EvidenceError> {
    let context = request.context;
    let stored = {
        let file = handoff_file(tx, context, caller, args).await?;
        PlanFolder::stored_path(&file.relative)
    };
    store::lock_plan(tx, caller.project, &stored.to_string_lossy()).await?;
    let caller = Caller::admit_for_publication(tx, request).await?;
    let file = handoff_file(tx, context, &caller, args).await?;
    if PlanFolder::stored_path(&file.relative) != stored {
        return Err(invalid_path());
    }
    *guard = Some(Arc::clone(&file.folder));
    let args = args.clone();
    let fence = pool.effective_capture();
    let (file, staged, answer) = block(move || {
        let manifest = derive(&file.absolute(), &file.bytes, &args["routing_decisions"])?;
        if args["manifest_digest"] != manifest.digest {
            return Err(fail("manifest_digest_mismatch", "manifest digest differs from canonical derivation"));
        }
        let actual = sha256(&file.bytes);
        let replay = args["rendered_plan_hash"] == actual;
        if !replay && args["source_plan_hash"] != actual {
            return Err(EvidenceError::with_details(
                "plan_drift", "plan bytes changed after handoff manifest derivation",
                json!({"expected_source_plan_hash": args["source_plan_hash"], "actual_source_plan_hash": actual}),
            ));
        }
        if args["rendered_plan_hash"] != sha256(&manifest.rendered) {
            let reason = if replay {
                "current plan hash matches the retry token but not canonical rendering"
            } else {
                "rendered plan hash differs from canonical derivation"
            };
            return Err(fail("rendered_plan_hash_mismatch", reason));
        }
        let staged = (!replay).then(|| stage(&file, &manifest.rendered)).transpose()?;
        let answer = json!({"ok": true, "result": {
            "applied": !replay, "idempotent": replay, "source_plan_hash": args["source_plan_hash"],
            "rendered_plan_hash": args["rendered_plan_hash"], "manifest_digest": manifest.digest,
            "entry_count": manifest.entries.len()
        }});
        Ok((file, staged, answer))
    }).await?;
    if let Some(staged) = staged {
        publish(&file, staged, pool, &fence)?;
    }
    Ok(answer)
}

fn stage(file: &ReviewFile, rendered: &[u8]) -> Result<StagedPlan, EvidenceError> {
    file.folder
        .stage_plan(&file.relative, &file.bytes, rendered)
        .map_err(publication_error)
}

// Keep the rename in the transaction future. A cancelled blocking worker may
// finish staging a temporary file, but it cannot publish after the locks drop.
fn publish(
    file: &ReviewFile,
    staged: StagedPlan,
    pool: &Pool,
    fence: &FenceCapture,
) -> Result<(), EvidenceError> {
    fence.with_current_binding(pool, || {
        file.folder
            .publish_staged_plan(staged, &file.bytes)
            .map_err(publication_error)
    })??;
    Ok(())
}

fn check_seat(
    record: &ReviewEvidence,
    caller: &Caller,
    coordinator: bool,
) -> Result<(), EvidenceError> {
    if record.expired_at.is_some() {
        return Err(fail("evidence_replay", "evidence is expired"));
    }
    if !record.bound() {
        return Err(EvidenceError::retry(
            "binding_pending",
            "evidence static seat binding is pending",
            json!({}),
        ));
    }
    let (session, message) = if coordinator {
        (record.coordinator_session_id, "coordinator seat required")
    } else {
        (record.writer_session_id, "writer seat required")
    };
    if session != Some(caller.session) {
        return Err(fail("unauthorized_seat", message));
    }
    Ok(())
}

async fn admitted_apply(
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
    args: &Value,
) -> Result<(ReviewEvidence, ReviewFile), EvidenceError> {
    let caller = Caller::admit(tx, request).await?;
    let id = row_id(args)?;
    let record = store::evidence(tx, caller.project, id, false).await?;
    store::lock_plan(tx, caller.project, &record.plan_path).await?;
    let caller = Caller::admit_for_publication(tx, request).await?;
    let record = store::evidence(tx, caller.project, id, true).await?;
    if !record.live() {
        return Err(fail("evidence_replay", "evidence row is no longer live"));
    }
    check_seat(&record, &caller, true)?;
    let file = ReviewFile::for_evidence(
        tx,
        request.context,
        &caller,
        &record,
        args["plan_path"].as_str(),
    )
    .await?;
    Ok((record, file))
}

fn match_intent(
    record: &ReviewEvidence,
    digest: &str,
    payload: &Value,
) -> Result<Option<Value>, EvidenceError> {
    if record
        .manifest_digest
        .as_deref()
        .is_some_and(|value| value != digest)
        || record
            .manifest_payload
            .as_ref()
            .is_some_and(|value| value != payload)
    {
        return Err(fail(
            "manifest_payload_conflict",
            "different manifest payload was already recorded for this evidence",
        ));
    }
    match record.manifest_state.as_deref() {
        Some("revoked") => Err(fail("manifest_revoked", "manifest intent was revoked")),
        Some("applied") => record.manifest_result.clone().map(Some).ok_or_else(|| {
            fail(
                "invalid_evidence_row",
                "applied manifest evidence has no result",
            )
        }),
        _ => Ok(None),
    }
}

fn approval_entries(record: &ReviewEvidence, payload: &Value) -> Result<Vec<Value>, EvidenceError> {
    validate_round_result(record.id, payload)?;
    if payload["verdict"] != "approved" {
        return Err(fail(
            "invalid_manifest",
            "manifest application requires an approved round result",
        ));
    }
    let manifest = derive(
        Path::new(&record.plan_path),
        &record.snapshot,
        &payload["routing_decisions"],
    )?;
    if payload["manifest_entries"] != json!(manifest.entries) {
        return Err(fail(
            "noncanonical_manifest",
            "round_result.manifest_entries differs from canonical derivation",
        ));
    }
    Ok(manifest.entries)
}

enum Preparation {
    Ready,
    Applied(Value),
    Revoked(EvidenceError),
}

async fn prepare_intent(
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
    args: &Value,
    digest: &str,
    payload: &Value,
) -> Result<Preparation, EvidenceError> {
    let (record, file) = admitted_apply(tx, request, args).await?;
    if let Some(result) = match_intent(&record, digest, payload)? {
        return Ok(Preparation::Applied(result));
    }
    if record.manifest_state.is_none() && record.round_result.is_some() {
        return Err(fail(
            "invalid_evidence_row",
            "manifest evidence did not enter the pending state",
        ));
    }
    let pending = record.manifest_state.as_deref() == Some("pending");
    let source = sha256(&file.bytes);
    if pending
        && record.manifest_result.as_ref().is_some_and(|hashes| {
            hashes["source_plan_hash"] == source || hashes["rendered_plan_hash"] == source
        })
    {
        return Ok(Preparation::Ready);
    }
    let entries = approval_entries(&record, payload)?;
    let outcome = match verify_reviewed(&record.sections, &file.bytes) {
        Ok(()) => {
            let rendered = render_manifest(&file.absolute(), &file.bytes, &entries)?;
            let hashes = json!({
                "source_plan_hash": source,
                "rendered_plan_hash": sha256(&rendered)
            });
            store::begin_manifest_apply(tx, &record, digest, payload, &hashes).await?;
            Preparation::Ready
        }
        Err(
            error @ EvidenceError::Rejected {
                code: "stale_plan_evidence",
                ..
            },
        ) if pending => {
            store::revoke_manifest_intent(tx, &record).await?;
            Preparation::Revoked(error)
        }
        Err(error) => return Err(error),
    };
    // Source drift while recording the intent must roll back before publication.
    block(move || {
        file.folder
            .verify_source(&file.relative, &file.bytes)
            .map_err(publication_error)
    })
    .await?;
    Ok(outcome)
}

pub(super) async fn apply_review_manifest(
    pool: &Arc<Pool>,
    request: &ReviewRequest<'_>,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let fence = pool.effective_capture();
    let payload = &args["round_result"];
    let digest = canonical_digest(payload)?;
    let preparation = fence
        .clone()
        .scope(pool.fenced_transaction(None, async |tx| {
            prepare_intent(tx, request, args, &digest, payload).await
        }))
        .await?;
    match preparation {
        Preparation::Ready => {}
        Preparation::Applied(result) => return Ok(json!({"ok": true, "result": result})),
        // Return the refusal after the transaction commits the revocation.
        Preparation::Revoked(error) => return Err(error),
    }

    fence.clone().scope(pool.fenced_transaction(None, async |tx| {
        let (record, file) = admitted_apply(tx, request, args).await?;
        if let Some(result) = match_intent(&record, &digest, payload)? {
            return Ok(json!({"ok": true, "result": result}));
        }
        let entries = approval_entries(&record, payload)?;
        let Some(hashes) = &record.manifest_result else {
            return Err(fail("invalid_evidence_row", "pending manifest hashes are missing"));
        };
        if record.manifest_state.as_deref() != Some("pending") {
            return Err(fail("evidence_replay", "manifest intent is no longer pending"));
        }
        let hashes = hashes.clone();
        let (file, staged) = block(move || {
            let source = sha256(&file.bytes);
            if hashes["rendered_plan_hash"] == source {
                return Ok((file, None));
            }
            if hashes["source_plan_hash"] != source {
                return Err(stale());
            }
            let rendered = render_manifest(&file.absolute(), &file.bytes, &entries)?;
            if hashes["rendered_plan_hash"] != sha256(&rendered) {
                return Err(stale());
            }
            let staged = stage(&file, &rendered)?;
            Ok((file, Some(staged)))
        }).await?;
        if let Some(staged) = staged {
            publish(&file, staged, pool, &fence)?;
        } else {
            fence.with_current_binding(pool, || {
                file.folder.verify_source(&file.relative, &file.bytes).map_err(publication_error)?;
                file.folder.sync_plan_parent(&file.relative).map_err(publication_error)
            })??;
        }
        let result = json!({"evidence_id": record.id.to_string(), "manifest_digest": digest, "applied": true});
        store::complete_manifest_apply(tx, &record, &result).await?;
        Ok(json!({"ok": true, "result": result}))
    })).await
}

fn checkpoint_result<'a>(
    record: &'a ReviewEvidence,
    args: &'a Value,
) -> Result<&'a Value, EvidenceError> {
    if record.session_id.is_none() {
        return Err(fail(
            "not_interactive_evidence",
            "V1 checkpoints are only valid for interactive evidence",
        ));
    }
    let supplied = args.get("round_result").filter(|value| !value.is_null());
    let stored = record.round_result.as_ref();
    if let Some(result) = supplied {
        validate_round_result(record.id, result)?;
    }
    if supplied
        .zip(stored)
        .is_some_and(|(left, right)| left != right)
    {
        return Err(fail(
            "round_result_conflict",
            "supplied round result conflicts with durable evidence intent",
        ));
    }
    supplied.or(stored).ok_or_else(|| {
        fail(
            "missing_round_result",
            "round_result is required until a durable approval intent exists",
        )
    })
}

pub(super) fn render_changelog(
    record: &ReviewEvidence,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let checkpoint = render_checkpoint(record, checkpoint_result(record, args)?)?;
    let checkpoint = std::str::from_utf8(&checkpoint).expect("rendered JSON is UTF-8");
    Ok(json!({"ok": true, "evidence_id": record.id.to_string(), "checkpoint": checkpoint}))
}

pub(super) async fn write_review(
    pool: &Arc<Pool>,
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
    record: &ReviewEvidence,
    verb: Verb,
    args: &Value,
    guard: &mut Option<Arc<PlanFolder>>,
) -> Result<Value, EvidenceError> {
    let context = request.context;
    let caller = Caller::admit_for_publication(tx, request).await?;
    check_seat(record, &caller, false)?;
    let file = ReviewFile::for_evidence(tx, context, &caller, record, None).await?;
    *guard = Some(Arc::clone(&file.folder));
    let fence = pool.effective_capture();
    let (file, staged, answer) = match verb {
        Verb::AppendChangelog => {
            let result = checkpoint_result(record, args)?;
            if result["verdict"] != "needs_review" {
                verify_reviewed(&record.sections, &file.bytes)?;
            }
            let rendered = render_checkpoint(record, result)?;
            let id = record.id;
            let prose = args["prose"].as_str().unwrap_or_default().to_owned();
            block(move || {
                let updated = gobby_plans::review::append_round_entry(
                    &file.absolute(),
                    &file.bytes,
                    &prose,
                    &rendered,
                )?;
                let staged = updated
                    .as_deref()
                    .map(|bytes| stage(&file, bytes))
                    .transpose()?;
                let checkpoint = std::str::from_utf8(&rendered).expect("rendered JSON is UTF-8");
                let answer = json!({
                    "ok": true, "evidence_id": id.to_string(), "applied": updated.is_some(),
                    "checkpoint": checkpoint
                });
                Ok((file, staged, answer))
            })
            .await?
        }
        Verb::ApplyRepairs => {
            if record.finalized_at.is_none() {
                return Err(fail(
                    "evidence_not_finalized",
                    "finalize the rejection checkpoint before applying repairs",
                ));
            }
            let result = record.round_result.clone().unwrap_or(Value::Null);
            if result["verdict"] != "needs_review" {
                return Err(fail(
                    "not_rejection_round",
                    "repairs apply only to needs_review rounds",
                ));
            }
            let accepted = args["accepted_finding_ids"].clone();
            let id = record.id;
            block(move || {
                let outcome = gobby_plans::review::apply_repairs(&file.absolute(), &file.bytes, &result, &accepted)?;
                let changed = outcome.bytes != file.bytes;
                let staged = changed.then(|| stage(&file, &outcome.bytes)).transpose()?;
                let answer = json!({"ok": true, "evidence_id": id.to_string(), "changed": changed,
                    "applied": outcome.applied, "skipped": outcome.skipped, "diff": outcome.diff,
                    "plan_hash_before": sha256(&file.bytes), "plan_hash_after": sha256(&outcome.bytes)});
                Ok((file, staged, answer))
            }).await?
        }
        _ => return Err(fail("review_evidence_failed", "invalid review write")),
    };
    if let Some(staged) = staged {
        publish(&file, staged, pool, &fence)?;
    }
    Ok(answer)
}
