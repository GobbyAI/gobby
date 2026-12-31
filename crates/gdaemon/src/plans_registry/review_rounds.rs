//! Native review tools mounted with the dormant plan registry.

mod access;
mod lifecycle;
mod mutations;
mod schema;

use std::path::Path;
use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::review::store::{self, ReviewEvidence};
use gobby_plans::review::{
    EvidenceError, changed_reviewed_sections, complexity, coverage_attestation, render_manifest,
    verify_reviewed,
};
use gobby_plans::validation::{PlanStructure, validate_implementation_structure};
use serde_json::{Value, json};
use uuid::Uuid;

use access::{Caller, ReviewFile, block};

#[derive(Clone, Copy)]
enum Verb {
    Prepare,
    Snapshot,
    Bind,
    Coverage,
    Finalize,
    Expire,
    Mint,
    Verify,
    DeriveReviewManifest,
    ApplyReviewManifest,
    DeriveHandoffManifest,
    ApplyHandoffManifest,
    ApplyRepairs,
    RenderChangelog,
    AppendChangelog,
}

impl Verb {
    fn read_only(self) -> bool {
        matches!(
            self,
            Self::Snapshot
                | Self::Coverage
                | Self::Verify
                | Self::DeriveReviewManifest
                | Self::DeriveHandoffManifest
                | Self::RenderChangelog
        )
    }
}

struct ReviewRequest<'a> {
    context: &'a ToolContext,
    max_plan_bytes: u64,
}

pub(super) fn definitions<'a>(
    pool: &'a Arc<Pool>,
    config: &'a tokio::sync::watch::Receiver<gobby_core::family::ConfigEpoch>,
) -> impl Iterator<Item = ToolDefinition> + 'a {
    [
        Verb::Prepare,
        Verb::Snapshot,
        Verb::Bind,
        Verb::Expire,
        Verb::Verify,
        Verb::Coverage,
        Verb::Finalize,
        Verb::Mint,
        Verb::DeriveReviewManifest,
        Verb::ApplyReviewManifest,
        Verb::DeriveHandoffManifest,
        Verb::ApplyHandoffManifest,
        Verb::ApplyRepairs,
        Verb::RenderChangelog,
        Verb::AppendChangelog,
    ]
    .into_iter()
    .map(move |verb| {
        let pool = Arc::clone(pool);
        let config = config.clone();
        let (name, description, input_schema) = schema::definition(verb);
        ToolDefinition::from_input_schema(name, description, input_schema, move |context, args| {
            let limit = gobby_core::config::plan_file_limit::effective(
                config
                    .borrow()
                    .active_values
                    .get(gobby_core::config::plan_file_limit::KEY),
            );
            dispatch(Arc::clone(&pool), verb, context, args, limit)
        })
        .read_only(verb.read_only())
    })
}

async fn dispatch(
    pool: Arc<Pool>,
    verb: Verb,
    context: ToolContext,
    args: Value,
    max_plan_bytes: u64,
) -> Result<Value, ToolError> {
    let request = ReviewRequest {
        context: &context,
        max_plan_bytes,
    };
    let mut guard = None;
    let answer = if matches!(verb, Verb::Coverage) {
        read_coverage(&pool, &request, args).await
    } else if verb.read_only() {
        pool.read_snapshot(async |tx| read(tx, verb, &request, &args).await)
            .await
    } else if matches!(verb, Verb::Prepare) {
        lifecycle::prepare(&pool, &request, &args).await
    } else if matches!(verb, Verb::ApplyReviewManifest) {
        mutations::apply_review_manifest(&pool, &request, &args).await
    } else {
        pool.fenced_transaction(None, async |tx| {
            write(&pool, tx, verb, &request, &args, &mut guard).await
        })
        .await
    };
    Ok(answer.unwrap_or_else(|error| error.answer()))
}

