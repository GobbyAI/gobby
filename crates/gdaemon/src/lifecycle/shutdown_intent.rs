//! Non-consuming Python shutdown marker observations for a backend generation.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
};
use tokio::sync::{Notify, watch};

/// A test's hold on the marker read that follows a backend's exit. While `held` is true,
/// `IntentMarker::after_exit` notifies `parked` and waits. Production sets none.
#[doc(hidden)]
#[derive(Clone)]
pub struct ExitReadHold {
    pub held: watch::Receiver<bool>,
    pub parked: Arc<Notify>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Stop,
    Restart,
    StopTerminals,
    RestartTerminals,
}

/// A decoded marker that this backend generation has not applied yet.
struct Fresh {
    digest: [u8; 32],
    restart: bool,
    intent: Intent,
    /// Who wrote it, and the wall-clock second it was written.
    source: String,
    timestamp: f64,
}

pub struct IntentMarker {
    path: PathBuf,
    before_spawn: Option<Vec<u8>>,
    consumed: HashSet<[u8; 32]>,
    hold: Option<ExitReadHold>,
}

impl IntentMarker {
    pub fn new(home: &Path) -> Self {
        Self {
            path: home.join("shutdown_intent_active.json"),
            before_spawn: None,
            consumed: HashSet::new(),
            hold: None,
        }
    }

    /// Sets a test's hold on the read after each exit; None keeps the read unheld.
    #[cfg(unix)]
    pub(crate) fn with_hold(mut self, hold: Option<ExitReadHold>) -> Self {
        self.hold = hold;
        self
    }

    /// Snapshot bytes, keeping the marker in place for planned-shutdown hook guards.
    pub async fn before_spawn(&mut self) -> io::Result<()> {
        self.before_spawn = self.read().await?;
        Ok(())
    }

    /// What `before_spawn` read, for the clear once this spawn's listener is bound.
    #[cfg(unix)]
    pub(crate) fn at_spawn(&self, slot: Arc<MarkerSlot>) -> SpawnMarker {
        SpawnMarker {
            path: self.path.clone(),
            bytes: self.before_spawn.clone(),
            slot,
        }
    }
}

/// The active marker as one spawn found it.
#[cfg(unix)]
pub(crate) struct SpawnMarker {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
    slot: Arc<MarkerSlot>,
}

#[cfg(unix)]
impl SpawnMarker {
    /// Removes the active marker once the spawn's listener is bound, as Python's own listen
    /// does, but only while it still holds the bytes it had before the spawn: a marker written
    /// since belongs to its writer. The source record stays. The check and the removal run under
    /// the slot's lock, so gdaemon's own writer cannot rename a marker in between; a CLI writes
    /// outside that lock. A failed removal is logged, and the start goes on. Blocking.
    pub(crate) fn clear_at_bind(&self) {
        let Some(bytes) = &self.bytes else {
            return;
        };
        let _state = self.slot.lock();
        let removed = match std::fs::read(&self.path) {
            Ok(current) if current == *bytes => std::fs::remove_file(&self.path),
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                target: "gobby.lifecycle",
                "failed to clear the shutdown marker {}: {error}",
                self.path.display()
            ),
        }
    }
}

impl IntentMarker {
    /// The fresh, unapplied intent a live backend has announced. Observing it does not consume it.
    pub async fn pending(&self, now: f64) -> io::Result<Option<Intent>> {
        Ok(self.fresh(now).await?.map(|marker| marker.intent))
    }

    pub async fn after_exit(&mut self, now: f64) -> io::Result<Option<Intent>> {
        Ok(self
            .after_exit_with_origin(now)
            .await?
            .map(|(intent, _, _)| intent))
    }

    /// Consumes the fresh marker as `after_exit` does, with who wrote it and the wall-clock
    /// second it was written: the caller judges the very record it applies.
    pub async fn after_exit_with_origin(
        &mut self,
        now: f64,
    ) -> io::Result<Option<(Intent, String, f64)>> {
        if let Some(hold) = &self.hold {
            let mut held = hold.held.clone();
            if *held.borrow() {
                hold.parked.notify_one();
            }
            // A dropped sender ends the hold, so a test that fails cannot strand the supervisor.
            let _ = held.wait_for(|held| !*held).await;
        }
        let Some(marker) = self.fresh(now).await? else {
            return Ok(None);
        };
        self.consumed.insert(marker.digest);
        if !marker.restart {
            match tokio::fs::remove_file(&self.path).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Some((marker.intent, marker.source, marker.timestamp)))
    }

