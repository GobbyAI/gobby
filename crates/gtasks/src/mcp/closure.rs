use std::{path::Path, sync::Arc};

use gobby_core::family::FramePublisher;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::admission::AdmissionPolicy;
use crate::attestations::{AttestationRefusal, record_attestation, record_attestation_with_probe};
use crate::close::envelope::{
    CloseEnvelope, ForeignClosePaths, archive_closed_plans, finalize,
    prepare_close_envelope_with_ownership,
};
use crate::close::repair::{RepairRefusal, RepairRequest, repair_closed_candidate};
use crate::close::{CloseRefusal, validate_reason};
use crate::closure::ClosureEvaluator;
use crate::write::claim_transfer::CheckoutProbe;

use super::{
    Arguments, TASKS_DESCRIPTION, TASKS_SERVER, evidence, pool_failure, raised, recorded, scope,
    tool,
};

/// Local daemon dependencies for the dormant MCP close candidate.
pub struct CloseCandidateServices {
    pub machine: Uuid,
    pub evaluator: Arc<dyn ClosureEvaluator>,
    pub ownership: Arc<dyn ForeignClosePaths>,
    pub admission: Arc<dyn AdmissionPolicy>,
    pub publisher: Option<Arc<dyn FramePublisher>>,
}

pub(super) struct Attestations {
    pub pool: Arc<Pool>,
    pub policy: Arc<dyn AdmissionPolicy>,
    pub checkout: Option<(Uuid, Arc<dyn CheckoutProbe>)>,
}

impl ToolFamily for Attestations {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            attestations(&self.pool, &self.policy, self.checkout.clone()),
        )
    }
}

pub(super) struct Lifecycle {
    pub pool: Arc<Pool>,
    pub services: Arc<CloseCandidateServices>,
}

impl ToolFamily for Lifecycle {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            lifecycle(&self.pool, &self.services),
        )
    }
}

fn lifecycle(pool: &Arc<Pool>, services: &Arc<CloseCandidateServices>) -> Vec<ToolDefinition> {
    let machine = services.machine;
    let services = Arc::clone(services);
    vec![
        tool::<CloseTask, _, _>(
            pool,
            "close_task",
            CLOSE_DESCRIPTION,
            CLOSE_BRIEF,
            move |pool, context, arguments| close(pool, Arc::clone(&services), context, arguments),
        ),
        tool::<RepairClosedCandidate, _, _>(
            pool,
            "repair_closed_candidate",
            REPAIR_DESCRIPTION,
            REPAIR_BRIEF,
            move |pool, context, arguments| repair(pool, machine, context, arguments),
        ),
    ]
}

fn verified_session(context: &ToolContext) -> Option<(&str, &str)> {
    let (session, project) = match context.caller.as_ref()? {
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        } => (session_id.as_str(), project_id.as_str()),
        _ => return None,
    };
    (context.session_id.as_deref() == Some(session)
        && context.project_id.as_deref() == Some(project))
    .then_some((session, project))
}

fn close_response(task: &str, preview: bool, diagnostic: bool) -> Value {
    let mut response = json!({
        "success": false,
        "task_id": task,
        "preview": preview,
        "can_close": false,
        "closed": false,
        "blocking_reasons": [],
        "policy_revision": null,
        "snapshot_revision": null,
        "commit_shas": [],
        "candidate_commit_sha": null
    });
    if diagnostic {
        response["facts"] = json!({});
    }
    response
}

fn refuse(mut response: Value, code: &str, message: impl ToString) -> Value {
    response["success"] = json!(false);
    response["can_close"] = json!(false);
    response["error"] = json!(code);
    response["message"] = json!(message.to_string());
    response
}

fn close_refusal(response: Value, error: &CloseRefusal) -> Value {
    match error {
        CloseRefusal::Transaction(_) => {
            // A storage error can name the hub's endpoint, so no log line here quotes one.
            tracing::warn!(target: "gobby.tasks", "close storage failed");
            refuse(
                response,
                error.code(),
                "Task storage is temporarily unavailable.",
            )
        }
        CloseRefusal::Blocked(decision) => {
            refuse(response, error.code(), decision.blockers.join("; "))
        }
        CloseRefusal::Stale(_) => refuse(
            response,
            error.code(),
            "Task, evidence or policy changed since preview; retry close_task.",
        ),
        CloseRefusal::CrossProject => refuse(
            response,
            "invalid_session",
            "Close requires a same-project session.",
        ),
        _ => refuse(response, error.code(), error),
    }
}

