use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::completed_sections::LandingRoots;
use gobby_plans::document::decode_plan;
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::plan_validation::{
    PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
};
use gobby_plans::review::store::{self, Capture, CaptureBinding, ReviewEvidence};
use gobby_plans::review::{
    EvidenceError, SectionHash, build_section_manifest, parse_checkpoints, validate_round_result,
    verify_checkpoint,
};
use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
use serde_json::{Value, json};
use uuid::Uuid;

use super::ReviewRequest;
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
    request: &ReviewRequest<'_>,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let (caller, binding, round_number, file) = pool
        .read_snapshot(async |tx| {
            let caller = Caller::admit(tx, request).await?;
            require_project(tx, request.context, &caller, args).await?;
            let binding = capture_binding(&caller, args)?;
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
            let file = ReviewFile::open(tx, request.context, &caller, Path::new(path)).await?;
            Ok::<_, EvidenceError>((caller, binding, round_number, file))
        })
        .await?;
    let guard = Arc::clone(&file.folder);
    let capture = validate_capture(Arc::clone(pool), &caller, file).await?;
    let answer = pool
        .fenced_transaction(None, async |tx| {
            publish_capture(tx, request, &caller, binding, round_number, capture).await
        })
        .await;
    drop(guard);
    answer
}

fn capture_binding<'a>(
    caller: &Caller,
    args: &'a Value,
) -> Result<CaptureBinding<'a>, EvidenceError> {
    let invalid = || {
        EvidenceError::refusal(
            "invalid_attempt_binding",
            "review preparation requires a session or a task and stage",
        )
    };
    match (&args["task_id"], &args["stage"], &args["session_id"]) {
        (Value::Null, Value::Null, Value::Null) => Ok(CaptureBinding::Session(caller.session)),
        (Value::Null, Value::Null, session) => {
            if session.as_str().and_then(|id| Uuid::parse_str(id).ok()) != Some(caller.session) {
                return Err(reviewer_required());
            }
            Ok(CaptureBinding::Session(caller.session))
        }
        (Value::String(task_id), Value::String(stage), Value::Null) if !stage.is_empty() => {
            let task_id = Uuid::parse_str(task_id).map_err(|_| invalid())?;
            Ok(CaptureBinding::Stage { task_id, stage })
        }
        _ => Err(invalid()),
    }
}

fn same_binding(record: &ReviewEvidence, binding: CaptureBinding<'_>) -> bool {
    match binding {
        CaptureBinding::Session(session) => record.session_id == Some(session),
        CaptureBinding::Stage { task_id, stage } => {
            record.session_id.is_none()
                && record.task_id == Some(task_id)
                && record.stage.as_deref() == Some(stage)
        }
    }
}

async fn publish_capture(
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
    caller: &Caller,
    binding: CaptureBinding<'_>,
    round_number: i32,
    capture: CheckedCapture,
) -> Result<Value, EvidenceError> {
    let CheckedCapture { file, validation } = capture;
    let stored = PlanFolder::stored_path(&file.relative);
    let relative = stored.to_str().ok_or_else(invalid_path)?;
    let absolute = file.absolute();
    let source = absolute.to_str().ok_or_else(invalid_path)?;
    store::lock_plan(tx, caller.project, relative).await?;
    let mut attempts = store::attempts(tx, caller.project, relative).await?;
    Caller::admit_for_publication(tx, request).await?;
    if let CaptureBinding::Stage { task_id, .. } = binding
        && tx
            .query_opt(
                "SELECT id FROM tasks WHERE id = $1 AND project_id = $2 FOR SHARE",
                &[&task_id, &caller.project],
            )
            .await?
            .is_none()
    {
        return Err(EvidenceError::refusal(
            "invalid_attempt_binding",
            "stage-bound task must belong to the review project",
        ));
    }
    let file = file.verify().await?;
    reconcile_checkpoints(tx, &file.bytes, &mut attempts).await?;
    let pending = attempts
        .iter()
        .filter(|record| {
            matches!(binding, CaptureBinding::Session(session) if record.session_id == Some(session))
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
        same_binding(record, binding)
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
    let ValidatedCapture {
        plan_hash,
        sections,
    } = validation?;
    let record = store::insert(
        tx,
        Capture {
            project_id: caller.project,
            binding,
            plan_path: relative,
            source_plan_path: source,
            plan_hash: &plan_hash,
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

struct CheckedCapture {
    file: ReviewFile,
    validation: Result<ValidatedCapture, EvidenceError>,
}

struct ValidatedCapture {
    plan_hash: String,
    sections: Vec<SectionHash>,
}

async fn validate_capture(
    pool: Arc<Pool>,
    caller: &Caller,
    file: ReviewFile,
) -> Result<CheckedCapture, EvidenceError> {
    let machine = caller.machine;
    let project = caller.project;
    let runtime = tokio::runtime::Handle::current();
    block(move || {
        let validation = (|| {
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
            let result = ready.validate(
                Some(&context),
                Some(&index),
                &PlanValidationOptions {
                    expected_project_id: Some(&project_id),
                    require_symbol_validation: ready.structure.has_manifest_entries,
                    consumer_coverage_blocking: false,
                },
            );
            if !result.valid() {
                return Err(refusal());
            }
            let sections = build_section_manifest(&file.bytes)?;
            let plan_hash = decode_plan(&file.bytes)
                .map_err(|_| {
                    EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8")
                })?
                .source_hash;
            Ok(ValidatedCapture {
                plan_hash,
                sections,
            })
        })();
        // Replays do not require the bytes to pass a later run of validation.
        Ok(CheckedCapture { file, validation })
    })
    .await
}

pub(super) async fn bind(
    tx: &Transaction<'_>,
    request: &ReviewRequest<'_>,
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
        Caller::admit_for_publication(tx, request).await?;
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
    let ids = [caller.session, writer, coordinator];
    let seats = BTreeSet::from(ids);
    if seats.len() != 3 {
        return Err(invalid_seats());
    }
    let live = live_sessions(tx, caller.project, &ids).await?;
    Caller::admit_for_publication(tx, request).await?;
    if live != seats {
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
    // Lock the caller with the participants in one order before checking machine ownership.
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
    request: &ReviewRequest<'_>,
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
    let seats = match (
        record.session_id,
        record.writer_session_id,
        record.coordinator_session_id,
    ) {
        (Some(reviewer), Some(writer), Some(coordinator)) => Some([reviewer, writer, coordinator]),
        _ => None,
    };
    let live = match seats {
        Some([reviewer, writer, coordinator]) if record.expired_at.is_none() => {
            let ids = [caller.session, reviewer, writer, coordinator];
            live_sessions(tx, caller.project, &ids).await?
        }
        _ => BTreeSet::new(),
    };
    Caller::admit_for_publication(tx, request).await?;
    let record = if record.expired_at.is_some() {
        record
    } else {
        if let Some(seats) = seats {
            if seats.iter().all(|seat| live.contains(seat)) {
                return Err(EvidenceError::retry(
                    "attempt_still_live",
                    "all static review seats are live",
                    Value::Null,
                ));
            }
            if !seats.contains(&caller.session) && seats.iter().any(|seat| live.contains(seat)) {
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
