//! Offline comparison and repair of the session token ledger.

mod storage;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::tool_error_text::sanitize_record_text;
use uuid::Uuid;

use crate::hook_rows::HookUsage;
use crate::refs::{resolve_project, resolve_session_ref};
use crate::store::session_row;
use crate::transcript_processing::RETENTION;
use crate::transcripts::protocol::TokenUsage;
use crate::usage_ledger::{
    TokenEvent, hold_ledger, repair_keyed_events, session_totals, upsert_runs, write_session_usage,
};

/// Select all sessions with a transcript, or resolve one session reference.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    All,
    Session(&'a str),
}

pub struct Options<'a> {
    pub scope: Scope<'a>,
    pub project: Option<&'a str>,
    pub current_project: Option<Uuid>,
    /// The verified local machine for repair. A report needs no machine identity.
    pub repair_on: Option<Uuid>,
}

#[derive(Default)]
pub struct AuditOutput {
    pub stdout: String,
    pub stderr: String,
    pub failed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("{0}")]
    Input(String),
    #[error("Session ran on machine {0}. Run the repair on that machine.")]
    ForeignMachine(String),
    #[error("Could not read or repair the token event ledger.")]
    Database(#[from] TransactionError),
    #[error("Could not read or repair the token event ledger.")]
    Worker(#[from] tokio::task::JoinError),
}

#[derive(Default)]
struct Summary {
    audited: usize,
    stale: usize,
    missing: usize,
    repaired: usize,
}

struct SessionAudit {
    stale: usize,
    missing: usize,
    usage_mismatch: bool,
    stale_runs: usize,
    missing_runs: usize,
    runs: String,
    repaired: bool,
}

impl SessionAudit {
    fn has_drift(&self) -> bool {
        self.stale > 0
            || self.missing > 0
            || self.usage_mismatch
            || self.stale_runs > 0
            || self.missing_runs > 0
    }

    fn report(&self, id: Uuid, fix: bool, summary: &mut Summary, output: &mut String) {
        summary.audited += 1;
        summary.stale += usize::from(self.stale > 0 || self.stale_runs > 0);
        summary.missing +=
            usize::from(self.missing > 0 || self.usage_mismatch || self.missing_runs > 0);
        summary.repaired += usize::from(self.repaired);
        if self.has_drift() {
            let mismatch = if self.usage_mismatch { "True" } else { "False" };
            let _ = writeln!(
                output,
                "{id}: stale={} missing={} usage_mismatch={mismatch} stale_runs={} missing_runs={} {}",
                self.stale, self.missing, self.stale_runs, self.missing_runs, self.runs,
            );
            if self.repaired {
                output.push_str("  repaired\n");
            }
        } else if !fix {
            let _ = writeln!(output, "{id}: ok {}", self.runs);
        }
    }
}

/// Resolve scope before opening the first repair transaction.
pub async fn audit(pool: &Pool, options: Options<'_>) -> Result<AuditOutput, AuditError> {
    let sessions = pool
        .read_snapshot(async |tx| select_sessions(tx, &options).await)
        .await?;
    let mut output = AuditOutput::default();
    let mut summary = Summary::default();
    let fix = options.repair_on.is_some();
    for (id, project) in sessions {
        let result = if let Some(machine) = options.repair_on {
            pool.transaction(None, async |tx| {
                audit_session(tx, id, project, Some(machine)).await
            })
            .await
        } else {
            pool.read_snapshot(async |tx| audit_session(tx, id, project, None).await)
                .await
        };
        match result {
            Ok(result) => result.report(id, fix, &mut summary, &mut output.stdout),
            Err(AuditError::Input(error)) => {
                let _ = writeln!(output.stderr, "{id}: {}", sanitize_record_text(&error));
            }
            Err(error @ AuditError::ForeignMachine(_)) => {
                let _ = writeln!(
                    output.stderr,
                    "{id}: {}",
                    sanitize_record_text(&error.to_string())
                );
                output.failed |= matches!(options.scope, Scope::Session(_));
            }
            Err(error) => {
                let _ = writeln!(output.stderr, "{id}: {error}");
                output.failed = true;
                return Ok(output);
            }
        }
    }
    let _ = write!(
        output.stdout,
        "audited={} stale={} missing={}",
        summary.audited, summary.stale, summary.missing
    );
    if fix {
        let _ = write!(output.stdout, " repaired={}", summary.repaired);
    }
    output.stdout.push('\n');
    Ok(output)
}

async fn select_sessions(
    tx: &Transaction<'_>,
    options: &Options<'_>,
) -> Result<Vec<(Uuid, Uuid)>, AuditError> {
    let project = match options.project {
        Some(reference) => Some(
            resolve_project(tx, reference)
                .await?
                .ok_or_else(|| AuditError::Input(format!("Project not found: {reference}")))?,
        ),
        None => None,
    };
    match options.scope {
        Scope::All => tx
            .query(
                "SELECT id, project_id FROM sessions WHERE transcript_path IS NOT NULL
                   AND source != 'system' AND ($1::uuid IS NULL OR project_id = $1)
                 ORDER BY updated_at DESC",
                &[&project],
            )
            .await?
            .iter()
            .map(|row| {
                let id = row.try_get(0).map_err(TransactionError::from)?;
                let project = row.try_get(1).map_err(TransactionError::from)?;
                Ok((id, project))
            })
            .collect(),
        Scope::Session(reference) => {
            let project = project.or(options.current_project);
            let id = resolve_session_ref(tx, reference, project)
                .await?
                .or_python_error(reference, project)
                .map_err(AuditError::Input)?;
            let row = session_row(tx, id)
                .await?
                .ok_or_else(|| AuditError::Input(format!("Session {id} not found")))?;
            Ok(vec![(id, row.project_id)])
        }
    }
}

async fn audit_session(
    tx: &Transaction<'_>,
    id: Uuid,
    project: Uuid,
    repair_on: Option<Uuid>,
) -> Result<SessionAudit, AuditError> {
    let row = session_row(tx, id)
        .await?
        .ok_or_else(|| AuditError::Input(format!("Session {id} not found")))?;
    if row.project_id != project {
        return Err(AuditError::Input(
            "Session changed projects during audit".into(),
        ));
    }
    if let Some(machine) = repair_on {
        if row.machine_id != machine {
            return Err(AuditError::ForeignMachine(
                storage::machine_name(tx, row.machine_id).await?,
            ));
        }
        hold_ledger(tx).await?;
    }
    let stored = storage::events(tx, id).await?;
    let stored_runs = storage::runs(tx, id).await?;
    let archived = storage::archived_keys(tx, id).await?;
    let row_totals = TokenUsage {
        input_tokens: row.usage_input_tokens.unwrap_or_default(),
        output_tokens: row.usage_output_tokens.unwrap_or_default(),
        cache_creation_tokens: row.usage_cache_creation_tokens.unwrap_or_default(),
        cache_read_tokens: row.usage_cache_read_tokens.unwrap_or_default(),
    };
    let context_window = row.context_window;
    let now = Utc::now();
    // Reading the stored rows first means concurrent ingestion cannot put a new row into
    // the set of rows this transaction might delete.
    let derived = tokio::task::spawn_blocking(move || transcript::derive(&row, now)).await??;
    let events = event_diff(&stored, &derived.events, &archived, now - RETENTION);
    let derived_keys: HashSet<_> = derived
        .runs
        .iter()
        .map(|run| run.run_key.as_str())
        .collect();
    let stale_runs: Vec<_> = stored_runs
        .iter()
        .filter(|(key, _)| !derived_keys.contains(key.as_str()))
        .collect();
    let missing_runs = derived
        .runs
        .iter()
        .filter(|run| {
            stored_runs
                .get(&run.run_key)
                .is_none_or(|stored_at| *stored_at < run.observed_at)
        })
        .count();
    let mut report = SessionAudit {
        stale: events.stale,
        missing: events.missing,
        usage_mismatch: session_totals(tx, id).await? != row_totals,
        stale_runs: stale_runs.len(),
        missing_runs,
        runs: storage::run_summary(tx, &derived.runs).await?,
        repaired: false,
    };
    if let Some(machine) = repair_on
        && report.has_drift()
    {
        storage::delete_events(tx, id, &events.doomed).await?;
        repair_keyed_events(tx, &events.repairable).await?;
        storage::delete_runs(tx, id, &stale_runs).await?;
        upsert_runs(tx, id, &derived.runs).await?;
        // Preserve ledger-before-session write order, and back out if a bound ingester
        // already holds the session row while waiting to write its token events.
        if !storage::lock_repair_scope(tx, id, project, machine).await? {
            return Err(AuditError::Input(
                "Session changed projects or machines, disappeared, or is busy. Retry the audit if needed."
                    .into(),
            ));
        }
        let totals = session_totals(tx, id).await?;
        write_session_usage(
            tx,
            id,
            &HookUsage {
                input_tokens: totals.input_tokens,
                output_tokens: totals.output_tokens,
                cache_creation_tokens: totals.cache_creation_tokens,
                cache_read_tokens: totals.cache_read_tokens,
                context_window,
                model: derived.last_model.as_deref(),
            },
        )
        .await?;
        report.repaired = true;
    }
    Ok(report)
}

#[derive(Default)]
struct EventDiff<'a> {
    stale: usize,
    missing: usize,
    doomed: Vec<i32>,
    repairable: Vec<&'a TokenEvent>,
}