async fn close(
    pool: Arc<Pool>,
    services: Arc<CloseCandidateServices>,
    context: ToolContext,
    arguments: Arguments<CloseTask>,
) -> Result<Value, ToolError> {
    let reference = arguments.str("task_id").unwrap_or_default();
    let preview = arguments.bool("preview").unwrap_or(false);
    let diagnostic = arguments.str("response_detail") == Some("diagnostic");
    let mut response = close_response(reference, preview, diagnostic);
    let reason = arguments.str("reason").unwrap_or("done");
    if let Err(error) = validate_reason(reason) {
        return Ok(close_refusal(response, &error));
    }
    let Some((session, project)) = verified_session(&context) else {
        return Ok(refuse(
            response,
            "no_session_context",
            "close_task requires an active session.",
        ));
    };
    let task_id = {
        let client = pool.get().await.map_err(pool_failure)?;
        match scope::task_id(&client, &context, reference, Some(project)).await? {
            Ok(id) => id,
            Err(error) => return Ok(refuse(response, "task_not_found", error)),
        }
    };
    response["task_id"] = json!(task_id);
    let machine = services.machine.to_string();
    let request = CloseEnvelope {
        task_id: &task_id,
        session_id: Some(session),
        machine_id: &machine,
        reason,
        commit_sha: arguments.str("commit_sha"),
        project_path: arguments.str("project_path").map(Path::new),
        superseded_by: arguments.str("superseded_by"),
        expected_closure_revision: arguments.str("expected_closure_revision"),
    };
    let ownership = services.ownership.as_ref();
    let prepared = match prepare_close_envelope_with_ownership(&pool, &request, ownership).await {
        Ok(prepared) => prepared,
        Err(error) => return Ok(close_refusal(response, &error)),
    };
    let snapshot = &prepared.snapshot;
    let already_closed = snapshot.task["state"]["is_closed"] == true;
    if let Some(commits) = snapshot
        .facts
        .get("commit_shas")
        .or_else(|| snapshot.task.get("commits"))
    {
        response["commit_shas"] = commits.clone();
    }
    if let Some(candidate) = snapshot
        .facts
        .get("candidate_commit_sha")
        .or_else(|| snapshot.task.get("closed_commit_sha"))
    {
        response["candidate_commit_sha"] = candidate.clone();
    }
    if already_closed && request.expected_closure_revision.is_none() {
        response["success"] = json!(true);
        response["can_close"] = json!(true);
        response["closed"] = json!(!preview);
        return Ok(response);
    }
    if diagnostic {
        response["facts"] = json!(snapshot.facts);
    }
    let evaluator = services.evaluator.as_ref();
    let decision = match evaluator
        .evaluate(snapshot, &prepared.agent, &prepared.rules)
        .await
    {
        Ok(decision) => decision,
        Err(_) => {
            tracing::warn!(target: "gobby.tasks", "close policy evaluation failed");
            return Ok(close_refusal(response, &CloseRefusal::Unevaluated));
        }
    };
    response["blocking_reasons"] = json!(decision.blockers);
    response["policy_revision"] = json!(decision.policy_revision);
    response["snapshot_revision"] = json!(decision.snapshot_revision);
    if request
        .expected_closure_revision
        .is_some_and(|expected| expected != decision.snapshot_revision)
        || already_closed
    {
        return Ok(close_refusal(response, &CloseRefusal::Stale(task_id)));
    }
    if !decision.allowed {
        return Ok(close_refusal(response, &CloseRefusal::Blocked(decision)));
    }
    response["success"] = json!(true);
    response["can_close"] = json!(true);
    if preview {
        return Ok(response);
    }
    let bound = CloseEnvelope {
        expected_closure_revision: Some(&decision.snapshot_revision),
        ..request
    };
    match finalize(
        &pool,
        &bound,
        evaluator,
        services.publisher.as_deref(),
        Some(ownership),
        arguments.str("changes_summary").unwrap_or_default(),
    )
    .await
    {
        Ok(committed) => {
            response["closed"] = json!(true);
            let Some((closed, stamp)) = committed else {
                return Ok(response);
            };
            let mut tasks = closed.closed_ancestors.clone();
            tasks.push(closed.task_id);
            archive_closed_plans(Arc::clone(&pool), tasks, stamp, machine).await;
            if !closed.closed_ancestors.is_empty() {
                match closed_ancestor_summaries(&pool, &closed.closed_ancestors).await {
                    Ok(summaries) if !summaries.is_empty() => {
                        response["closed_ancestors"] = json!(summaries);
                    }
                    Ok(_) => {}
                    Err(_) => {
                        tracing::warn!(target: "gobby.tasks", "closed ancestor summaries unavailable")
                    }
                }
            }
            Ok(response)
        }
        Err(error) => Ok(close_refusal(response, &error)),
    }
}

