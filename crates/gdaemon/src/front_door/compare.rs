//! The compare log: one JSON line per claimed request a Compare-mode family handled,
//! and the report `gdaemon compare-report` reads back from it.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::http::response::Parts as ResponseParts;
use bytes::Bytes;
use futures_util::FutureExt;
use gobby_core::route_family::{ReadPoint, RouteFamily};
use serde::{Deserialize, Serialize};

use crate::front_door::FrontDoorState;
use crate::front_door::waivers::{
    CaseSurface, WaiverManifest, belongs_to_family, is_native_extension, surface_matches,
    surface_matches_case,
};

/// The log's file name under `<home>/logs/`.
pub const LOG_FILE: &str = "front-door-compare.jsonl";

/// What compare concluded about one claimed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Match,
    Diff,
    NativeError,
    Verified,
    Mismatch,
    Skipped,
    Waived,
    NativeExtension,
    /// The read point moved, or could not be read, between the paired legs: the replies
    /// prove neither parity nor a difference.
    Unstable,
}

/// One collected leg: response head and body.
pub(crate) type Leg = (ResponseParts, Bytes);

/// Why the native leg produced no comparable response.
pub(crate) enum NativeFailure {
    /// The body failed to collect after the handler answered `StatusCode`.
    Body(StatusCode),
    /// The handler panicked.
    Panic,
}

/// What a paired GET or HEAD records beside the proxied status.
pub(crate) struct Paired {
    pub outcome: Outcome,
    pub native_status: Option<StatusCode>,
    pub detail: Option<String>,
}

/// One read-point sample.
enum Sample {
    /// The route has no probe.
    Off,
    /// The probe failed, panicked or returned no point.
    Failed,
    Point(ReadPoint),
}

/// Calls the family's probe and polls it; a panic in either step is a failed sample.
async fn sample(family: &dyn RouteFamily<FrontDoorState>, parts: &Parts) -> Sample {
    let Ok(probe) = std::panic::catch_unwind(AssertUnwindSafe(|| family.read_point(parts))) else {
        return Sample::Failed;
    };
    let Some(probe) = probe else {
        return Sample::Off;
    };
    match AssertUnwindSafe(probe).catch_unwind().await {
        Ok(Ok(point)) => Sample::Point(point),
        Ok(Err(_)) | Err(_) => Sample::Failed,
    }
}

/// Runs one GET or HEAD pair. With `probe` (an admitted caller with no scope refusal)
/// the first read point is taken before `legs` is polled and the second after both legs
/// answer; a moved, failed or missing point records `unstable`. A missing proxied answer
/// returns its error, and a native failure records `native_error`, before any point is
/// considered. `differ` names the first difference between the two replies.
pub(crate) async fn paired<E>(
    probe: Option<(&dyn RouteFamily<FrontDoorState>, &Parts)>,
    legs: impl Future<Output = (Result<Leg, NativeFailure>, Result<Leg, E>)>,
    differ: impl FnOnce(&ResponseParts, &[u8], &ResponseParts, &[u8]) -> Option<String>,
) -> Result<(Paired, Leg), E> {
    let first = match probe {
        Some((family, parts)) => sample(family, parts).await,
        None => Sample::Off,
    };
    let (native, proxied) = legs.await;
    let (proxied_parts, proxied_body) = proxied?;
    let stable = match (first, probe) {
        (Sample::Off, _) | (_, None) => true,
        (Sample::Failed, _) => false,
        (Sample::Point(before), Some((family, parts))) => {
            matches!(sample(family, parts).await, Sample::Point(after) if after == before)
        }
    };
    let (outcome, native_status, detail) = match native {
        Err(NativeFailure::Body(status)) => {
            (Outcome::NativeError, Some(status), Some("body".to_owned()))
        }
        Err(NativeFailure::Panic) => (Outcome::NativeError, None, Some("panic".to_owned())),
        Ok((native_parts, _)) if !stable => (Outcome::Unstable, Some(native_parts.status), None),
        Ok((native_parts, native_body)) => {
            let detail = differ(&native_parts, &native_body, &proxied_parts, &proxied_body);
            let outcome = if detail.is_some() {
                Outcome::Diff
            } else {
                Outcome::Match
            };
            (outcome, Some(native_parts.status), detail)
        }
    };
    let paired = Paired {
        outcome,
        native_status,
        detail,
    };
    Ok((paired, (proxied_parts, proxied_body)))
}

