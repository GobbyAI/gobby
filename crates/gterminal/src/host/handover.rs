//! Host upgrade handover (Decision 12): the state file an upgrading image
//! writes before exec and the next image restores from. It names every
//! carried descriptor, so only the socket owner may read it.

use std::fs;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::events::HostEvents;
use super::state::Inner;
use crate::pane::{ChildExit, PaneCoreHandover};
use crate::protocol::ObservationState;

pub(crate) mod fallback;
pub(crate) mod restore;

pub const FORMAT_VERSION: u32 = 1;
pub const SUPPORTED_FORMAT_VERSIONS: &[u32] = &[FORMAT_VERSION];
/// The state file's name inside the socket directory.
pub const STATE_FILE: &str = "gterm-handover.json";

/// The handover runs between the running release and its successor, so this
/// image must read what the previous release writes. A field added here needs
/// a `serde` default derived from the carried state until that release ships;
/// `tests/fixtures/handover_state/` holds the previous release's file, and
/// `read_state_accepts_the_previous_release_state` fails without the default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoverState {
    pub format_version: u32,
    pub host_epoch: String,
    pub generation: u64,
    pub host_pid: u32,
    /// `CLOCK_MONOTONIC` time, from [`monotonic_now_ns`], after which the
    /// restore must not start.
    pub deadline_monotonic_ns: u64,
    pub attempt: UpgradeAttempt,
    pub previous_image: PathBuf,
    /// The running host's argv without the resume flags.
    pub argv: Vec<String>,
    pub control_listener_fd: RawFd,
    pub frames_listener_fd: RawFd,
    pub next_host_id: u64,
    /// Physical stream IDs cannot be reused while this host epoch survives.
    /// gterm 0.1.15 writes none: no carried pane names an attachment id, and
    /// that release never told a client one, so 1 is past every restored id.
    #[serde(default = "first_attachment")]
    pub next_attachment: u64,
    pub events: CarriedEvents,
    pub panes: Vec<CarriedPane>,
}

/// One past the highest restored attachment id; a host starts at the same id.
fn first_attachment() -> u64 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeAttempt {
    pub attempt_id: String,
    pub candidate_sha256: String,
    pub previous_sha256: String,
}

/// The event cursor and the replay ring, each event with its `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CarriedEvents {
    pub cursor: u64,
    pub ring: Vec<Value>,
    /// Optional evidence for composer recovery. Decode separately so an
    /// unreadable checkpoint blocks wakes without losing the carried panes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_history: Option<Value>,
}

/// One committed native pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CarriedPane {
    pub host_terminal_id: String,
    pub terminal_id: String,
    pub spawn_key: String,
    pub master_fd: RawFd,
    pub pid: u32,
    pub pgid: i32,
    pub start_time: f64,
    pub title: String,
    pub rows: u16,
    pub cols: u16,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub last_seq: u64,
    pub fingerprint: u64,
    pub observation_state: ObservationState,
    pub observation_generation: u64,
    pub observer_generation: u64,
    pub written_bytes: u64,
    pub dropped_bytes: u64,
    pub total_bytes: u64,
    pub truncated: bool,

    pub reported_cwd: Option<PathBuf>,
    pub reservation_id: String,
    pub reserve_key: String,
    pub reserve_generation: u64,
    pub observer_bind: CarriedObserverBind,
    /// The pane's prepared reservation, when it is still registered.
    pub reservation: Option<CarriedReservation>,
    /// An exit recorded but not yet delivered as `terminal_exited`.
    pub exit: Option<ChildExit>,
    /// The pane terminal's snapshot, from [`encode_snapshot`].
    pub snapshot_b64: String,
    pub core: PaneCoreHandover,
}

/// A slot's observer bind. A bind held by a live attachment is carried as
/// `Entitled`: every attachment closes at exec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CarriedObserverBind {
    None,
    Reserved {
        reservation_id: String,
        generation: u64,
    },
    Entitled {
        reservation_id: String,
        generation: u64,
    },
}

/// A prepared reservation, carried without the connection that made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedReservation {
    pub id: String,
    pub key: String,
    pub generation: u64,
    pub terminal_id: String,
    pub identity: Option<CarriedIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedIdentity {
    pub terminal_id: String,
    pub spawn_key: String,
}

/// How an upgrade attempt ended in the image that reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpgradeOutcome {
    Succeeded,
    /// The new image failed its restore and this earlier image resumed.
    Fallback(RestoreFailure),
    /// The candidate failed its resume probe; nothing was quiesced.
    Refused,
    /// The write guard was not free within its retry, or the recheck under
    /// it found the host busy or draining.
    Deferred(UpgradeReason),
    /// A step before exec failed and every pane resumed.
    Aborted(UpgradeReason),
    /// `execve` failed with `errno` and every pane resumed.
    RolledBack {
        errno: i32,
    },
}

