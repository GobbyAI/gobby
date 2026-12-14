//! The hub's stale-upload pass, as Python's `chat_attachment_sweep` runs it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::bootstrap::read_files_home_view_at;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::NativeStop;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_projects::attachments::cleanup::{
    AttachmentOwner, CleanupError, CleanupOutcome, CleanupScope, remove_owned_attachment,
};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use uuid::Uuid;

const INTERVAL_MINUTES: &str = "chat.attachment_gc_interval_minutes";
const RETENTION_HOURS: &str = "chat.attachment_unbound_retention_hours";

/// `_CHAT_ATTACHMENT_CLEANUP_BATCH_LIMIT`: the oldest rows one pass tries.
const BATCH: i64 = 500;

/// The setting's integer value within `1..=max`; a missing, non-integer, nonpositive or
/// out-of-range value is the default.
fn setting_or(epoch: &ConfigEpoch, key: &str, max: i64, default: i64) -> i64 {
    epoch
        .active_values
        .get(key)
        .and_then(serde_json::Value::as_i64)
        .filter(|value| (1..=max).contains(value))
        .unwrap_or(default)
}

/// The delay before the next pass, read from the epoch the pass captured: 1 to 1,440
/// minutes, default 60.
pub fn interval(epoch: &ConfigEpoch) -> Duration {
    let minutes = setting_or(epoch, INTERVAL_MINUTES, 24 * 60, 60).unsigned_abs();
    Duration::from_secs(minutes * 60)
}

/// The pass's age cutoff: its anchor less the epoch's retention, 1 to 720 hours, default 24.
pub fn cutoff(epoch: &ConfigEpoch, anchor: SystemTime) -> DateTime<Utc> {
    let hours = setting_or(epoch, RETENTION_HOURS, 24 * 30, 24);
    DateTime::<Utc>::from(anchor) - TimeDelta::hours(hours)
}

/// The hub's stale uploads and the attachment root they live under.
pub struct StaleUploads {
    pool: Arc<Pool>,
    /// Read from bootstrap.yaml as the family reads it; `None` makes every pass a no-op, as
    /// Python's `get_files_home()` returning `None` does.
    files_home: Option<PathBuf>,
    namespace: AttachmentNamespace,
}

impl StaleUploads {
    /// The sweep over `pool`, with the files home and namespace the chat family resolves.
    pub fn new(pool: Arc<Pool>, family: &FamilyContext) -> Self {
        Self {
            pool,
            files_home: read_files_home_view_at(&family.home().join("bootstrap.yaml"))
                .ok()
                .and_then(|view| view.files_home),
            namespace: family
                .extension::<AttachmentNamespace>()
                .map_or_else(AttachmentNamespace::default, |namespace| *namespace),
        }
    }

    /// Removes up to 500 stale uploads older than `cutoff`, oldest first, and returns how many
    /// were removed. Each row is tried once through the owner's claim, lease and stale
    /// recheck; a row whose files cannot be opened keeps its row and bytes with its claim
    /// released. A stop is honored between rows, never during one.
    pub async fn sweep(
        &self,
        cutoff: DateTime<Utc>,
        stop: &NativeStop,
    ) -> Result<usize, CleanupError> {
        if self.files_home.is_none() {
            return Ok(0);
        }
        let owner = AttachmentOwner {
            pool: &self.pool,
            files_home: self.files_home.as_deref(),
            namespace: self.namespace,
        };
        let mut removed = 0;
        for (id, project_id) in candidates(&self.pool, cutoff).await? {
            if *stop.0.borrow() {
                break;
            }
            let scope = CleanupScope::StaleUpload { cutoff };
            match remove_owned_attachment(&owner, id, project_id, scope).await {
                Ok(CleanupOutcome::Removed) => removed += 1,
                Ok(_) | Err(CleanupError::Files(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(removed)
    }
}

/// `list_stale_cleanup_candidates`: unpublished uploads whose claim expired, and published
/// rows never bound to a conversation, message or session whose upload expired.
async fn candidates(
    pool: &Pool,
    cutoff: DateTime<Utc>,
) -> Result<Vec<(Uuid, Uuid)>, TransactionError> {
    pool.transaction(None, async |txn| {
        let rows = txn
            .query(
                "SELECT id, project_id FROM chat_attachments
                 WHERE (published IS FALSE AND claimed_at < $1)
                    OR (published IS TRUE
                        AND conversation_id IS NULL
                        AND message_id IS NULL
                        AND target_session_id IS NULL
                        AND bound_at IS NULL
                        AND created_at < $1
                        AND (claim_token IS NULL OR claimed_at < $1))
                 ORDER BY created_at ASC
                 LIMIT $2",
                &[&cutoff, &BATCH],
            )
            .await?;
        rows.iter()
            .map(|row| -> Result<(Uuid, Uuid), TransactionError> {
                Ok((row.try_get(0)?, row.try_get(1)?))
            })
            .collect()
    })
    .await
}