/// The parity waiver a changed behaviour reports under: its exact manifest id and
/// the decision citation that approved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaiverRef {
    pub id: String,
    pub decision: String,
}

/// One log line. Carries no request or response body values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub ts: i64,
    pub family: String,
    pub method: String,
    pub path: String,
    pub outcome: Outcome,
    pub native_status: Option<u16>,
    pub proxied_status: Option<u16>,
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiver: Option<WaiverRef>,
    /// The exact ledger key of a non-HTTP case (MCP, WS or CLI), so its waiver can be verified.
    /// HTTP records leave it unset, and it is omitted from the serialized record when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_key: Option<String>,
}

/// Appends records to `<home>/logs/front-door-compare.jsonl`.
pub struct CompareLog {
    file: Mutex<File>,
    write_failed: AtomicBool,
}

impl CompareLog {
    pub fn open(home: &Path) -> std::io::Result<Self> {
        let path = log_path(home);
        if let Some(logs) = path.parent() {
            std::fs::create_dir_all(logs)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Mutex::new(file),
            write_failed: AtomicBool::new(false),
        })
    }

    /// [`Self::append`] on the blocking pool, for a caller on an async worker. It returns once
    /// the line is written, so a reader after the request sees it.
    pub async fn write(self: &Arc<Self>, record: Record) {
        let log = Arc::clone(self);
        // append reports its own failure and never panics, so the join error carries nothing.
        let _ = tokio::task::spawn_blocking(move || log.append(&record)).await;
    }

    /// Writes one line with a single `write_all` on the append-mode file, so lines
    /// never interleave. A failure is reported once and never reaches the request.
    pub fn append(&self, record: &Record) {
        let result = serde_json::to_vec(record)
            .map_err(std::io::Error::from)
            .and_then(|mut line| {
                line.push(b'\n');
                let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
                file.write_all(&line)
            });
        if let Err(error) = result
            && !self.write_failed.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                target: "gobby.front_door",
                "gdaemon serve: front-door compare log write failed: {error}"
            );
        }
    }
}

/// The log path under a Gobby home.
pub fn log_path(home: &Path) -> PathBuf {
    home.join("logs").join(LOG_FILE)
}

/// Outcome counts per family within a window.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub since: Option<i64>,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub total: u64,
    pub families: BTreeMap<String, BTreeMap<Outcome, u64>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub waived: BTreeMap<String, WaivedCount>,
}

/// How many waived records cite one waiver id, and the decision it cites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaivedCount {
    pub decision: String,
    pub count: u64,
}

impl Report {
    /// True when the window holds at least one `match` or `verified` record and none is a
    /// `diff`, `native_error`, `mismatch` or unwaived `skipped`. A waived record neither passes
    /// nor fails: it records a deliberate divergence, which is not parity evidence.
    pub fn passes(&self) -> bool {
        let mut passed = false;
        for outcome in self.families.values().flat_map(BTreeMap::keys) {
            match outcome {
                Outcome::Match | Outcome::Verified => passed = true,
                // Unstable is neither readiness evidence nor a failure.
                Outcome::Waived | Outcome::NativeExtension | Outcome::Unstable => {}
                Outcome::Diff | Outcome::NativeError | Outcome::Mismatch | Outcome::Skipped => {
                    return false;
                }
            }
        }
        passed
    }

