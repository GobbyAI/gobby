use std::sync::Arc;

use gobby_core::mcp::ToolDefinition;
use gobby_core::postgres_pool::Pool;
use serde_json::json;

use super::{recorded, tool};

pub(super) fn lifecycle(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        tool::<CloseTask, _, _>(pool, "close_task", CLOSE_DESCRIPTION, CLOSE_BRIEF, |_, _, _| async {
            Ok(json!({"success": false, "error": "closure_snapshot_unavailable"}))
        }),
        tool::<RepairClosedCandidate, _, _>(
            pool,
            "repair_closed_candidate",
            REPAIR_DESCRIPTION,
            REPAIR_BRIEF,
            |_, _, _| async {
                Ok(json!({"success": false, "error": "closed_candidate_repair_refused"}))
            },
        ),
    ]
}

pub(super) fn attestations(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<RecordAttestation, _, _>(
        pool,
        "record_attestation",
        ATTESTATION_DESCRIPTION,
        ATTESTATION_BRIEF,
        |_, _, _| async { Ok(json!({"error": "Attestation recording is unavailable."})) },
    )]
}

const CLOSE_DESCRIPTION: &str = "Close a task when its active definition's selected task_close rules allow it. Rules evaluate authenticated attestations and task facts. commit_sha optionally links a commit atomically with closure. preview=true evaluates the same policy without changing task state and returns policy and snapshot revisions.";
recorded!(CloseTask, r####"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference (#N, path, or UUID)."},"reason":{"type":"string","minLength":1,"maxLength":120,"default":"done"},"changes_summary":{"type":"string"},"superseded_by":{"type":"string","minLength":1,"description":"Optional related task ref or commit SHA, exposed to closure policy."},"commit_sha":{"type":"string","minLength":1},"project_path":{"type":"string"},"preview":{"type":"boolean","default":false},"expected_closure_revision":{"type":"string","description":"Require this snapshot_revision from an earlier preview."},"response_detail":{"type":"string","enum":["concise","diagnostic"],"default":"concise"}},"required":["task_id"],"additionalProperties":false}"####);
const CLOSE_BRIEF: &str = "Close a task when its active definition's selected task_close rules allow it. Requires: task_id";

const REPAIR_DESCRIPTION: &str = "Correct a CLOSED/VALID task's commit marker to the exact full candidate from its original completed VALID close review. Defaults to read-only preview. Apply preserves closure, review evidence and all links, and records a transactional lifecycle audit.";
recorded!(RepairClosedCandidate, r####"{"type":"object","properties":{"task_id":{"type":"string"},"review_id":{"type":"string"},"expected_closed_commit_sha":{"type":"string"},"reason":{"type":"string","minLength":20},"project_path":{"type":"string"},"preview":{"type":"boolean","default":true}},"required":["task_id","review_id","expected_closed_commit_sha","reason"],"additionalProperties":false}"####);
const REPAIR_BRIEF: &str = "Correct a CLOSED/VALID task's commit marker to the exact full candidate from its original completed ";

const ATTESTATION_DESCRIPTION: &str = "Append authenticated task evidence.";
recorded!(RecordAttestation, r####"{"$defs":{"EvidenceReference":{"additionalProperties":false,"properties":{"scheme":{"maxLength":128,"minLength":1,"title":"Scheme","type":"string"},"value":{"maxLength":8192,"minLength":1,"title":"Value","type":"string"}},"required":["scheme","value"],"title":"EvidenceReference","type":"object"},"JsonValue":{}},"additionalProperties":false,"description":"Bound new requests without imposing new size limits on historical evidence.","properties":{"kind":{"maxLength":128,"minLength":1,"title":"Kind","type":"string"},"result":{"maxLength":128,"minLength":1,"title":"Result","type":"string"},"summary":{"maxLength":65536,"minLength":1,"title":"Summary","type":"string"},"evidence":{"additionalProperties":{"$ref":"#/$defs/JsonValue"},"title":"Evidence","type":"object"},"reference":{"anyOf":[{"$ref":"#/$defs/EvidenceReference"},{"type":"null"}],"default":null},"supersedes_id":{"anyOf":[{"type":"string"},{"type":"null"}],"default":null,"title":"Supersedes Id"},"idempotency_key":{"anyOf":[{"maxLength":128,"minLength":1,"type":"string"},{"type":"null"}],"default":null,"title":"Idempotency Key"},"task_id":{"type":"string","minLength":1}},"required":["kind","result","summary","task_id"],"title":"AttestationSubmission","type":"object"}"####);
const ATTESTATION_BRIEF: &str =
    "Append authenticated task evidence. Requires: kind, result, summary, task_id";
