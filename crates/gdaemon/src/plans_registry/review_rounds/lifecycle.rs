use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::completed_sections::LandingRoots;
use gobby_plans::document::decode_plan;
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::plan_validation::{
    PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
};
use gobby_plans::review::store::{self, Capture, ReviewEvidence};
use gobby_plans::review::{
    EvidenceError, build_section_manifest, parse_checkpoints, validate_round_result,
    verify_checkpoint,
};
use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
use serde_json::{Value, json};
use uuid::Uuid;

use super::access::{Caller, LIVE, ReviewFile, block, invalid_path, require_project};

fn no_binding() -> EvidenceError {
    EvidenceError::retry(
        "binding_pending",
        "evidence static seat binding is pending",
        Value::Null,
    )
}

fn reviewer_required() -> EvidenceError {
    EvidenceError::refusal("unauthorized_seat", "reviewer seat required")
}

fn invalid_seats() -> EvidenceError {
    EvidenceError::refusal(
        "invalid_seats",
        "review seats must be distinct live sessions in the project",
    )
}

fn replay() -> EvidenceError {
    EvidenceError::refusal("evidence_replay", "evidence row is no longer live")
}

fn owner(record: &ReviewEvidence, caller: &Caller) -> bool {
    record.session_id == Some(caller.session)
}

fn terminal_lease(record: &ReviewEvidence) -> bool {
    record.live()
        && !record.bound()
        && record
            .lease_expires_at
            .is_none_or(|expires| expires <= Utc::now())
}