async fn closed_ancestor_summaries(pool: &Pool, ids: &[String]) -> Result<Vec<Value>, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let rows = client
        .query(
            "SELECT t.id::text, t.seq_num, t.title
           FROM unnest($1::text[]) WITH ORDINALITY AS ids(id, position)
           JOIN tasks t ON t.id = ids.id::uuid ORDER BY ids.position",
            &[&ids],
        )
        .await
        .map_err(raised)?;
    rows.iter()
        .map(|row| {
            let id: &str = row.try_get(0).map_err(raised)?;
            let seq: Option<i32> = row.try_get(1).map_err(raised)?;
            let title: &str = row.try_get(2).map_err(raised)?;
            let reference = seq.map_or_else(|| id.to_owned(), |seq| format!("#{seq}"));
            Ok(json!({"id": id, "ref": reference, "title": title}))
        })
        .collect()
}

async fn repair(
    pool: Arc<Pool>,
    machine: Uuid,
    context: ToolContext,
    arguments: Arguments<RepairClosedCandidate>,
) -> Result<Value, ToolError> {
    let refusal = |message: String| {
        json!({
            "success": false,
            "error": "closed_candidate_repair_refused",
            "message": message,
        })
    };
    let Some((caller, _)) = verified_session(&context) else {
        return Ok(refusal(
            "A task, original close review and active caller are required.".into(),
        ));
    };
    let request = RepairRequest {
        task_id: arguments.str("task_id").unwrap_or_default(),
        review_id: arguments.str("review_id").unwrap_or_default(),
        expected_closed_commit_sha: arguments
            .str("expected_closed_commit_sha")
            .unwrap_or_default(),
        reason: arguments.str("reason").unwrap_or_default(),
        project_path: arguments.str("project_path"),
        preview: arguments.bool("preview").unwrap_or(true),
    };
    match repair_closed_candidate(&pool, &machine.to_string(), caller, &request).await {
        Ok(result) => Ok(result),
        Err(RepairRefusal::Refused(message)) => Ok(refusal(message)),
        Err(RepairRefusal::Database) => Err(storage_failure()),
    }
}

fn storage_failure() -> ToolError {
    tracing::warn!(target: "gobby.tasks", "task tool storage failed");
    raised("Task storage is temporarily unavailable.")
}

fn attestations(
    pool: &Arc<Pool>,
    policy: &Arc<dyn AdmissionPolicy>,
    checkout: Option<(Uuid, Arc<dyn CheckoutProbe>)>,
) -> Vec<ToolDefinition> {
    let policy = Arc::clone(policy);
    vec![
        tool::<RecordAttestation, _, _>(
            pool,
            "record_attestation",
            ATTESTATION_DESCRIPTION,
            ATTESTATION_BRIEF,
            move |pool, context, arguments| {
                attest(
                    pool,
                    Arc::clone(&policy),
                    context,
                    arguments,
                    checkout.clone(),
                )
            },
        )
        .input_schema_title("AttestationSubmission"),
    ]
}