    /// Decodes the marker when it is fresh and not yet applied to this backend generation.
    async fn fresh(&self, now: f64) -> io::Result<Option<Fresh>> {
        let Some(bytes) = self.read().await? else {
            return Ok(None);
        };
        if self.before_spawn.as_ref() == Some(&bytes) {
            return Ok(None);
        }
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        if self.consumed.contains(&digest) {
            return Ok(None);
        }
        let Some(record) = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
        else {
            return Ok(None);
        };
        let timestamp = record.get("timestamp").and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str()?.trim().parse().ok())
        });
        let Some(timestamp) = timestamp.filter(|value| value.is_finite()) else {
            return Ok(None);
        };
        let age = now - timestamp;
        if !now.is_finite() || !(0.0..120.0).contains(&age) {
            return Ok(None);
        }
        let restart = record.get("intent").and_then(Value::as_str) == Some("restart");
        let drain = record
            .get("details")
            .and_then(|details| details.get("drain_terminals"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Full restart keeps the marker for health clients but retires this
        // supervisor. The CLI starts its successor after the owner exits.
        let restart_backend = restart
            && record
                .get("details")
                .and_then(|details| details.get("restart_scope"))
                .and_then(Value::as_str)
                != Some("supervisor");
        // Python treats maintenance and unknown intents as a stop for this owner.
        let intent = match (restart_backend, drain) {
            (false, false) => Intent::Stop,
            (true, false) => Intent::Restart,
            (false, true) => Intent::StopTerminals,
            (true, true) => Intent::RestartTerminals,
        };
        let source = record
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        Ok(Some(Fresh {
            digest,
            restart,
            intent,
            source,
            timestamp,
        }))
    }

    async fn read(&self) -> io::Result<Option<Vec<u8>>> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The intent an R6 stop marker records, in Python's spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerIntent {
    Stop,
    Restart,
}

/// Whether a stop's marker writer may still publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    /// The committed stop with this id may publish.
    Open(u64),
    /// Nothing may publish.
    Closed,
}

/// Where a write ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// Both files were renamed into place.
    Renamed,
    /// The slot was closed: the temps were removed and nothing was published.
    SlotClosed,
}

/// The one marker slot a stop control owns, shared by the driver and its blocking writer. Its
/// lock is held only around the slot check and the two renames, never across an await.
///
/// The close never takes the lock. `revoked` and `publishing` are a SeqCst pair: the close
/// stores `revoked` then loads `publishing`, and a writer under the lock stores `publishing`
/// then loads `revoked`. At least one sees the other, so either the writer publishes nothing or
/// the close reports it pending. Stop ids start at 1, and 0 means none.
pub struct MarkerSlot {
    publish_lock: std::sync::Mutex<SlotState>,
    /// The last stop whose close ran: its writer publishes nothing once it reads this.
    revoked: AtomicU64,
    /// The stop whose writer is past its revocation check and inside its renames.
    publishing: AtomicU64,
}

/// Clears `publishing` on every exit of a writer's renames, rename errors included.
struct Publishing<'a> {
    slot: &'a MarkerSlot,
    stop_id: u64,
}

impl<'a> Publishing<'a> {
    fn begin(slot: &'a MarkerSlot, stop_id: u64) -> Self {
        slot.publishing.store(stop_id, SeqCst);
        Self { slot, stop_id }
    }
}

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        let _ = self
            .slot
            .publishing
            .compare_exchange(self.stop_id, 0, SeqCst, SeqCst);
    }
}

