//! Nightly vector reconcile for one project, run in process on the hub.
//!
//! The run is a dry run unless apply is enabled. Every run returns one receipt,
//! whatever its outcome. A failed attempt (read error, digest race, apply error)
//! retries from a fresh dry run; in apply mode an empty input is repaired before
//! apply, and a repair that leaves it empty fails the attempt instead of applying.

use std::path::{Component, Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use postgres::GenericClient;
use serde_json::{Map, Value, json};

use crate::commands::index::run_index_locked;
use crate::commands::vector::{self, reconcile};
use crate::config::{CODE_SYMBOL_COLLECTION_PREFIX, Context};
use crate::index::api::IndexRequest;
use crate::index_lock::{self, IndexLockPolicy, IndexLockResult};
use crate::vector::code_symbols;

#[cfg(test)]
#[path = "job_reconcile/tests.rs"]
mod tests;

#[cfg(all(test, gcode_postgres_tests))]
#[path = "job_reconcile/db_tests.rs"]
mod db_tests;

pub const MODE_DRY_RUN: &str = "dry_run";
pub const MODE_APPLY: &str = "apply";
pub const OUTCOME_COMPLETED: &str = "completed";
pub const OUTCOME_FAILED: &str = "failed";
/// Attempts per run, matching the Python default; no caller overrides it.
pub const MAX_ATTEMPTS: u32 = 3;

/// One hub receipt row: a single reconcile run for one project.
#[derive(Clone, Debug, PartialEq)]
pub struct NightlyReconcileReceipt {
    pub run_id: String,
    pub project_id: String,
    pub mode: &'static str,
    pub digest: Option<String>,
    pub class_counts: Value,
    pub outcome: &'static str,
    pub retries: i32,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: String,
}

/// The gcode steps one attempt makes. Each error is the step's failure text.
/// Project-scoped operations used by the nightly reconciliation algorithm.
pub trait ReconcileGateway {
    /// The dry-run JSON report `gcode vector reconcile --format json` prints.
    fn dry_run(&mut self) -> Result<Value, String>;
    /// A forced full index of the project.
    fn full_index(&mut self) -> Result<(), String>;
    /// A vector rebuild of the project.
    fn rebuild(&mut self) -> Result<(), String>;
    /// The guarded apply; returns the apply JSON report.
    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String>;
}

type Step<'a> = &'a mut dyn FnMut() -> Result<(), String>;

/// Reconcile one project and return the receipt for the run. `step` runs before
/// each gcode step (every dry run, index, rebuild and apply); its error fails the
/// attempt with that text.
pub fn reconcile_project(
    ctx: &Context,
    run_id: &str,
    apply_enabled: bool,
    receipt_dir: &Path,
    step: &mut dyn FnMut() -> Result<(), String>,
) -> NightlyReconcileReceipt {
    let mut gateway = NativeGateway { ctx };
    reconcile_project_with_gateway(
        &mut gateway,
        run_id,
        &ctx.project_id,
        apply_enabled,
        receipt_dir,
        step,
    )
}

/// Reconcile through an already scoped gateway and return one receipt for the project.
pub fn reconcile_project_with_gateway(
    gateway: &mut dyn ReconcileGateway,
    run_id: &str,
    project_id: &str,
    apply_enabled: bool,
    receipt_dir: &Path,
    step: &mut dyn FnMut() -> Result<(), String>,
) -> NightlyReconcileReceipt {
    run_attempts(
        gateway,
        run_id,
        project_id,
        apply_enabled,
        receipt_dir,
        step,
    )
}

/// The in-process gcode calls for one project.
struct NativeGateway<'a> {
    ctx: &'a Context,
}

impl NativeGateway<'_> {
    fn collection(&self) -> Result<String, String> {
        code_symbols::collection_name(CODE_SYMBOL_COLLECTION_PREFIX, &self.ctx.project_id)
            .map_err(text)
    }
}

