//! Lease-owned replacement for the two COMMS-1 steps of the `comms-message-cleanup` worker
//! row (`src/gobby/worker/periodic/messaging.py`, `_comms_group`).
//!
//! The worker hands the deleted messages' attachment paths from `comms-messages` to
//! `comms-message-attachment-files` through its per-attempt pass, and a native attempt has
//! no shared slot. So the `comms-messages` step runs both: it deletes the rows, then
//! unlinks their files and sweeps aged unreferenced attachments. The attachment-files step
//! binds in the same cohort, so both bind or the worker keeps both. The row's AG-3 step is
//! registered by its own family.
//!
//! The COMMS-2 step `comms-old-attachments` runs the same sweep on its own, so it depends on
//! neither COMMS-1 step. It stays with the worker until its cut is switched on.
//!
//! Named difference (coordinator ruling on order 4868): Python's `AttachmentManager()`
//! creates the storage directory; this step never creates it. Python's two info lines and
//! its path warnings are kept (Josh, 1:51 PM Central Dec 18).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_comms::retention::{self, BATCH_LIMIT, RETENTION_DAYS};
use gobby_comms::store::StoreError;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

use super::NativeEntry;
use crate::periodic::run_lease::RunLease;

pub(super) const GROUP: &str = "comms-message-cleanup";
pub(super) const MESSAGES: &str = "comms-messages";
pub(super) const ATTACHMENT_FILES: &str = "comms-message-attachment-files";
/// The gobby-comms route family.
pub(super) const FAMILY: &str = "communications";
/// The cut the loop list gives both steps.
pub(super) const CUT: &str = "CP-WAVE3-CUT";
/// Both COMMS-1 steps bind together, or the worker keeps both.
pub(super) const COHORT: &[(&str, &str)] = &[(GROUP, MESSAGES), (GROUP, ATTACHMENT_FILES)];

/// Python's `comms_old_attachments`. Dormant: the predicate refuses its cut until the switch.
pub(super) const OLD_ATTACHMENTS: NativeEntry = NativeEntry::existing(
    GROUP,
    "comms-old-attachments",
    Some(FAMILY),
    true,
    old_attachments,
)
.cut("CP-WAVE5-CUT", |_, _| false);

/// Python's attachment directory under the daemon home (`AttachmentManager.__init__`).
const STORAGE_DIR: &str = "comms_attachments";
const RETENTION_DAYS_KEY: &str = "communications.retention_days";
const BATCH_LIMIT_KEY: &str = "communications.retention_batch_limit";

/// Accepts only [`CUT`]; the communications family's Native backend activates it.
pub(super) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

pub(super) fn messages(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    retention_step(context, Work::Messages)
}

fn old_attachments(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    retention_step(context, Work::OldAttachments)
}

fn retention_step(context: &NativeContext<'_>, work: Work) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Comms message retention requires a lease fence"))?;
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Comms message retention requires a family context"))?;
    let pool = family.serve_pool().ok_or_else(|| {
        io::Error::other("Comms message retention requires the shared serve pool")
    })?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Comms message retention requires the matching serve pool fence")
    })?;
    Ok(Arc::new(Retention {
        work,
        lease,
        family: family.clone(),
        home: context.home.to_owned(),
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

pub(super) fn attachment_files(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(AttachmentFiles))
}

/// What one retention step removes.
#[derive(Clone, Copy)]
enum Work {
    /// Aged messages with their files, then aged unreferenced files.
    Messages,
    /// Aged unreferenced files only.
    OldAttachments,
}

struct Retention {
    work: Work,
    lease: RunLease,
    family: FamilyContext,
    home: PathBuf,
    clock: fn() -> SystemTime,
}

impl NativeStep for Retention {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = context.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |context| (context.epoch.clone(), context.utc_anchor),
        );
        let lease = self.lease.clone();
        let home = self.home.clone();
        let work = self.work;
        Box::pin(self.lease.clone().run(async move {
            if *stop.0.borrow() {
                return outcome(Ok(None));
            }
            // Python's `comms_messages` and `comms_old_attachments` report no count.
            outcome(
                sweep(work, lease.pool(), &home, anchor, &epoch)
                    .await
                    .map(|()| None),
            )
        }))
    }
}

/// One pass of `work`, under one cutoff.
async fn sweep(
    work: Work,
    pool: &Pool,
    home: &Path,
    anchor: SystemTime,
    epoch: &ConfigEpoch,
) -> Result<(), String> {
    let days = retention_setting(epoch, RETENTION_DAYS_KEY, RETENTION_DAYS, 3650)?;
    let limit = retention_setting(epoch, BATCH_LIMIT_KEY, BATCH_LIMIT, BATCH_LIMIT)?;
    let cutoff = DateTime::<Utc>::from(anchor) - TimeDelta::days(days);
    if matches!(work, Work::Messages) {
        sweep_messages(pool, home, cutoff, limit).await?;
    }
    sweep_old_attachments(pool, home.join(STORAGE_DIR), cutoff, limit).await
}

