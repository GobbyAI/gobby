use std::io::Cursor;

use gobby_sessions::execution_chain::runner_outcomes::{
    runner_reported_failures, runner_reported_success,
};
use gobby_sessions::transcripts::raw_read::EvidenceSnapshot;
use gobby_workflows::evidence::command_equivalence::wrapped_validation_command;
use gobby_workflows::evidence::notice::notice_fields;
use gobby_workflows::evidence::outcomes::{
    ToolExecution, extract_outcome, extract_output, tool_execution,
};
use gobby_workflows::evidence::output_retention::deliver_output;
use gobby_workflows::evidence::policy::{RecoveryState, credit_candidate};
use gobby_workflows::evidence::receipt::{
    BackgroundReceipt, background_receipt, resolve_background_notice,
};
use gobby_workflows::evidence::snapshot_cache::{CacheEntry, plan_store};
use gobby_workflows::evidence::snapshots::resume_from_checkpoint;
use gobby_workflows::evidence::tool_errors::{ToolFailureObservation, observe_tool_failure};
use gobby_workflows::evidence::{
    EvidenceReadUnavailable, EvidenceRefusal, ReverseRequest, SuffixRequest,
    TranscriptEvidenceReads, TranscriptHandle, TranscriptScope,
};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceCase {
    NoticeFields,
    ParseReceipt,
    ResolveNotice,
    Outcome,
    Denial,
    Output,
    RecoveredOutput,
    RunnerReport,
    Wrapper,
    SnapshotSuffix,
    SnapshotCache,
    OpenToolError,
    RecoveryCredit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    ReadUnavailable,
    ScopeDenied,
    PendingRecovery { boundary: u64 },
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    ReverseRows(Value),
    ReadSuffix(Value),
}

pub type Outcome = Result<Value, Failure>;
pub type Reader<'a> = &'a mut dyn FnMut(Invocation) -> Outcome;

/// Adapts the scripted reads to the evidence seam: a reply becomes the transcript bytes
/// the production reader would have opened, and every decision stays in the crate.
struct ScriptedTranscript<'a, 'b> {
    read: &'a mut Reader<'b>,
}

impl TranscriptEvidenceReads for ScriptedTranscript<'_, '_> {
    fn open_reverse(
        &mut self,
        request: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        let rows = (self.read)(Invocation::ReverseRows(json!({
            "session": request.scope.session, "transcript": request.scope.transcript,
            "needle": request.needle, "chunk_bytes": request.chunk_bytes
        })))
        .map_err(|_| EvidenceReadUnavailable)?;
        // The reply is newest first; the file holds rows oldest first.
        let mut lines: Vec<String> = rows
            .as_array()
            .into_iter()
            .flatten()
            .map(Value::to_string)
            .collect();
        lines.reverse();
        Ok(Box::new(Cursor::new(lines.join("\n").into_bytes())))
    }

    fn open_suffix(
        &mut self,
        request: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        let reply = (self.read)(Invocation::ReadSuffix(json!({
            "session": request.scope.session, "transcript": request.scope.transcript,
            "tail_start": request.tail_start, "tail_len": request.tail_len,
            "suffix_start": request.suffix_start
        })))
        .map_err(|_| EvidenceReadUnavailable)?;
        let size = reply["file_bytes"]
            .as_u64()
            .ok_or(EvidenceReadUnavailable)?;
        let mut file = vec![0; usize::try_from(size).map_err(|_| EvidenceReadUnavailable)?];
        place(&mut file, request.tail_start, &reply["tail"]);
        place(&mut file, request.suffix_start, &reply["suffix"]);
        Ok(Box::new(Cursor::new(file)))
    }
}