impl ReconcileGateway for NativeGateway<'_> {
    fn dry_run(&mut self) -> Result<Value, String> {
        let report = reconcile::inventory(self.ctx).map_err(text)?;
        Ok(reconcile::json_report(
            &self.ctx.project_id,
            &self.collection()?,
            &report,
        ))
    }

    fn full_index(&mut self) -> Result<(), String> {
        // `gcode index --skip-if-locked --full`: a full pass, because an incremental one
        // keeps unchanged file records after symbol loss.
        let request = IndexRequest {
            project_root: self.ctx.project_root.clone(),
            path_filter: None,
            explicit_files: Vec::new(),
            full: true,
            require_cpp_semantics: false,
            sync_projections: false,
        };
        let locked = index_lock::with_project_lock(
            self.ctx,
            IndexLockPolicy::brief_index_flush_try(),
            || run_index_locked(self.ctx, request),
        );
        match locked.map_err(text)? {
            IndexLockResult::Acquired(_) => Ok(()),
            IndexLockResult::Busy(holder) => Err(format!(
                "index lock busy for project {}; skipped (another indexer is running{})",
                self.ctx.project_id,
                holder
                    .map(|holder| format!("; {holder}"))
                    .unwrap_or_default(),
            )),
        }
    }

    fn rebuild(&mut self) -> Result<(), String> {
        vector::rebuild_payload(self.ctx, false)
            .map(drop)
            .map_err(text)
    }

    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String> {
        let applied = reconcile::apply(self.ctx, expect_digest, receipt_path).map_err(text)?;
        Ok(reconcile::json_apply_report(
            &self.ctx.project_id,
            &self.collection()?,
            receipt_path,
            &applied,
        ))
    }
}

fn text(error: impl Into<anyhow::Error>) -> String {
    format!("{:#}", error.into())
}

/// The digest and counts one dry run reported.
struct Observation {
    digest: String,
    points_scanned: u64,
    pg_symbols: u64,
    class_counts: Value,
}

fn run_attempts(
    gateway: &mut dyn ReconcileGateway,
    run_id: &str,
    project_id: &str,
    apply_enabled: bool,
    receipt_dir: &Path,
    step: Step<'_>,
) -> NightlyReconcileReceipt {
    let started_at = now();
    // The last successful observation; a failed receipt still carries it.
    let mut last: Option<Observation> = None;
    let mut attempts: u32 = 0;
    let failure = loop {
        attempts += 1;
        // Apply writes owner-only receipts, which only Unix can make: refuse it before any
        // observation, repair or retry, so a refused apply has no side effect.
        #[cfg(not(unix))]
        if apply_enabled {
            break Some("reconcile apply requires Unix owner-only receipt directories".to_owned());
        }
        // One receipt per attempt: gcode refuses a receipt written for an earlier
        // inventory digest, and a retry re-observes the inventory.
        let name = format!("{run_id}-{project_id}-attempt-{attempts}.json");
        match attempt(gateway, step, apply_enabled, receipt_dir, &name, &mut last) {
            Ok(()) => break None,
            Err(error) if attempts >= MAX_ATTEMPTS => break Some(error),
            Err(_) => {}
        }
    };
    let (digest, class_counts) = match last {
        Some(observed) => (Some(observed.digest), observed.class_counts),
        None => (None, Value::Object(Map::new())),
    };
    NightlyReconcileReceipt {
        run_id: run_id.to_owned(),
        project_id: project_id.to_owned(),
        mode: if apply_enabled {
            MODE_APPLY
        } else {
            MODE_DRY_RUN
        },
        digest,
        class_counts,
        outcome: if failure.is_some() {
            OUTCOME_FAILED
        } else {
            OUTCOME_COMPLETED
        },
        // At most MAX_ATTEMPTS - 1, so the conversion cannot fail.
        retries: i32::try_from(attempts - 1).unwrap_or(i32::MAX),
        error: failure,
        started_at,
        finished_at: now(),
    }
}

/// One attempt: observe, keep the observation, and apply it when apply is enabled.
fn attempt(
    gateway: &mut dyn ReconcileGateway,
    step: Step<'_>,
    apply_enabled: bool,
    receipt_dir: &Path,
    receipt_name: &str,
    last: &mut Option<Observation>,
) -> Result<(), String> {
    let observed = last.insert(observe(gateway, step, apply_enabled)?);
    if !apply_enabled {
        return Ok(());
    }
    let receipt_path = receipt_file(receipt_dir, receipt_name)?;
    apply(gateway, step, &observed.digest, &receipt_path)
}

/// Dry-run the project. In apply mode, repair an empty input before it can be deleted.
fn observe(
    gateway: &mut dyn ReconcileGateway,
    step: Step<'_>,
    guarded: bool,
) -> Result<Observation, String> {
    let mut observed = dry_run(gateway, step)?;
    if !guarded {
        return Ok(observed);
    }
    if observed.pg_symbols == 0 {
        step()?;
        gateway
            .full_index()
            .map_err(|error| format!("index: {error}"))?;
        observed = dry_run(gateway, step)?;
    }
    if observed.points_scanned == 0 {
        step()?;
        gateway
            .rebuild()
            .map_err(|error| format!("vector rebuild: {error}"))?;
        observed = dry_run(gateway, step)?;
    }
    if observed.pg_symbols == 0 || observed.points_scanned == 0 {
        return Err("input still empty after the repair; not applying".to_owned());
    }
    Ok(observed)
}