/// Why an attempt deferred or aborted, as `ping` and `host_upgrade_failed`
/// name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpgradeReason {
    HostBusy,
    HostDraining,
    QuiesceTimeout,
    SoftDeadline,
    CaptureFailed,
    StateWriteFailed,
    /// The pin no longer hashes to the candidate the probe accepted.
    PinMismatch,
}

impl UpgradeReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            UpgradeReason::HostBusy => "host_busy",
            UpgradeReason::HostDraining => "host_draining",
            UpgradeReason::QuiesceTimeout => "quiesce_timeout",
            UpgradeReason::SoftDeadline => "soft_deadline",
            UpgradeReason::CaptureFailed => "capture_failed",
            UpgradeReason::StateWriteFailed => "state_write_failed",
            UpgradeReason::PinMismatch => "pin_mismatch",
        }
    }
}

/// Why a new image's restore failed, as the fallback's outcome names it. The
/// failing image hands it to the earlier one through [`RESTORE_FAILURE_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreFailure {
    /// The state file did not parse as this image's handover state.
    StateUnreadable,
    /// The image rejected the argv the earlier image recorded.
    ArgsRejected,
    /// The control token or host config was unusable.
    SetupFailed,
    /// Verifying the state or staging a pane, listener, or pin failed.
    StageFailed,
    Panicked,
    /// The failing image named no reason, as releases before 0.1.17 do.
    Unreported,
}

/// The environment variable carrying a [`RestoreFailure`] across the fallback
/// exec. An argument would not do: the earlier image refuses unknown ones.
pub(crate) const RESTORE_FAILURE_ENV: &str = "GTERM_RESTORE_FAILURE";

impl RestoreFailure {
    const ALL: [RestoreFailure; 6] = [
        RestoreFailure::StateUnreadable,
        RestoreFailure::ArgsRejected,
        RestoreFailure::SetupFailed,
        RestoreFailure::StageFailed,
        RestoreFailure::Panicked,
        RestoreFailure::Unreported,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RestoreFailure::StateUnreadable => "state_unreadable",
            RestoreFailure::ArgsRejected => "args_rejected",
            RestoreFailure::SetupFailed => "setup_failed",
            RestoreFailure::StageFailed => "stage_failed",
            RestoreFailure::Panicked => "restore_panicked",
            RestoreFailure::Unreported => "restore_failed",
        }
    }

    /// The reason a failing image reported, or [`RestoreFailure::Unreported`].
    pub(crate) fn reported(value: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|failure| Some(failure.as_str()) == value)
            .unwrap_or(RestoreFailure::Unreported)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpgradeRecord {
    pub(crate) attempt: UpgradeAttempt,
    pub(crate) outcome: Option<UpgradeOutcome>,
}

/// Host-wide state rebuilt from a handover, ready for `HostState::restored`.
pub(crate) struct CarriedHost {
    pub(crate) host_epoch: String,
    pub(crate) generation: u64,
    pub(crate) upgrade: UpgradeRecord,
    pub(crate) events: HostEvents,
    pub(crate) inner: Inner,
}

pub fn encode_snapshot(snapshot: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(snapshot)
}

fn decode_snapshot(snapshot_b64: &str) -> io::Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(snapshot_b64)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("pane snapshot: {err}")))
}

/// `CLOCK_MONOTONIC` in nanoseconds; it keeps counting across `execve`.
pub fn monotonic_now_ns() -> u64 {
    // SAFETY: timespec is plain data that clock_gettime fills.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: now is a valid out-pointer and CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    (now.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(now.tv_nsec as u64)
}

/// Writes the state file durably with mode 0600: `stage_state`, then
/// `commit_state`.
pub fn write_state(path: &Path, state: &HandoverState) -> io::Result<()> {
    commit_state(&stage_state(path, state)?, path)
}

/// A state file staged beside its target under a name no other call shares.
/// Dropping it removes that file, so a late or failed stage leaves nothing;
/// after `commit_state` the name is gone and the drop finds nothing.
#[derive(Debug)]
pub struct StagedState(PathBuf);

impl Drop for StagedState {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Every `HandoverState` field but `panes`, in declaration order.
#[derive(Serialize)]
struct StateHead<'a> {
    format_version: u32,
    host_epoch: &'a str,
    generation: u64,
    host_pid: u32,
    deadline_monotonic_ns: u64,
    attempt: &'a UpgradeAttempt,
    previous_image: &'a Path,
    argv: &'a [String],
    control_listener_fd: RawFd,
    frames_listener_fd: RawFd,
    next_host_id: u64,
    next_attachment: u64,
    events: &'a CarriedEvents,
}