pub(super) async fn prepare(
    pool: &Arc<Pool>,
    tx: &Transaction<'_>,
    context: &ToolContext,
    caller: &Caller,
    args: &Value,
    guard: &mut Option<Arc<PlanFolder>>,
) -> Result<Value, EvidenceError> {
    require_project(tx, context, caller, args).await?;
    if !args["task_id"].is_null() || !args["stage"].is_null() {
        return Err(EvidenceError::refusal(
            "invalid_attempt_binding",
            "native review preparation requires an admitted reviewer session",
        ));
    }
    if !args["session_id"].is_null()
        && args["session_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            != Some(caller.session)
    {
        return Err(reviewer_required());
    }
    let round_number = args["round_number"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            EvidenceError::refusal(
                "invalid_round_number",
                "round_number must be a positive integer",
            )
        })?;
    let path = args["plan_path"].as_str().ok_or_else(invalid_path)?;
    let file = ReviewFile::open(tx, context, caller, Path::new(path)).await?;
    let stored = PlanFolder::stored_path(&file.relative);
    let relative = stored.to_str().ok_or_else(invalid_path)?;
    let absolute = file.absolute();
    let source = absolute.to_str().ok_or_else(invalid_path)?;
    *guard = Some(Arc::clone(&file.folder));
    store::lock_plan(tx, caller.project, relative).await?;
    let mut attempts = store::attempts(tx, caller.project, relative).await?;
    reconcile_checkpoints(tx, &file.bytes, &mut attempts).await?;
    let pending = attempts
        .iter()
        .filter(|record| {
            owner(record, caller)
                && record.finalized_at.is_some()
                && record.lesson_mint_status.as_deref() == Some("pending")
        })
        .map(|record| {
            json!({
                "evidence_id": record.id.to_string(), "round_number": record.round_number,
                "round_result": record.round_result
            })
        })
        .collect::<Vec<_>>();
    if !pending.is_empty() {
        return Ok(EvidenceError::with_details(
            "pending_lesson_mint",
            "interactive approval lessons must be checkpointed before another round",
            json!({"pending": pending}),
        )
        .answer());
    }
    let matches = |record: &ReviewEvidence| {
        owner(record, caller)
            && record.round_number == round_number
            && record
                .source_plan_path
                .as_deref()
                .is_none_or(|path| path == source)
            && record.snapshot == file.bytes
    };
    if let Some(active) = attempts.iter().find(|record| record.live()) {
        if !active.bound()
            && matches(active)
            && !terminal_lease(active)
            && active.round_result.is_none()
        {
            return Ok(active.prepared_answer());
        }
        if active.round_result.is_some() || !terminal_lease(active) {
            return Err(EvidenceError::retry(
                "review_round_active",
                "another plan review round is active for this plan",
                json!({"evidence_id": active.id.to_string()}),
            ));
        }
        store::expire(tx, active).await?;
    }
    if let Some(record) = attempts
        .iter()
        .find(|record| record.finalized_at.is_some() && matches(record))
    {
        return Ok(record.prepared_answer());
    }
    let file = validate_capture(Arc::clone(pool), caller, file)
        .await?
        .verify()
        .await?;
    let sections = build_section_manifest(&file.bytes)?;
    let decoded = decode_plan(&file.bytes)
        .map_err(|_| EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8"))?;
    let record = store::insert(
        tx,
        Capture {
            project_id: caller.project,
            session_id: caller.session,
            plan_path: relative,
            source_plan_path: source,
            plan_hash: &decoded.source_hash,
            sections: &sections,
            snapshot: &file.bytes,
            round_number,
        },
    )
    .await?;
    Ok(record.prepared_answer())
}

async fn reconcile_checkpoints(
    tx: &Transaction<'_>,
    bytes: &[u8],
    attempts: &mut [ReviewEvidence],
) -> Result<(), EvidenceError> {
    let conflict = || {
        EvidenceError::refusal(
            "checkpoint_reconciliation_error",
            "review checkpoint does not match evidence for this plan",
        )
    };
    for checkpoint in parse_checkpoints(bytes)? {
        let record = attempts
            .iter_mut()
            .find(|record| record.id == checkpoint.evidence_id)
            .ok_or_else(conflict)?;
        if record.plan_hash != checkpoint.plan_hash
            || record.round_number != checkpoint.round_number
            || (record.finalized_at.is_none() && record.session_id != Some(checkpoint.session_id))
            || record
                .round_result
                .as_ref()
                .is_some_and(|result| result != &checkpoint.round_result)
        {
            return Err(conflict());
        }
        // An older unbound attempt can only be recovered from corroborating durable intent.
        // A file checkpoint alone must never confer the authority to finalize evidence.
        if record.live() && !record.bound() {
            let result = record.round_result.as_ref().ok_or_else(conflict)?;
            validate_round_result(record.id, result)?;
            require_applied_approval(record, result)?;
            verify_checkpoint(record, result, bytes)?;
            *record = store::finalize(tx, record, result).await?;
        }
    }
    Ok(())
}

async fn validate_capture(
    pool: Arc<Pool>,
    caller: &Caller,
    file: ReviewFile,
) -> Result<ReviewFile, EvidenceError> {
    let machine = caller.machine;
    let project = caller.project;
    let runtime = tokio::runtime::Handle::current();
    block(move || {
        let refusal = || {
            EvidenceError::refusal(
                "plan_validation_failed",
                "Plan must pass deterministic validation before review evidence is created",
            )
        };
        let path = file.absolute();
        let root = file.folder.checkout_root();
        let roots = file
            .folder
            .checkout_identity()
            .and_then(|identity| LandingRoots::verify(root, identity));
        let result = runtime.block_on(validate_plan_through_completion(
            &pool,
            project,
            &path,
            &file.bytes,
            None,
            roots,
        ));
        let PlanCompletionOutcome::Ready(ready) = result else {
            return Err(refusal());
        };
        let project_id = project.to_string();
        let context = ProjectContext {
            id: ContextValue::Text(project_id.clone()),
            project_path: ContextValue::Text(root.to_string_lossy().into_owned()),
            ..ProjectContext::default()
        };
        let index = HubSymbolIndex::from_pool(pool, runtime, machine);
        let validation = ready.validate(
            Some(&context),
            Some(&index),
            &PlanValidationOptions {
                expected_project_id: Some(&project_id),
                require_symbol_validation: ready.structure.has_manifest_entries,
                consumer_coverage_blocking: false,
            },
        );
        if !validation.valid() {
            return Err(refusal());
        }
        Ok(file)
    })
    .await
}

pub(super) async fn bind(
    tx: &Transaction<'_>,
    caller: &Caller,
    record: ReviewEvidence,
    file: Option<ReviewFile>,
    args: &Value,
) -> Result<Value, EvidenceError> {
    if !owner(&record, caller) {
        return Err(EvidenceError::refusal(
            "unauthorized_seat",
            "only the evidence owner may bind seats",
        ));
    }
    let writer = participant(args, "writer_session_id")?;
    let coordinator = participant(args, "coordinator_session_id")?;
    if !record.live() {
        return Err(replay());
    }
    if record.bound() {
        if record.writer_session_id == Some(writer)
            && record.coordinator_session_id == Some(coordinator)
        {
            return Ok(binding_answer(&record));
        }
        return Err(EvidenceError::refusal(
            "evidence_already_bound",
            "static seats are immutable",
        ));
    }
    if record.source_plan_path.is_none()
        && !args["plan_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_absolute())
    {
        return Err(EvidenceError::refusal(
            "invalid_plan_path",
            "legacy evidence requires an absolute plan_path",
        ));
    }
    let seats = BTreeSet::from([caller.session, writer, coordinator]);
    let ids = seats.iter().copied().collect::<Vec<_>>();
    if seats.len() != 3 || live_sessions(tx, caller.project, &ids).await? != seats {
        return Err(invalid_seats());
    }
    let file = file.ok_or_else(invalid_path)?;
    if file.bytes != record.snapshot {
        return Err(EvidenceError::refusal(
            "stale_snapshot",
            "plan bytes differ from reviewed evidence",
        ));
    }
    let file = file.verify().await?;
    let source = file.absolute();
    let source = source.to_str().ok_or_else(invalid_path)?;
    Ok(binding_answer(
        &store::bind(tx, &record, writer, coordinator, source).await?,
    ))
}

fn participant(args: &Value, field: &str) -> Result<Uuid, EvidenceError> {
    args[field]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(invalid_seats)
}

fn binding_answer(record: &ReviewEvidence) -> Value {
    json!({
        "ok": true, "evidence_id": record.id.to_string(),
        "reviewer_session_id": record.session_id.map(|id| id.to_string()),
        "writer_session_id": record.writer_session_id.map(|id| id.to_string()),
        "coordinator_session_id": record.coordinator_session_id.map(|id| id.to_string())
    })
}

async fn live_sessions(
    tx: &Transaction<'_>,
    project: Uuid,
    ids: &[Uuid],
) -> Result<BTreeSet<Uuid>, EvidenceError> {
    let rows = tx
        .query(
            "SELECT id, status FROM sessions WHERE project_id = $1 AND id = ANY($2)
             ORDER BY id FOR UPDATE",
            &[&project, &ids],
        )
        .await?;
    let mut live = BTreeSet::new();
    for row in &rows {
        if LIVE.contains(&row.try_get::<_, &str>("status")?) {
            live.insert(row.try_get("id")?);
        }
    }
    Ok(live)
}

pub(super) async fn expire(
    tx: &Transaction<'_>,
    caller: &Caller,
    record: ReviewEvidence,
    spawn_failed: bool,
) -> Result<Value, EvidenceError> {
    if record.finalized_at.is_some() {
        return Err(EvidenceError::refusal(
            "evidence_finalized",
            "finalized evidence cannot be expired",
        ));
    }
    let record = if record.expired_at.is_some() {
        record
    } else {
        if let (Some(reviewer), Some(writer), Some(coordinator)) = (
            record.session_id,
            record.writer_session_id,
            record.coordinator_session_id,
        ) {
            let seats = [reviewer, writer, coordinator];
            let live = live_sessions(tx, caller.project, &seats).await?;
            if live.len() == seats.len() {
                return Err(EvidenceError::retry(
                    "attempt_still_live",
                    "all static review seats are live",
                    Value::Null,
                ));
            }
            if !seats.contains(&caller.session) && !live.is_empty() {
                return Err(EvidenceError::refusal(
                    "unauthorized_seat",
                    "bound seat required",
                ));
            }
        } else {
            if record.round_result.is_some() && record.manifest_state.as_deref() != Some("revoked")
            {
                return Err(EvidenceError::refusal(
                    "durable_result_present",
                    "evidence with a durable round result must be reconciled",
                ));
            }
            if !terminal_lease(&record) && !(spawn_failed && owner(&record, caller)) {
                return Err(EvidenceError::retry(
                    "attempt_still_live",
                    "evidence attempt is still live",
                    Value::Null,
                ));
            }
        }
        store::expire(tx, &record).await?
    };
    Ok(json!({
        "ok": true, "evidence_id": record.id.to_string(),
        "expired_at": record.expired_at.map(|time| time.to_rfc3339())
    }))
}

pub(super) async fn finalize(
    tx: &Transaction<'_>,
    caller: &Caller,
    record: ReviewEvidence,
    file: Option<ReviewFile>,
    result: &Value,
) -> Result<Value, EvidenceError> {
    require_reviewer(&record, caller)?;
    validate_round_result(record.id, result)?;
    if record
        .round_result
        .as_ref()
        .is_some_and(|stored| stored != result)
    {
        return Err(EvidenceError::refusal(
            "round_result_conflict",
            "supplied round result conflicts with durable evidence intent",
        ));
    }
    let record = if record.finalized_at.is_some() && record.round_result.as_ref() == Some(result) {
        record
    } else {
        if !record.live() {
            return Err(replay());
        }
        require_applied_approval(&record, result)?;
        let file = file.ok_or_else(invalid_path)?;
        let result_copy = result.clone();
        let (record, file) = block(move || {
            verify_checkpoint(&record, &result_copy, &file.bytes)?;
            Ok((record, file))
        })
        .await?;
        file.verify().await?;
        store::finalize(tx, &record, result).await?
    };
    Ok(json!({
        "ok": true, "evidence_id": record.id.to_string(),
        "round_result": record.round_result, "lesson_mint_status": record.lesson_mint_status
    }))
}

fn require_applied_approval(record: &ReviewEvidence, result: &Value) -> Result<(), EvidenceError> {
    if result["verdict"] == "approved"
        && (record.manifest_state.as_deref() != Some("applied")
            || record.round_result.as_ref() != Some(result))
    {
        return Err(EvidenceError::refusal(
            "durable_result_required",
            "approval requires the durable applied manifest intent",
        ));
    }
    Ok(())
}

fn require_reviewer(record: &ReviewEvidence, caller: &Caller) -> Result<(), EvidenceError> {
    if !record.bound() {
        return Err(no_binding());
    }
    if !owner(record, caller) || record.writer_session_id == Some(caller.session) {
        return Err(reviewer_required());
    }
    Ok(())
}

pub(super) async fn mint(
    tx: &Transaction<'_>,
    caller: &Caller,
    record: ReviewEvidence,
    args: &Value,
) -> Result<Value, EvidenceError> {
    require_reviewer(&record, caller)?;
    let status = args["status"]
        .as_str()
        .filter(|status| matches!(*status, "minted" | "failed" | "none"))
        .ok_or_else(|| {
            EvidenceError::refusal(
                "invalid_lesson_mint_status",
                "status must be minted, failed, or none",
            )
        })?;
    let detail = &args["detail"];
    let invalid = || {
        EvidenceError::refusal(
            "invalid_lesson_mint_state",
            "lesson mint checkpoint requires a finalized approval row",
        )
    };
    if record.finalized_at.is_none() || record.approval_result.is_none() || !detail.is_object() {
        return Err(invalid());
    }
    let record = match record.lesson_mint_status.as_deref() {
        Some("pending" | "failed") => store::mint_checkpoint(tx, &record, status, detail).await?,
        Some(previous)
            if previous == status && record.lesson_mint_detail.as_ref() == Some(detail) =>
        {
            record
        }
        Some("minted" | "none") => {
            return Err(EvidenceError::refusal(
                "lesson_mint_conflict",
                "lesson mint has already been checkpointed",
            ));
        }
        _ => return Err(invalid()),
    };
    Ok(json!({
        "ok": true, "evidence_id": record.id.to_string(),
        "lesson_mint_status": record.lesson_mint_status, "lesson_mint_detail": record.lesson_mint_detail
    }))
}