impl MarkerSlot {
    pub fn new() -> Self {
        Self {
            publish_lock: std::sync::Mutex::new(SlotState::Closed),
            revoked: AtomicU64::new(0),
            publishing: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.publish_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The slot's state now. Blocking while a writer is inside its renames.
    pub fn state(&self) -> SlotState {
        *self.lock()
    }

    /// Holds the publish lock, as a writer inside its renames does, until the guard drops.
    #[cfg(all(test, unix))]
    pub(crate) fn hold(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.lock()
    }

    /// Holds the lock as `stop_id`'s writer inside its renames does, past its revocation
    /// check, until the returned guards drop.
    #[cfg(all(test, unix))]
    pub(crate) fn hold_publishing(
        &self,
        stop_id: u64,
    ) -> (std::sync::MutexGuard<'_, SlotState>, impl Drop + '_) {
        let state = self.lock();
        (state, Publishing::begin(self, stop_id))
    }

    /// Whether `stop_id`'s close has revoked its writer.
    #[cfg(all(test, unix))]
    pub(crate) fn revoked(&self, stop_id: u64) -> bool {
        self.revoked.load(SeqCst) == stop_id
    }
}

impl Default for MarkerSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Opens `slot` for the committed stop `stop_id`. Blocking.
pub fn open_slot(slot: &MarkerSlot, stop_id: u64) {
    *slot.lock() = SlotState::Open(stop_id);
}

/// Closes `slot` for the stop `stop_id`, so its writer still running publishes nothing, and
/// returns whether that writer is already inside its renames (pending). Never blocks: any
/// holder of the lock, this stop's writer or a stale one, leaves the revocation in force. A
/// slot a later stop already opened stays open for the successor's writer.
pub fn close_slot(slot: &MarkerSlot, stop_id: u64) -> bool {
    slot.revoked.store(stop_id, SeqCst);
    let pending = slot.publishing.load(SeqCst) == stop_id;
    // The state follows when the lock is free; the revocation alone stops the writer.
    let state = match slot.publish_lock.try_lock() {
        Ok(state) => Some(state),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    if let Some(mut state) = state
        && *state == SlotState::Open(stop_id)
    {
        *state = SlotState::Closed;
    }
    pending
}

const ACTIVE_MARKER: &str = "shutdown_intent_active.json";
const SOURCE_MARKER: &str = "shutdown_source.json";

#[cfg(windows)]
fn flush_windows_marker(file: &std::fs::File) -> io::Result<()> {
    file.sync_all()
}

/// One staged `.<name>.<uuid>.tmp` sibling. Dropped, it removes the temp; after its rename the
/// removal finds nothing. Its bytes are flushed with plain fsync, as Python's `os.fsync` does
/// (src/gobby/shutdown_intent.py:177), not with a full drive-cache flush.
struct Staged(PathBuf);

impl Staged {
    fn write(home: &Path, name: &str, bytes: &[u8]) -> io::Result<Self> {
        use std::io::Write as _;
        let path = home.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let staged = Self(path);
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        rustix::fs::fsync(&file)?;
        #[cfg(windows)]
        flush_windows_marker(&file)?;
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Python's `write_shutdown_intent` record, with gdaemon as the sender.
fn marker_record(
    source: &str,
    intent: MarkerIntent,
    details: Option<serde_json::Map<String, Value>>,
) -> io::Result<Vec<u8>> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs_f64();
    let mut details = details.unwrap_or_default();
    let argv: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    details.insert("sender_argv".into(), argv.into());
    #[cfg(unix)]
    let ppid = Value::from(std::os::unix::process::parent_id());
    #[cfg(not(unix))]
    let ppid = Value::Null;
    details.insert("sender_ppid".into(), ppid);
    let cwd = std::env::current_dir()
        .map(|cwd| Value::from(cwd.to_string_lossy().into_owned()))
        .unwrap_or(Value::Null);
    details.insert("sender_cwd".into(), cwd);
    let intent = match intent {
        MarkerIntent::Stop => "stop",
        MarkerIntent::Restart => "restart",
    };
    let record = serde_json::json!({
        "source": source,
        "intent": intent,
        "sender_pid": std::process::id(),
        "timestamp": timestamp,
        "details": details,
    });
    serde_json::to_vec(&record).map_err(io::Error::other)
}

/// Writes Python's two marker files for the stop `stop_id` while `slot` is open for it. Each
/// file is staged as a `.<name>.<uuid>.tmp` sibling, then both are renamed under the slot
/// check and the writers' lock. A closed slot, or a lock held too long, removes both temps and
/// publishes nothing. Blocking.
pub fn publish_intent(
    home: &Path,
    slot: &MarkerSlot,
    stop_id: u64,
    source: &str,
    intent: MarkerIntent,
    details: Option<serde_json::Map<String, Value>>,
) -> io::Result<Published> {
    let bytes = marker_record(source, intent, details)?;
    std::fs::create_dir_all(home)?;
    let staged = [
        (Staged::write(home, SOURCE_MARKER, &bytes)?, SOURCE_MARKER),
        (Staged::write(home, ACTIVE_MARKER, &bytes)?, ACTIVE_MARKER),
    ];
    {
        // Taken before the slot, so a wait here never holds up the slot's closer.
        #[cfg(unix)]
        let _writers = lock_writers(home)?;
        let state = slot.lock();
        if *state != SlotState::Open(stop_id) {
            return Ok(Published::SlotClosed);
        }
        let _publishing = Publishing::begin(slot, stop_id);
        if slot.revoked.load(SeqCst) == stop_id {
            return Ok(Published::SlotClosed);
        }
        // Python's order: the persistent source record, then the active marker.
        for (temp, name) in &staged {
            std::fs::rename(&temp.0, home.join(name))?;
        }
    }
    drop(staged);
    #[cfg(unix)]
    sync_home(home)?;
    Ok(Published::Renamed)
}

/// How long a marker writer waits for the writers' lock: below the daemon's `MARKER_IO`. A holder
/// only renames, or checks and removes, two files.
#[cfg(unix)]
const WRITER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// The lock that every marker writer holds while it puts a record in place, Python's
/// `_write_marker_atomically` (src/gobby/shutdown_intent.py) included. Blocking.
#[cfg(unix)]
fn lock_writers(home: &Path) -> io::Result<gobby_core::durable_file::FileLock> {
    let deadline = std::time::Instant::now() + WRITER_LOCK_WAIT;
    let marker = home.join(ACTIVE_MARKER);
    loop {
        if let Some(lock) = gobby_core::durable_file::try_exclusive_file_lock(&marker)? {
            return Ok(lock);
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another process holds the shutdown marker lock",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Removes the two marker files that this process published, each only while it holds this
/// process's record. The writers' lock covers the check and the removal, so another writer's
/// record is never moved or removed. Without the lock both files stay. Best effort. Blocking.
#[cfg(unix)]
pub(crate) fn withdraw_own_intent(home: &Path) {
    withdraw_checked(home, || {});
}

/// No signal is sent on this platform, so no record of one is withdrawn.
#[cfg(not(unix))]
pub(crate) fn withdraw_own_intent(_home: &Path) {}

/// `checked` runs between the check of each own record and its removal.
#[cfg(unix)]
fn withdraw_checked(home: &Path, mut checked: impl FnMut()) {
    let Ok(_writers) = lock_writers(home) else {
        return;
    };
    // Hooks and the supervisor act on the active marker, so it goes first.
    for name in [ACTIVE_MARKER, SOURCE_MARKER] {
        let path = home.join(name);
        if is_own_record(&path) {
            checked();
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(unix)]
fn is_own_record(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|record| record["sender_pid"] == std::process::id())
}

/// Flushes the home after both renames with plain fsync, as Python's `_fsync_parent_directory`
/// does (src/gobby/shutdown_intent.py:194-218). An errno it counts as unsupported, from the open
/// or from the flush, skips the flush: both markers are already in place.
#[cfg(unix)]
fn sync_home(home: &Path) -> io::Result<()> {
    let tolerate = |error: io::Error| {
        if dir_sync_unsupported(&error) {
            Ok(())
        } else {
            Err(error)
        }
    };
    let dir = match std::fs::File::open(home) {
        Ok(dir) => dir,
        Err(error) => return tolerate(error),
    };
    rustix::fs::fsync(&dir)
        .map_err(io::Error::from)
        .or_else(tolerate)
}

/// Python's `unsupported_errors` for a directory flush (src/gobby/shutdown_intent.py:198-204):
/// EACCES, EBADF, EINVAL, ENOTSUP and EPERM. Only the home's flush reads it.
#[cfg(unix)]
fn dir_sync_unsupported(error: &io::Error) -> bool {
    use rustix::io::Errno;
    [
        Errno::ACCESS,
        Errno::BADF,
        Errno::INVAL,
        Errno::NOTSUP,
        Errno::PERM,
    ]
    .iter()
    .any(|errno| error.raw_os_error() == Some(errno.raw_os_error()))
}

#[cfg(test)]
#[path = "shutdown_intent/publish_tests.rs"]
mod publish_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn consumed_stop_removes_marker_and_restart_retains_it() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("shutdown_intent_active.json");
        for (intent, drain, scope, expected) in [
            ("stop", false, None, Intent::Stop),
            ("stop", true, None, Intent::StopTerminals),
            ("restart", false, None, Intent::Restart),
            ("restart", true, None, Intent::RestartTerminals),
            ("restart", false, Some("supervisor"), Intent::Stop),
            ("restart", true, Some("supervisor"), Intent::StopTerminals),
            ("stop", false, Some("supervisor"), Intent::Stop),
            ("stop", true, Some("supervisor"), Intent::StopTerminals),
        ] {
            let mut marker = IntentMarker::new(home.path());
            marker.before_spawn().await?;
            let bytes = serde_json::to_vec(&serde_json::json!({
                "intent": intent, "timestamp": 1000.0,
                "details": {"drain_terminals": drain, "restart_scope": scope}
            }))?;
            tokio::fs::write(&path, &bytes).await?;
            assert_eq!(marker.after_exit(1010.0).await?, Some(expected));
            if intent == "restart" {
                assert_eq!(tokio::fs::read(&path).await?, bytes);
                let mut successor = IntentMarker::new(home.path());
                successor.before_spawn().await?;
                assert_eq!(successor.after_exit(1015.0).await?, None);
                tokio::fs::remove_file(&path).await?;
            } else {
                assert!(
                    !path.exists(),
                    "consumed STOP must remove the active marker"
                );
            }
        }
        Ok(())
    }
}
