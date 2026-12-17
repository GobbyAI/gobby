//! Dormant persistence for node-reported sandbox metadata.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

const MERGE_REPORT: &str = "
    UPDATE agent_runs
    SET resume_metadata_json = jsonb_set(
        COALESCE(resume_metadata_json, '{}'::jsonb), '{sandbox}',
        CASE WHEN jsonb_typeof(resume_metadata_json -> 'sandbox') = 'object'
            THEN resume_metadata_json -> 'sandbox'
            ELSE '{}'::jsonb
        END || $3::jsonb
            || jsonb_build_object('report_revision', $4::text::numeric)
            || CASE WHEN $5::boolean THEN '{\"report_final\":true}'::jsonb ELSE '{}'::jsonb END,
        true
    ), updated_at = clock_timestamp()
    WHERE id = $1 AND machine_id = $2
      AND (resume_metadata_json -> 'sandbox' ->> 'report_final') IS DISTINCT FROM 'true'
      AND (
          $5::boolean OR (
              COALESCE((resume_metadata_json -> 'sandbox' ->> 'report_revision')::numeric, 0)
                  < $4::text::numeric
              AND CASE WHEN jsonb_typeof(resume_metadata_json -> 'sandbox') = 'object'
                  THEN ((resume_metadata_json -> 'sandbox') - ARRAY['report_revision', 'report_final'])
                      IS DISTINCT FROM $3::jsonb
                  ELSE true
              END
          )
      )
";

/// Validated counts from an agent or a final record with redacted exit events.
pub struct ReportedSandbox<'a> {
    pub run_id: &'a str,
    pub runtime_version: &'a str,
    pub policy_schema_version: u64,
    pub policy_hash: &'a str,
    pub violation_count: u64,
    pub violation_count_truncated: bool,
    pub denial_operations: &'a BTreeMap<String, u64>,
    pub recent_violations: Option<&'a [Value]>,
}

/// Apply records for the verified reporting machine. The caller supplies live
/// agents first and final exits second, including a redacted event slice for
/// each final record. Each update commits independently.
pub async fn apply_sandbox_records(
    pool: &Pool,
    machine: Uuid,
    revision: u64,
    entries: &[ReportedSandbox<'_>],
) -> Result<(), TransactionError> {
    let revision = revision.to_string();
    for entry in entries {
        let Ok(run) = Uuid::parse_str(entry.run_id) else {
            continue;
        };
        let mut patch = json!({
            "backend": "srt",
            "enforced": true,
            "runtime_version": entry.runtime_version,
            "policy_schema_version": entry.policy_schema_version,
            "policy_hash": entry.policy_hash,
            "violation_count": entry.violation_count,
            "denial_operations": entry.denial_operations,
        });
        if entry.violation_count_truncated {
            patch["violation_count_truncated"] = Value::Bool(true);
        }
        if let Some(events) = entry.recent_violations {
            patch["recent_violations"] = json!(events);
        }
        // The UPDATE rechecks finality and revision after concurrent writes. A
        // final record may be older than the most recent live counts.
        let final_record = entry.recent_violations.is_some();
        pool.transaction(None, async |tx| {
            tx.execute(
                MERGE_REPORT,
                &[&run, &machine, &patch, &revision, &final_record],
            )
            .await?;
            Ok::<(), TransactionError>(())
        })
        .await?;
    }
    Ok(())
}