    /// Whether this window establishes `family`'s activation readiness against `manifest`: no
    /// failing outcome, at least one passed case, and a waived case for every inventory waiver.
    /// Other families' records count for nothing here.
    pub fn family_readiness(
        &self,
        family: &str,
        manifest: &WaiverManifest,
    ) -> std::result::Result<(), Unready> {
        let mut passed = false;
        for outcome in self
            .families
            .get(family)
            .into_iter()
            .flat_map(BTreeMap::keys)
        {
            match outcome {
                Outcome::Match | Outcome::Verified => passed = true,
                // Unstable is neither readiness evidence nor a failure.
                Outcome::Waived | Outcome::NativeExtension | Outcome::Unstable => {}
                Outcome::Diff | Outcome::NativeError | Outcome::Mismatch | Outcome::Skipped => {
                    return Err(Unready::Failing(*outcome));
                }
            }
        }
        if !passed {
            return Err(Unready::NoPassedCase);
        }
        // `report` refuses a citation from another family, so each count is this family's own.
        match manifest
            .family_inventory(family)
            .find(|id| !self.waived.contains_key(*id))
        {
            Some(id) => Err(Unready::Uncovered(id.to_owned())),
            None => Ok(()),
        }
    }
}

/// Why a family's compare window does not establish its activation readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unready {
    /// The family has no `match` or `verified` record.
    NoPassedCase,
    /// The family has a record with this failing outcome.
    Failing(Outcome),
    /// This inventory waiver has no waived record.
    Uncovered(String),
}

/// Counts the records at `path` whose `ts` is at or after `since`. A malformed line
/// is an error.
pub fn report(path: &Path, since: Option<i64>, manifest: &WaiverManifest) -> Result<Report> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut report = Report {
        since,
        ..Report::default()
    };
    for (index, line) in text.lines().enumerate() {
        let record: Record = serde_json::from_str(line).with_context(|| {
            format!("{}:{}: malformed compare record", path.display(), index + 1)
        })?;
        if since.is_some_and(|since| record.ts < since) {
            continue;
        }
        report.first_ts = Some(report.first_ts.map_or(record.ts, |ts| ts.min(record.ts)));
        report.last_ts = Some(report.last_ts.map_or(record.ts, |ts| ts.max(record.ts)));
        report.total += 1;
        if matches!(record.outcome, Outcome::Waived | Outcome::NativeExtension) {
            let waiver = record.waiver.as_ref().with_context(|| {
                format!(
                    "{}:{}: waived record names no waiver",
                    path.display(),
                    index + 1
                )
            })?;
            if let Err(reason) = check_waiver(manifest, &record, waiver) {
                bail!("{}:{}: {reason}", path.display(), index + 1);
            }
            let counted = report
                .waived
                .entry(waiver.id.clone())
                .or_insert_with(|| WaivedCount {
                    decision: waiver.decision.clone(),
                    count: 0,
                });
            counted.count += 1;
        } else if let Some(waiver) = &record.waiver {
            bail!(
                "{}:{}: {:?} record cannot cite waiver {}",
                path.display(),
                index + 1,
                record.outcome,
                waiver.id
            );
        }
        *report
            .families
            .entry(record.family)
            .or_default()
            .entry(record.outcome)
            .or_default() += 1;
    }
    Ok(report)
}

/// Why a waived record does not match its committed manifest entry, when it does not.
fn check_waiver(
    manifest: &WaiverManifest,
    record: &Record,
    waiver: &WaiverRef,
) -> std::result::Result<(), String> {
    let entry = manifest
        .get(&waiver.id)
        .ok_or_else(|| format!("waiver {} is not in the manifest", waiver.id))?;
    if is_native_extension(&waiver.id) != (record.outcome == Outcome::NativeExtension) {
        return Err(format!(
            "waiver {} cannot back a {:?} record",
            waiver.id, record.outcome
        ));
    }
    if entry.decision != waiver.decision {
        return Err(format!(
            "waiver {} cites {}, but the manifest records {}",
            waiver.id, waiver.decision, entry.decision
        ));
    }
    let covered = match &record.ledger_key {
        Some(key) => surface_matches_case(&entry.surface, CaseSurface::Keyed { key }),
        None => surface_matches(&entry.surface, &record.method, &record.path),
    };
    if !covered {
        let case = record
            .ledger_key
            .clone()
            .unwrap_or_else(|| format!("{} {}", record.method, record.path));
        return Err(format!(
            "{case} is not waiver {}'s surface {}",
            waiver.id, entry.surface
        ));
    }
    if !belongs_to_family(&waiver.id, &record.family) {
        return Err(format!(
            "{} record cites a waiver of another family: {}",
            record.family, waiver.id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