/// Writes a scripted text at its file offset, dropping bytes past the file's end.
fn place(file: &mut [u8], start: u64, text: &Value) {
    let bytes = text.as_str().unwrap_or("").as_bytes();
    let start = usize::try_from(start).unwrap_or(usize::MAX);
    for (offset, byte) in bytes.iter().enumerate() {
        if let Some(slot) = start
            .checked_add(offset)
            .and_then(|index| file.get_mut(index))
        {
            *slot = *byte;
        }
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn scope(value: &Value) -> TranscriptScope {
    TranscriptScope {
        session: text(&value["session"]).to_owned(),
        transcript: text(&value["transcript"]).to_owned(),
        provider: text(&value["provider"]).to_owned(),
    }
}

/// The comparison shape the reds pin. The identity is the private dedup key, read here only
/// to compare it; src renders nothing public but `PublicDiagnostic`.
fn observation_json(observation: &ToolFailureObservation) -> Value {
    let Some(identity) = observation.identity() else {
        return json!({"wrapper_echo": true, "recorded": false, "public_diagnostics": ""});
    };
    let mut shape = json!({
        "tool": identity.tool, "target": identity.target, "wrapper_echo": false,
        "public_diagnostics": observation.public_diagnostics().to_json()
    });
    if let ToolFailureObservation::Succeeded { .. } = observation {
        shape["resolved"] = json!(true);
    }
    shape
}

fn refusal(refusal: EvidenceRefusal) -> Failure {
    match refusal {
        EvidenceRefusal::ScopeDenied => Failure::ScopeDenied,
        EvidenceRefusal::PendingRecovery { boundary } => Failure::PendingRecovery { boundary },
    }
}

pub fn run(case: EvidenceCase, input: Value, mut read: Reader<'_>) -> Outcome {
    let mut reads = ScriptedTranscript { read: &mut read };
    Ok(match case {
        EvidenceCase::NoticeFields => notice_fields(text(&input)).map_or(Value::Null, |fields| {
            json!({
                "task-id": fields.task_id, "tool-use-id": fields.tool_use_id,
                "output-file": fields.output_file, "status": fields.status,
                "summary": fields.summary
            })
        }),
        EvidenceCase::ParseReceipt => background_receipt(&input).map_or(
            Value::Null,
            |receipt| json!({"job_id": receipt.job_id, "output_path": receipt.output_path}),
        ),
        EvidenceCase::ResolveNotice => {
            let receipt = BackgroundReceipt {
                job_id: input["receipt"]["job_id"].as_str().map(str::to_owned),
                output_path: input["receipt"]["output_path"].as_str().map(str::to_owned),
            };
            resolve_background_notice(
                &mut reads,
                &scope(&input["scope"]),
                text(&input["requested_session"]),
                text(&input["tool_use_id"]),
                &receipt,
            )
            .map_err(refusal)?
            .map_or(Value::Null, |notice| {
                json!({
                    "row_uuid": notice.row_uuid, "tool_use_id": notice.tool_use_id,
                    "job_id": notice.job_id, "output_path": notice.output_path,
                    "status": notice.status, "exit_code": notice.exit_code
                })
            })
        }
        EvidenceCase::Outcome => {
            let (outcome, exit_code, unknown_reason) = extract_outcome(
                &input["result"],
                input["output"].as_str(),
                input["aggregate_status_is_trustworthy"]
                    .as_bool()
                    .unwrap_or(true),
            );
            json!({"outcome": outcome.as_str(), "exit_code": exit_code, "unknown_reason": unknown_reason})
        }
        EvidenceCase::Denial => json!(match tool_execution(
            &input["result"],
            input["source"].as_str()
        ) {
            ToolExecution::Executed => "executed",
            ToolExecution::Unexecuted => "unexecuted",
            ToolExecution::Unknown => "unknown",
        }),
        EvidenceCase::Output => {
            let (output, truncated) = extract_output(&input["result"]);
            json!({"text": output, "truncated": truncated})
        }
        EvidenceCase::RecoveredOutput => {
            let (output, truncated) = deliver_output(
                input["prior"].as_str(),
                input["prior_truncated"].as_bool().unwrap_or(false),
                input["text"].as_str(),
                false,
                input["appends"].as_bool().unwrap_or(false),
            );
            json!({"output": output, "truncated": truncated})
        }
        EvidenceCase::RunnerReport => json!({
            "success": runner_reported_success(input.as_str()),
            "failure": runner_reported_failures(input.as_str())
        }),
        EvidenceCase::Wrapper => json!(wrapped_validation_command(text(&input["command"]), None)),
        EvidenceCase::SnapshotSuffix => {
            let snapshot = EvidenceSnapshot {
                watermark: input["watermark"].as_i64().unwrap_or(-1),
                tail_len: input["tail_len"].as_i64().unwrap_or(-1),
                tail_sha256: text(&input["tail_sha256"]).to_owned(),
            };
            resume_from_checkpoint(&mut reads, &scope(&input), &snapshot)
                .map_err(|_| Failure::ReadUnavailable)?
                .map_or(Value::Null, |resumed| {
                    json!({
                        "watermark": resumed.watermark, "lines": resumed.lines,
                        "has_partial_tail": resumed.has_partial_tail,
                        "tail": String::from_utf8_lossy(&resumed.tail)
                    })
                })
        }
        EvidenceCase::SnapshotCache => {
            let entries: Vec<CacheEntry> = input["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| CacheEntry {
                    id: text(&entry["id"]).to_owned(),
                    mtime_ns: entry["mtime_ns"].as_i64().unwrap_or(0),
                    bytes: entry["bytes"].as_u64().unwrap_or(0),
                })
                .collect();
            let plan = plan_store(input["payload_bytes"].as_u64().unwrap_or(0), &entries);
            json!({"stored": plan.stored, "evicted": plan.evicted})
        }
        EvidenceCase::OpenToolError => observation_json(&observe_tool_failure(&input)),
        EvidenceCase::RecoveryCredit => {
            let recovery = match input["recovery"].as_str() {
                Some("pending") => RecoveryState::Pending {
                    boundary: input["boundary"].as_u64().unwrap_or(0),
                },
                _ => RecoveryState::Clear,
            };
            credit_candidate(recovery).map_err(refusal)?;
            input["candidate"].clone()
        }
    })
}