fn row_id(args: &Value) -> Result<Uuid, EvidenceError> {
    args["evidence_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(EvidenceError::not_found)
}

async fn write(
    pool: &Arc<Pool>,
    tx: &Transaction<'_>,
    verb: Verb,
    request: &ReviewRequest<'_>,
    args: &Value,
    guard: &mut Option<Arc<PlanFolder>>,
) -> Result<Value, EvidenceError> {
    let context = request.context;
    let caller = Caller::admit(tx, request).await?;
    if matches!(verb, Verb::ApplyHandoffManifest) {
        return mutations::apply_handoff(pool, tx, request, &caller, args, guard).await;
    }
    let id = row_id(args)?;
    let record = store::evidence(tx, caller.project, id, false).await?;
    let same_reviewer = record.session_id == Some(caller.session);
    let bind_file = matches!(verb, Verb::Bind) && same_reviewer && !record.bound() && record.live();
    let finalize_file =
        matches!(verb, Verb::Finalize) && same_reviewer && record.bound() && record.live();
    let file = if bind_file || finalize_file {
        let file =
            ReviewFile::for_evidence(tx, context, &caller, &record, args["plan_path"].as_str())
                .await?;
        *guard = Some(Arc::clone(&file.folder));
        Some(file)
    } else {
        None
    };
    store::lock_plan(tx, caller.project, &record.plan_path).await?;
    let record = store::evidence(tx, caller.project, id, true).await?;
    match verb {
        Verb::Bind => lifecycle::bind(tx, request, &caller, record, file, args).await,
        Verb::Finalize => {
            Caller::admit_for_publication(tx, request).await?;
            lifecycle::finalize(tx, &caller, record, file, &args["round_result"]).await
        }
        Verb::Expire => {
            lifecycle::expire(tx, request, &caller, record, args["spawn_failed"] == true).await
        }
        Verb::Mint => {
            Caller::admit_for_publication(tx, request).await?;
            lifecycle::mint(tx, &caller, record, args).await
        }
        Verb::ApplyRepairs | Verb::AppendChangelog => {
            mutations::write_review(pool, tx, request, &record, verb, args, guard).await
        }
        _ => Err(EvidenceError::refusal(
            "review_evidence_failed",
            "invalid review write",
        )),
    }
}

async fn read(
    tx: &Transaction<'_>,
    verb: Verb,
    request: &ReviewRequest<'_>,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let context = request.context;
    let caller = Caller::admit(tx, request).await?;
    if matches!(verb, Verb::DeriveHandoffManifest) {
        return mutations::derive_handoff(tx, context, &caller, args).await;
    }
    let record = store::evidence(tx, caller.project, row_id(args)?, false).await?;
    match verb {
        Verb::Snapshot => {
            let prior = store::previous_finalized(tx, &record).await?;
            block(move || snapshot(record, prior)).await
        }
        Verb::Verify => {
            let file =
                ReviewFile::for_evidence(tx, context, &caller, &record, args["plan_path"].as_str())
                    .await?;
            block(move || {
                verify_reviewed(&record.sections, &file.bytes)?;
                Ok(json!({"ok": true, "evidence_id": record.id.to_string(), "fresh": true}))
            })
            .await
        }
        Verb::DeriveReviewManifest => {
            let routing = args["routing_decisions"].clone();
            block(move || Ok(mutations::derive_review(&record, &routing))).await
        }
        Verb::RenderChangelog => mutations::render_changelog(&record, args),
        _ => Err(EvidenceError::refusal(
            "review_evidence_failed",
            "invalid review read",
        )),
    }
}

async fn read_coverage(
    pool: &Pool,
    request: &ReviewRequest<'_>,
    submission: Value,
) -> Result<Value, EvidenceError> {
    let (record, folder): (ReviewEvidence, Arc<PlanFolder>) = pool
        .read_snapshot(async |tx| {
            let caller = Caller::admit(tx, request).await?;
            let record = store::evidence(tx, caller.project, row_id(&submission)?, false).await?;
            let (folder, _) =
                ReviewFile::evidence_location(tx, request.context, &caller, &record, None).await?;
            Ok::<_, EvidenceError>((record, folder))
        })
        .await?;
    block(move || coverage(&record, &folder, &submission)).await
}

fn snapshot(record: ReviewEvidence, prior: Option<ReviewEvidence>) -> Result<Value, EvidenceError> {
    let snapshot = std::str::from_utf8(&record.snapshot)
        .map_err(|_| EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8"))?;
    let changed = prior.as_ref().map_or_else(Vec::new, |row| {
        changed_reviewed_sections(&row.sections, &record.sections)
    });
    let shape = complexity(&structure(&record)?, changed.len());
    Ok(json!({
        "ok": true, "evidence_id": record.id.to_string(), "plan_hash": record.plan_hash,
        "sections": record.sections, "snapshot": snapshot,
        "changed_section_ids": changed, "review_complexity": shape
    }))
}

fn structure(record: &ReviewEvidence) -> Result<PlanStructure<'_>, EvidenceError> {
    validate_implementation_structure(Path::new(&record.plan_path), &record.snapshot, None).map_err(
        |_| {
            EvidenceError::refusal(
                "invalid_plan_snapshot",
                "stored plan snapshot failed structure validation",
            )
        },
    )
}

fn coverage(
    record: &ReviewEvidence,
    folder: &PlanFolder,
    args: &Value,
) -> Result<Value, EvidenceError> {
    let routing = args["shadow_manifest_status"]["routing_decisions"]
        .as_object()
        .ok_or_else(|| {
            EvidenceError::refusal(
                "invalid_shadow_manifest",
                "shadow_manifest_status.routing_decisions must be an object",
            )
        })?;
    let structure = structure(record)?;
    let entries = gobby_plans::expansion::derive_manifest_entries(&structure, routing)
        .map_err(|message| json!([{"code": "invalid_routing_decisions", "message": message}]))
        .and_then(|entries| {
            render_manifest(Path::new(&record.plan_path), &record.snapshot, &entries).map_err(
                |error| {
                    let answer = error.answer();
                    json!([{"code": answer["error"], "message": answer["message"]}])
                },
            )?;
            Ok(entries)
        });
    let attestation = coverage_attestation(record, folder, &structure, args, entries)?;
    Ok(json!({"ok": true, "coverage_attestation": attestation}))
}
