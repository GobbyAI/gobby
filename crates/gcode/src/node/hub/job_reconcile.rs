//! Nightly vector reconcile for one project, run in process on the hub.
//!
//! The run is a dry run unless apply is enabled. Every run returns one receipt,
//! whatever its outcome. A failed attempt (read error, digest race, apply error)
//! retries from a fresh dry run; in apply mode an empty input is repaired before
//! apply, and a repair that leaves it empty fails the attempt instead of applying.

use std::path::Path;

use postgres::GenericClient;
use serde_json::Value;

use crate::config::Context;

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
#[allow(dead_code, reason = "RED stub: the attempt loop calls these in GREEN")]
trait ReconcileGateway {
    /// The dry-run JSON report `gcode vector reconcile --format json` prints.
    fn dry_run(&mut self) -> Result<Value, String>;
    /// A forced full index of the project.
    fn full_index(&mut self) -> Result<(), String>;
    /// A vector rebuild of the project.
    fn rebuild(&mut self) -> Result<(), String>;
    /// The guarded apply; returns the apply JSON report.
    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String>;
}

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
    run_attempts(
        &mut gateway,
        run_id,
        &ctx.project_id,
        apply_enabled,
        receipt_dir,
        step,
    )
}

/// The in-process gcode calls for one project.
#[allow(dead_code, reason = "RED stub: GREEN reads ctx")]
struct NativeGateway<'a> {
    ctx: &'a Context,
}

impl ReconcileGateway for NativeGateway<'_> {
    fn dry_run(&mut self) -> Result<Value, String> {
        let _ = self.ctx;
        Ok(Value::Null)
    }

    fn full_index(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn rebuild(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String> {
        let _ = (expect_digest, receipt_path);
        Ok(Value::Null)
    }
}

fn run_attempts(
    gateway: &mut dyn ReconcileGateway,
    run_id: &str,
    project_id: &str,
    apply_enabled: bool,
    receipt_dir: &Path,
    step: &mut dyn FnMut() -> Result<(), String>,
) -> NightlyReconcileReceipt {
    let _ = (gateway, project_id, apply_enabled, receipt_dir, step);
    inert_receipt(run_id)
}

fn inert_receipt(run_id: &str) -> NightlyReconcileReceipt {
    NightlyReconcileReceipt {
        run_id: run_id.to_owned(),
        project_id: String::new(),
        mode: MODE_DRY_RUN,
        digest: None,
        class_counts: Value::Null,
        outcome: OUTCOME_COMPLETED,
        retries: 0,
        error: None,
        started_at: String::new(),
        finished_at: String::new(),
    }
}

/// Append the receipt for one project's reconcile run.
pub fn record_receipt(
    conn: &mut impl GenericClient,
    machine_id: &str,
    receipt: &NightlyReconcileReceipt,
) -> anyhow::Result<()> {
    let _ = (conn, machine_id, receipt);
    Ok(())
}