fn event_diff<'a>(
    stored: &[storage::StoredEvent],
    derived: &'a [TokenEvent],
    archived: &HashSet<String>,
    cutoff: DateTime<Utc>,
) -> EventDiff<'a> {
    let derived_by_key: HashMap<_, _> = derived
        .iter()
        .filter_map(|event| event.message_id.as_deref().map(|key| (key, event)))
        .collect();
    let stored_keys: HashSet<_> = stored
        .iter()
        .filter_map(|row| row.message_id.as_deref())
        .collect();
    let keep_expired = archived.contains("");
    let mut diff = EventDiff::default();
    for row in stored {
        match row
            .message_id
            .as_deref()
            .and_then(|key| derived_by_key.get(key))
        {
            Some(event) => diff.stale += usize::from(row.differs(event)),
            None => {
                diff.stale += 1;
                if !keep_expired || row.event_at >= cutoff {
                    diff.doomed.push(row.id);
                }
            }
        }
    }
    for event in derived {
        let Some(key) = event.message_id.as_deref() else {
            continue;
        };
        let present = stored_keys.contains(key);
        if present || event.event_at >= cutoff || (!keep_expired && !archived.contains(key)) {
            diff.repairable.push(event);
            diff.missing += usize::from(!present);
        }
    }
    diff
}