/// The worker's `comms_messages` then `comms_message_attachment_files`. The files of a
/// committed batch are unlinked even if the lease is lost after the commit, so freshly written
/// files tied to that batch do not have to age before cleanup.
async fn sweep_messages(
    pool: &Pool,
    home: &Path,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<(), String> {
    let machine_id = read_machine_id_from_home(home).map_err(|error| error.to_string())?;
    let machine_id = Uuid::parse_str(&machine_id).map_err(|error| error.to_string())?;
    let (messages, paths) = retention::delete_messages_before(pool, cutoff, limit, machine_id)
        .await
        .map_err(|error| store_error(&error))?;
    if messages > 0 {
        tracing::info!(target: "gobby.communications", "Comms message cleanup: removed {messages} old messages");
    }
    let storage = home.join(STORAGE_DIR);
    let files = tokio::task::spawn_blocking(move || retention::delete_paths(&storage, &paths))
        .await
        .map_err(|error| error.to_string())?;
    if files > 0 {
        tracing::info!(target: "gobby.communications", "Comms attachment cleanup: removed {files} files for retained messages");
    }
    Ok(())
}

/// The worker's `comms_old_attachments`, except that a file a message row names stays.
async fn sweep_old_attachments(
    pool: &Pool,
    storage: PathBuf,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<(), String> {
    let file_limit = usize::try_from(limit).map_err(|error| error.to_string())?;
    let references = retention::referenced_attachment_paths(pool)
        .await
        .map_err(|error| store_error(&error))?;
    let orphans = tokio::task::spawn_blocking(move || {
        retention::sweep_orphan_files(&storage, cutoff, file_limit, references)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    if orphans > 0 {
        tracing::info!(target: "gobby.communications", "Comms attachment cleanup: removed {orphans} aged unreferenced files");
    }
    Ok(())
}

fn retention_setting(
    epoch: &ConfigEpoch,
    key: &str,
    default: i64,
    max: i64,
) -> Result<i64, String> {
    match epoch.active_values.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_i64()
            .filter(|value| (1..=max).contains(value))
            .ok_or_else(|| format!("invalid communications retention setting: {key}")),
    }
}

/// A store failure as Python's `str(e)` reads the driver error: the server's message.
fn store_error(error: &StoreError) -> String {
    match error {
        StoreError::Read(error) | StoreError::Transaction(TransactionError::Server(error)) => error
            .as_db_error()
            .map_or_else(|| error.to_string(), |db| db.message().to_owned()),
        other => other.to_string(),
    }
}

fn outcome(result: Result<Option<u64>, String>) -> NativeOutcome {
    match result {
        Ok(count) => NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count,
        },
        Err(error) => NativeOutcome {
            ok: false,
            error: Some(error),
            next_delay: None,
            count: None,
        },
    }
}

/// The cohort's second member: `comms-messages` already removed the files.
struct AttachmentFiles;

impl NativeStep for AttachmentFiles {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async { outcome(Ok(None)) })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::periodic::natives::{CohortPolicy, NATIVE_STEPS, NativeContext, NativeEntry};

    const GROUP: &str = "comms-message-cleanup";
    const KEYS: &[(&str, &str)] = &[
        (GROUP, "comms-messages"),
        (GROUP, "comms-message-attachment-files"),
    ];

    const OLD_ATTACHMENTS: &str = "comms-old-attachments";

    fn registrations() -> Vec<&'static NativeEntry> {
        NATIVE_STEPS
            .iter()
            .filter(|entry| {
                entry.group == GROUP
                    && entry.family == Some("communications")
                    && entry.step != OLD_ATTACHMENTS
            })
            .collect()
    }

    /// The COMMS-2 step is registered once, on its own, and refuses its cut until the switch. It
    /// refuses to exist without a lease.
    #[test]
    fn the_old_attachments_step_is_registered_alone_and_dormant() {
        let entries: Vec<_> = NATIVE_STEPS
            .iter()
            .filter(|entry| entry.group == GROUP && entry.step == OLD_ATTACHMENTS)
            .collect();
        let [entry] = entries.as_slice() else {
            panic!("expected one registration, found {}", entries.len());
        };
        let context = NativeContext {
            database_url: "",
            home: Path::new("/nonexistent"),
            fence: None,
            family: None,
            native_families: None,
            clock: None,
        };
        let cut = entry.cut.as_ref().expect("the step has a cut");
        assert_eq!(entry.family, Some("communications"));
        assert!(entry.hub_only);
        assert_eq!(entry.cohort, None);
        assert_eq!(cut.id, "CP-WAVE5-CUT");
        assert!(!(cut.active)(cut.id, &context), "the step is dormant");
        assert!((entry.construct)(&context).is_err(), "a fence is required");
    }

    /// Both COMMS-1 steps bind together on a hub at the communications family's CP-WAVE3-CUT.
    /// The dormant delivered-mailbox-retention step belongs to the agents family's own
    /// CP-WAVE2-CUT. The COMMS-2 step has its own registration.
    #[test]
    fn registers_the_comms_cohort_once_for_its_cut() {
        let entries: Vec<_> = registrations()
            .into_iter()
            .map(|entry| {
                (
                    entry.step,
                    entry.family,
                    entry.hub_only,
                    entry.cohort,
                    entry.cut.as_ref().map(|cut| cut.id),
                )
            })
            .collect();

        let expected: Vec<_> = KEYS
            .iter()
            .map(|(_, step)| {
                (
                    *step,
                    Some("communications"),
                    true,
                    Some(CohortPolicy::Members(KEYS)),
                    Some("CP-WAVE3-CUT"),
                )
            })
            .collect();
        assert_eq!(entries, expected);
    }

    /// The cut predicate accepts only its own cut.
    #[test]
    fn its_cut_accepts_only_wave_three() {
        let entries = registrations();
        assert!(!entries.is_empty(), "the cohort is registered");
        let context = NativeContext {
            database_url: "",
            home: Path::new("/nonexistent"),
            fence: None,
            family: None,
            native_families: None,
            clock: None,
        };
        for entry in entries {
            let cut = entry.cut.as_ref().map(|cut| cut.active);
            assert!(cut.is_some_and(|active| active("CP-WAVE3-CUT", &context)));
            assert!(cut.is_some_and(|active| !active("CP-WAVE5-CUT", &context)));
        }
    }
}