/// Encodes `state` exactly as `serde_json::to_vec` would.
///
/// The panes are serialized inside the upgrade's soft window, on the machine's cores. Lanes beyond
/// the core count only add contention, so the lane count is capped at `available_parallelism`
/// rather than one thread per pane, which grew without bound with the pane count.
fn encode_state(state: &HandoverState) -> io::Result<Vec<u8>> {
    encode_state_with_lanes(
        state,
        std::thread::available_parallelism().map_or(1, usize::from),
    )
}

/// Encodes the state with panes serialized on at most `lanes` threads. The bytes do not depend on
/// `lanes`: each lane takes a contiguous run of panes, and the runs are joined in carried order.
fn encode_state_with_lanes(state: &HandoverState, lanes: usize) -> io::Result<Vec<u8>> {
    let head = StateHead {
        format_version: state.format_version,
        host_epoch: &state.host_epoch,
        generation: state.generation,
        host_pid: state.host_pid,
        deadline_monotonic_ns: state.deadline_monotonic_ns,
        attempt: &state.attempt,
        previous_image: &state.previous_image,
        argv: &state.argv,
        control_listener_fd: state.control_listener_fd,
        frames_listener_fd: state.frames_listener_fd,
        next_host_id: state.next_host_id,
        next_attachment: state.next_attachment,
        events: &state.events,
    };
    let mut out = serde_json::to_vec(&head).map_err(io::Error::other)?;
    // The head closes its object; reopen it for the panes, which come last.
    out.pop();
    out.extend_from_slice(b",\"panes\":[");
    let per_lane = state.panes.len().div_ceil(lanes.max(1)).max(1);
    let encoded: Vec<io::Result<Vec<u8>>> = std::thread::scope(|scope| {
        let workers: Vec<_> = state
            .panes
            .chunks(per_lane)
            .map(|lane| scope.spawn(move || encode_lane(lane)))
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("pane encoding panicked")))
            })
            .collect()
    });
    for (index, lane) in encoded.into_iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&lane?);
    }
    out.extend_from_slice(b"]}");
    Ok(out)
}

/// Serializes one lane's panes as comma-separated JSON values, in order.
fn encode_lane(panes: &[CarriedPane]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for (index, pane) in panes.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&serde_json::to_vec(pane).map_err(io::Error::other)?);
    }
    Ok(out)
}

/// Writes `state` to a private file of its own beside `path` and `fsync`s it.
/// Nothing reads that file until `commit_state` puts it in place.
pub fn stage_state(path: &Path, state: &HandoverState) -> io::Result<StagedState> {
    let (dir, prefix) = staged_prefix(path)?;
    let temp = dir.join(format!("{prefix}{}{STAGED_SUFFIX}", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let staged = StagedState(temp);
    file.write_all(&encode_state(state)?)?;
    file.flush()?;
    file.sync_all()?;
    Ok(staged)
}

/// Renames a staged state file over `path`, then `fsync`s the directory.
pub fn commit_state(staged: &StagedState, path: &Path) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "state path has no parent"))?;
    fs::rename(&staged.0, path)?;
    fs::File::open(dir)?.sync_all()
}

/// Removes every staged state file beside `path`. Only the socket owner calls
/// it, before it can stage one itself, so each is an earlier image's or a dead
/// host's.
pub fn remove_staged(path: &Path) {
    let Ok((dir, prefix)) = staged_prefix(path) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(STAGED_SUFFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

const STAGED_SUFFIX: &str = ".tmp";

/// The directory beside `path` and the name prefix of its staged files.
fn staged_prefix(path: &Path) -> io::Result<(&Path, String)> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "state path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "state path has no name"))?;
    Ok((dir, format!(".{}.", name.to_string_lossy())))
}

/// Reads a state file, refusing a format this image does not support.
pub fn read_state(path: &Path) -> io::Result<HandoverState> {
    parse_state(state_value(path)?)
}

/// A state file as JSON, before it is checked against this image's types.
pub(crate) fn state_value(path: &Path) -> io::Result<Value> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub(crate) fn parse_state(value: Value) -> io::Result<HandoverState> {
    let version = value.get("format_version").and_then(Value::as_u64);
    if !version.is_some_and(|version| {
        SUPPORTED_FORMAT_VERSIONS
            .iter()
            .any(|supported| u64::from(*supported) == version)
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported handover format {version:?}"),
        ));
    }
    serde_json::from_value(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests;