async fn attest(
    pool: Arc<Pool>,
    policy: Arc<dyn AdmissionPolicy>,
    context: ToolContext,
    arguments: Arguments<RecordAttestation>,
    checkout: Option<(Uuid, Arc<dyn CheckoutProbe>)>,
) -> Result<Value, ToolError> {
    let mut submission = arguments.0;
    let task = submission.remove("task_id").unwrap_or_default();
    let task_id = {
        let client = pool.get().await.map_err(pool_failure)?;
        match evidence::evidence_task(&client, &context, task.as_str().unwrap_or_default()).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        }
    };
    let Some((caller, _)) = verified_session(&context) else {
        return Ok(json!({"error": "task evidence requires an authenticated project session"}));
    };
    let recorded = match checkout.as_ref() {
        Some((machine, probe)) => {
            record_attestation_with_probe(
                &pool,
                policy.as_ref(),
                caller,
                &task_id,
                submission,
                Some((*machine, probe.as_ref())),
            )
            .await
        }
        None => record_attestation(&pool, policy.as_ref(), caller, &task_id, submission).await,
    };
    match recorded {
        Ok(result) => Ok(result),
        Err(AttestationRefusal::Refused(message)) => Ok(json!({"error": message})),
        Err(AttestationRefusal::Database) => Err(storage_failure()),
    }
}

const CLOSE_DESCRIPTION: &str = "Close a task when its active definition's selected task_close rules allow it. Rules evaluate authenticated attestations and task facts. commit_sha optionally links a commit atomically with closure. preview=true evaluates the same policy without changing task state and returns policy and snapshot revisions.";
recorded!(
    CloseTask,
    r####"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference (#N, path, or UUID)."},"reason":{"type":"string","minLength":1,"maxLength":120,"default":"done"},"changes_summary":{"type":"string"},"superseded_by":{"type":"string","minLength":1,"description":"Optional related task ref or commit SHA, exposed to closure policy."},"commit_sha":{"type":"string","minLength":1},"project_path":{"type":"string"},"preview":{"type":"boolean","default":false},"expected_closure_revision":{"type":"string","description":"Require this snapshot_revision from an earlier preview."},"response_detail":{"type":"string","enum":["concise","diagnostic"],"default":"concise"}},"required":["task_id"],"additionalProperties":false}"####
);
const CLOSE_BRIEF: &str = "Close a task when its active definition's selected task_close rules allow it. Requires: task_id";

const REPAIR_DESCRIPTION: &str = "Correct a CLOSED/VALID task's commit marker to the exact full candidate from its original completed VALID close review. Defaults to read-only preview. Apply preserves closure, review evidence and all links, and records a transactional lifecycle audit.";
recorded!(
    RepairClosedCandidate,
    r####"{"type":"object","properties":{"task_id":{"type":"string"},"review_id":{"type":"string"},"expected_closed_commit_sha":{"type":"string"},"reason":{"type":"string","minLength":20},"project_path":{"type":"string"},"preview":{"type":"boolean","default":true}},"required":["task_id","review_id","expected_closed_commit_sha","reason"],"additionalProperties":false}"####
);
const REPAIR_BRIEF: &str = "Correct a CLOSED/VALID task's commit marker to the exact full candidate from its original completed ";

const ATTESTATION_DESCRIPTION: &str = "Append authenticated task evidence.";
recorded!(
    RecordAttestation,
    r####"{"$defs":{"EvidenceReference":{"additionalProperties":false,"properties":{"scheme":{"maxLength":128,"minLength":1,"title":"Scheme","type":"string"},"value":{"maxLength":8192,"minLength":1,"title":"Value","type":"string"}},"required":["scheme","value"],"title":"EvidenceReference","type":"object"},"JsonValue":{}},"additionalProperties":false,"description":"Bound new requests without imposing new size limits on historical evidence.","properties":{"kind":{"maxLength":128,"minLength":1,"title":"Kind","type":"string"},"result":{"maxLength":128,"minLength":1,"title":"Result","type":"string"},"summary":{"maxLength":65536,"minLength":1,"title":"Summary","type":"string"},"evidence":{"additionalProperties":{"$ref":"#/$defs/JsonValue"},"title":"Evidence","type":"object"},"reference":{"anyOf":[{"$ref":"#/$defs/EvidenceReference"},{"type":"null"}],"default":null},"supersedes_id":{"anyOf":[{"type":"string"},{"type":"null"}],"default":null,"title":"Supersedes Id"},"idempotency_key":{"anyOf":[{"maxLength":128,"minLength":1,"type":"string"},{"type":"null"}],"default":null,"title":"Idempotency Key"},"task_id":{"type":"string","minLength":1}},"required":["kind","result","summary","task_id"],"title":"AttestationSubmission","type":"object"}"####
);
const ATTESTATION_BRIEF: &str =
    "Append authenticated task evidence. Requires: kind, result, summary, task_id";