fn dry_run(gateway: &mut dyn ReconcileGateway, step: Step<'_>) -> Result<Observation, String> {
    step()?;
    let payload = gateway
        .dry_run()
        .map_err(|error| format!("dry run: {error}"))?;
    succeeded(&payload, "dry run")?;
    observation(&payload)
}

fn apply(
    gateway: &mut dyn ReconcileGateway,
    step: Step<'_>,
    digest: &str,
    receipt_path: &Path,
) -> Result<(), String> {
    step()?;
    let payload = gateway
        .apply(digest, receipt_path)
        .map_err(|error| format!("apply: {error}"))?;
    succeeded(&payload, "apply")?;
    if payload.get("complete") != Some(&Value::Bool(true)) {
        return Err("apply: gcode did not report a complete apply".to_owned());
    }
    Ok(())
}

/// The receipt path for one attempt, under a receipt directory created 0700. The name
/// must stay one path component, so no run or project value can leave the directory.
fn receipt_file(receipt_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    if !matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(format!(
            "apply: receipt name {name:?} is not one path component"
        ));
    }
    create_private_dir(receipt_dir)
        .map_err(|error| format!("apply: {}: {error}", receipt_dir.display()))?;
    Ok(receipt_dir.join(name))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// A receipt directory is created only where it can be made owner-only; elsewhere it is refused.
#[cfg(not(unix))]
fn create_private_dir(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "private receipt directories require Unix owner-only permissions",
    ))
}

fn succeeded(payload: &Value, stage: &str) -> Result<(), String> {
    if payload.get("success") == Some(&Value::Bool(true)) {
        Ok(())
    } else {
        Err(format!("{stage}: gcode did not report success"))
    }
}

fn observation(payload: &Value) -> Result<Observation, String> {
    let (Some(digest), Some(points), Some(symbols)) = (
        payload.get("inventory_digest").and_then(Value::as_str),
        payload.get("points_scanned").and_then(Value::as_u64),
        payload.get("pg_symbols").and_then(Value::as_u64),
    ) else {
        return Err("dry run: output is missing the inventory counts".to_owned());
    };
    Ok(Observation {
        digest: digest.to_owned(),
        points_scanned: points,
        pg_symbols: symbols,
        class_counts: json!({
            "points_scanned": points,
            "pg_symbols": symbols,
            "orphans": class_counts(payload.get("orphans")),
            "missing": class_counts(payload.get("missing")),
        }),
    })
}

/// Keep each class's figures and drop its id lists (`json_report`). An orphan class is
/// `{"count", "ids"}` and collapses to its count. A missing class is
/// `{"versions", "symbols", "version_ids"}` and keeps its versions and symbols.
fn class_counts(entries: Option<&Value>) -> Value {
    let Some(Value::Object(entries)) = entries else {
        return Value::Object(Map::new());
    };
    entries
        .iter()
        .map(|(name, entry)| (name.clone(), class_figures(entry)))
        .collect::<Map<_, _>>()
        .into()
}

fn class_figures(entry: &Value) -> Value {
    let Value::Object(fields) = entry else {
        return entry.clone();
    };
    if let Some(count) = fields.get("count") {
        return count.clone();
    }
    fields
        .iter()
        .filter(|(_, value)| !value.is_array())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Map<_, _>>()
        .into()
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// Append the receipt for one project's reconcile run. Every value is bound; a second
/// receipt for the same machine, run and project is refused by the table key.
pub fn record_receipt(
    conn: &mut impl GenericClient,
    machine_id: &str,
    receipt: &NightlyReconcileReceipt,
) -> anyhow::Result<()> {
    let class_counts = serde_json::to_string(&receipt.class_counts)?;
    conn.execute(
        "INSERT INTO code_index_reconcile_receipts (
            machine_id, run_id, project_id, mode, digest, class_counts,
            outcome, retries, error, started_at, finished_at
         ) VALUES (
            $1::text::uuid, $2, $3::text::uuid, $4, $5, $6::text::jsonb,
            $7, $8, $9, $10::text::timestamptz, $11::text::timestamptz
         )",
        &[
            &machine_id,
            &receipt.run_id,
            &receipt.project_id,
            &receipt.mode,
            &receipt.digest,
            &class_counts,
            &receipt.outcome,
            &receipt.retries,
            &receipt.error,
            &receipt.started_at,
            &receipt.finished_at,
        ],
    )?;
    Ok(())
}
