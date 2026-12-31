use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::constant_time_eq;
use crate::durable_file::{FileLock, durable_replace, try_exclusive_lock};
use crate::installed_set::{IDENTITY_STAMP_NAME, native_bin_name, promotion::release};
use crate::version_pins::MANAGED_BIN_VERSION_PINS;

use super::{parse_expiry, read_state, section};
use crate::installed_set::promotion::stage::StagingDirectory;

pub(super) const STORE: &str = "generations";
const STATE: &str = "state.json";
const MANIFEST: &str = "manifest.json";
const FORMAT: u64 = 1;
const KEEP: usize = 3;
const FREE_SPACE_MARGIN: u64 = 16 * 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(50);
const ALIAS: &str = "gobby";

/// Exclusive ownership of the generation store across a promotion.
pub struct GenerationLock {
    pub(super) bin_dir: PathBuf,
    _lock: FileLock,
}

impl GenerationLock {
    pub(in crate::installed_set::promotion) fn try_member_lock(
        bin_dir: &Path,
        member: &str,
    ) -> io::Result<FileLock> {
        let lock = open_lock(bin_dir, &format!("{member}.lock"))?;
        if !try_exclusive_lock(&lock)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{member} binary promotion lock is busy"),
            ));
        }
        Ok(FileLock::from_locked(lock))
    }

    /// Take the same lock as the Python generation store, with its bounded wait.
    pub fn acquire(bin_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(bin_dir)?;
        let bin_dir = bin_dir.canonicalize()?;
        let lock = open_lock(&bin_dir, "generations.lock")?;
        let start = Instant::now();
        loop {
            if try_exclusive_lock(&lock)? {
                return Ok(Self {
                    bin_dir,
                    _lock: FileLock::from_locked(lock),
                });
            }
            let remaining = LOCK_WAIT.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "generation store is busy; another promotion is retaining generations",
                ));
            }
            std::thread::sleep(remaining.min(LOCK_POLL));
        }
    }

    /// Preserve outgoing bytes while the caller keeps the lock across promotion.
    pub fn retain_outgoing(
        &mut self,
        members: &[&str],
        now: SystemTime,
    ) -> io::Result<Option<String>> {
        let bin_dir = self.bin_dir.as_path();
        let names = installed_members(bin_dir, members.iter().copied());
        if names.is_empty() {
            return Ok(None);
        }
        let store = bin_dir.join(STORE);
        let mut state = load_state(&store)?;
        let mut generations = list_generations(&store)?;
        if unchanged(bin_dir, &names, &generations)? {
            return Ok(None);
        }
        let now = OffsetDateTime::from(now);
        let seq = next_sequence(&state, &generations)?;
        let next = seq.checked_add(1).ok_or_else(invalid_sequence)?;
        let installed = section(&state, "installed").map_err(invalid_data)?;
        let retention = Retention::read(bin_dir, &state, now)?;
        create_directory(&store)?;
        let generation = capture(bin_dir, &store, &names, installed, seq, now)?;
        let id = generation.id.clone();
        generations.push(generation);
        let kept = retention.kept_ids(&generations);
        state.insert("next_seq".into(), next.into());
        write_state(&store, state)?;
        prune(&store, &generations, &kept)?;
        Ok(Some(id))
    }

    /// Atomically attribute a promotion to the digests actually installed.
    /// A per-member source commit, including an explicit `None`, overrides the default.
    pub fn record_promotion(
        &mut self,
        members: &[&str],
        source_commit: Option<&str>,
        source_commits: &[(&str, Option<&str>)],
        now: SystemTime,
    ) -> io::Result<()> {
        let names = managed_members(members.iter().copied());
        if names.is_empty() {
            return Ok(());
        }
        let bin_dir = self.bin_dir.as_path();
        let store = bin_dir.join(STORE);
        let mut state = load_state(&store)?;
        let now = OffsetDateTime::from(now);
        let hold = active_hold(&state, now);
        let mut installed = section(&state, "installed")
            .map_err(invalid_data)?
            .cloned()
            .unwrap_or_default();
        let promoted_at = timestamp(now);
        for name in names {
            let commit = source_commits
                .iter()
                .rev()
                .find(|(member, _)| *member == name)
                .map_or(source_commit, |(_, commit)| *commit);
            installed.insert(
                name.to_owned(),
                json!({
                    "promoted_at": promoted_at,
                    "source_commit": commit,
                    "session_id": hold.and_then(|entry| entry.get("session_id")),
                    "task_id": hold.and_then(|entry| entry.get("task_id")),
                    "sha256": installed_digest(bin_dir, name)?,
                }),
            );
        }
        state.insert("installed".into(), installed.into());
        write_state(&store, state)
    }
}

/// Preserve outgoing bytes, bypassing lock contention when the bytes are already retained.
pub fn retain_outgoing(
    bin_dir: &Path,
    members: &[&str],
    now: SystemTime,
) -> io::Result<Option<String>> {
    let names = installed_members(bin_dir, members.iter().copied());
    if names.is_empty() || unchanged(bin_dir, &names, &list_generations(&bin_dir.join(STORE))?)? {
        return Ok(None);
    }
    GenerationLock::acquire(bin_dir)?.retain_outgoing(members, now)
}

/// Explain why retention cannot proceed, including whether the store can be written.
pub fn retention_refusal(bin_dir: &Path, now: SystemTime) -> Option<String> {
    retention_preflight(bin_dir, OffsetDateTime::from(now))
        .err()
        .map(|error| format!("generation retention unavailable: {error}"))
}

fn retention_preflight(bin_dir: &Path, now: OffsetDateTime) -> io::Result<()> {
    match bin_dir.metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let store = bin_dir.join(STORE);
    create_directory(&store)?;
    probe_writable(&store)?;
    let state = load_state(&store)?;
    let generations = list_generations(&store)?;
    next_sequence(&state, &generations)?
        .checked_add(1)
        .ok_or_else(invalid_sequence)?;
    section(&state, "installed").map_err(invalid_data)?;
    Retention::read(bin_dir, &state, now)?;

    let mut needed = FREE_SPACE_MARGIN;
    let names = MANAGED_BIN_VERSION_PINS.iter().map(|pin| pin.name);
    for name in installed_members(bin_dir, names) {
        for file in member_files(bin_dir, name) {
            needed = needed.saturating_add(bin_dir.join(file).metadata()?.len());
        }
    }
    let free = free_bytes(&store)?;
    if free < needed {
        return Err(io::Error::other(format!(
            "{free} bytes free in {}, {needed} needed",
            store.display()
        )));
    }
    Ok(())
}

fn invalid_data(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn probe_writable(store: &Path) -> io::Result<()> {
    let path = store.join(format!(
        ".retention-probe-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    drop(options.open(&path)?);
    fs::remove_file(path)
}

fn invalid_sequence() -> io::Error {
    invalid_data("generation state next_seq is invalid")
}

pub(super) fn load_state(store: &Path) -> io::Result<Map<String, Value>> {
    if !is_directory(store)? {
        return Ok(Map::new());
    }
    Ok(read_state(&store.join(STATE), true)
        .map_err(invalid_data)?
        .unwrap_or_default())
}

pub(super) fn write_state(store: &Path, mut state: Map<String, Value>) -> io::Result<()> {
    create_directory(store)?;
    state.insert("format".into(), FORMAT.into());
    durable_replace(&store.join(STATE), &json_bytes(&state)?, 0o600)
}

fn managed_members<'a>(names: impl Iterator<Item = &'a str>) -> BTreeSet<&'a str> {
    names
        .filter(|name| MANAGED_BIN_VERSION_PINS.iter().any(|pin| pin.name == *name))
        .collect()
}

pub(super) fn installed_members<'a>(
    bin_dir: &Path,
    names: impl Iterator<Item = &'a str>,
) -> BTreeSet<&'a str> {
    managed_members(names)
        .into_iter()
        .filter(|name| bin_dir.join(native_bin_name(name)).is_file())
        .collect()
}

/// The SHA-256 of the installed binary `name` under `bin_dir`, or `None` when it is not installed.
pub fn installed_digest(bin_dir: &Path, name: &str) -> io::Result<Option<String>> {
    let path = bin_dir.join(native_bin_name(name));
    path.is_file()
        .then(|| release::file_digest(&path))
        .transpose()
}

fn member_files(bin_dir: &Path, name: &str) -> Vec<String> {
    let suffixes = [
        "-release-identity.json",
        "-version",
        "-install.json",
        "-source-sha256",
    ];
    let mut files: Vec<_> = suffixes
        .iter()
        .map(|suffix| format!(".{name}{suffix}"))
        .collect();
    match name {
        "gclient" => files.push(native_bin_name(ALIAS)),
        "gdaemon" => files.push(IDENTITY_STAMP_NAME.to_owned()),
        "ghook" => files.extend([
            ".ghook-compatibility".to_owned(),
            ".ghook-runtime.json".to_owned(),
        ]),
        _ => {}
    }
    files.push(native_bin_name(name));
    files.retain(|file| bin_dir.join(file).is_file());
    files.sort_unstable();
    files
}

pub(super) struct Generation {
    pub(super) id: String,
    pub(super) seq: u64,
    pub(super) created_at: Value,
    pub(super) members: Map<String, Value>,
}

impl Generation {
    pub(super) fn digest(&self, name: &str) -> Option<&str> {
        self.members.get(name)?.get("sha256")?.as_str()
    }
}

pub(super) fn list_generations(store: &Path) -> io::Result<Vec<Generation>> {
    if !is_directory(store)? {
        return Ok(Vec::new());
    }
    let mut generations = Vec::new();
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        // A directory entry supplies a single path component. Manifest IDs are never used as paths.
        if id.starts_with('.') {
            continue;
        }
        // The pre-lock scan can race a prune. Ignore an entry that vanished or is unreadable.
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() || is_link(&metadata) {
            continue;
        }
        if let Some((seq, created_at, members)) = read_manifest(&entry.path().join(MANIFEST)) {
            generations.push(Generation {
                id,
                seq,
                created_at,
                members,
            });
        }
    }
    generations.sort_by_key(|generation| generation.seq);
    Ok(generations)
}

fn read_manifest(path: &Path) -> Option<(u64, Value, Map<String, Value>)> {
    let mut options = OpenOptions::new();
    no_follow(options.read(true));
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || is_link(&metadata) {
        return None;
    }
    let mut manifest: Map<String, Value> = serde_json::from_reader(BufReader::new(file)).ok()?;
    if manifest.get("format")?.as_u64()? != FORMAT {
        return None;
    }
    let seq = manifest.get("seq")?.as_u64()?;
    let Value::Object(members) = manifest.remove("members")? else {
        return None;
    };
    let created_at = manifest.remove("created_at").unwrap_or(Value::Null);
    Some((seq, created_at, members))
}

pub(super) fn next_sequence(
    state: &Map<String, Value>,
    generations: &[Generation],
) -> io::Result<u64> {
    let next = match state.get("next_seq") {
        Some(value) => value
            .as_u64()
            .filter(|seq| *seq > 0)
            .ok_or_else(invalid_sequence)?,
        None => 1,
    };
    let newest = generations.last().map_or(0, |generation| generation.seq);
    Ok(next.max(newest.checked_add(1).ok_or_else(invalid_sequence)?))
}

fn unchanged(
    bin_dir: &Path,
    names: &BTreeSet<&str>,
    generations: &[Generation],
) -> io::Result<bool> {
    for &name in names {
        let Some(previous) = generations
            .iter()
            .rev()
            .find(|generation| generation.members.contains_key(name))
            .and_then(|generation| generation.digest(name))
        else {
            return Ok(false);
        };
        let digest = release::file_digest(&bin_dir.join(native_bin_name(name)))?;
        if !constant_time_eq(digest.as_bytes(), previous.as_bytes()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn capture(
    bin_dir: &Path,
    store: &Path,
    names: &BTreeSet<&str>,
    installed: Option<&Map<String, Value>>,
    seq: u64,
    now: OffsetDateTime,
) -> io::Result<Generation> {
    let id = format!(
        "{seq:06}-{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let destination = store.join(&id);
    match destination.symlink_metadata() {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "generation already exists",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let staging = StagingDirectory::create(store, &id)?;
    let mut members = Map::new();
    for &name in names {
        let provenance = installed.and_then(|entries| entries.get(name));
        members.insert(
            name.to_owned(),
            capture_member(bin_dir, name, staging.path(), provenance)?,
        );
    }
    let manifest = json!({
        "format": FORMAT,
        "id": id,
        "seq": seq,
        "created_at": timestamp(now),
        "schema_identity": optional_json(&bin_dir.join(IDENTITY_STAMP_NAME)),
        "members": members,
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staging.path().join(MANIFEST))?;
    file.write_all(&json_bytes(&manifest)?)?;
    file.sync_all()?;
    drop(file);
    sync_directory(staging.path())?;
    fs::rename(staging.path(), destination)?;
    sync_directory(store)?;
    Ok(Generation {
        id,
        seq,
        created_at: Value::String(timestamp(now)),
        members,
    })
}

fn capture_member(
    bin_dir: &Path,
    name: &str,
    staging: &Path,
    installed: Option<&Value>,
) -> io::Result<Value> {
    let files = member_files(bin_dir, name);
    for file in &files {
        let mut input = release::open_regular(&bin_dir.join(file))?;
        let mode = input.metadata()?.permissions();
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staging.join(file))?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(mode)?;
        output.sync_all()?;
    }
    let receipt = optional_json(&staging.join(format!(".{name}-release-identity.json")));
    let digest = release::file_digest(&staging.join(native_bin_name(name)))?;
    let provenance = installed.filter(|entry| {
        entry
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(|sha| constant_time_eq(sha.as_bytes(), digest.as_bytes()))
    });
    let field = |key| {
        provenance
            .and_then(|entry| entry.get(key))
            .and_then(Value::as_str)
    };
    let mut record = json!({
        "sha256": digest,
        "version": receipt.get("version").and_then(Value::as_str),
        "source_identity": receipt.get("source_identity").and_then(Value::as_str),
        "promoted_at": field("promoted_at"),
        "source_commit": field("source_commit"),
        "session_id": field("session_id"),
        "task_id": field("task_id"),
        "files": files,
    });
    if name == "gclient" {
        record["alias"] = files.contains(&native_bin_name(ALIAS)).into();
    }
    Ok(record)
}

fn optional_json(path: &Path) -> Value {
    release::open_regular(path)
        .ok()
        .and_then(|file| serde_json::from_reader(BufReader::new(file)).ok())
        .unwrap_or(Value::Null)
}

fn json_bytes(value: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(invalid_data)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn timestamp(now: OffsetDateTime) -> String {
    let mut value = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let micros = now.microsecond();
    if micros != 0 {
        value.push_str(&format!(".{micros:06}"));
    }
    value.push_str("+00:00");
    value
}

fn active_hold(state: &Map<String, Value>, now: OffsetDateTime) -> Option<&Map<String, Value>> {
    state
        .get("hold")?
        .as_object()
        .filter(|hold| !is_expired(hold.get("expires_at"), now))
}

pub(super) fn is_expired(value: Option<&Value>, now: OffsetDateTime) -> bool {
    value
        .and_then(Value::as_str)
        .and_then(parse_expiry)
        .is_some_and(|expiry| expiry <= now)
}

struct Retention<'a> {
    pins: HashSet<&'a str>,
    first_held_sequence: Option<u64>,
    daemon_digest: Option<String>,
}

impl<'a> Retention<'a> {
    fn read(
        bin_dir: &Path,
        state: &'a Map<String, Value>,
        now: OffsetDateTime,
    ) -> io::Result<Self> {
        let mut pins = HashSet::new();
        for (id, pin) in section(state, "pins")
            .map_err(invalid_data)?
            .into_iter()
            .flatten()
        {
            let until = pin
                .get("until")
                .and_then(Value::as_str)
                .and_then(parse_expiry)
                .ok_or_else(|| invalid_data("generation state has an invalid time in a pin"))?;
            if until > now {
                pins.insert(id.as_str());
            }
        }
        let first_held_sequence = active_hold(state, now)
            .map(|hold| {
                hold.get("first_seq")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("generation hold has no first_seq"))
            })
            .transpose()?;
        Ok(Self {
            pins,
            first_held_sequence,
            daemon_digest: installed_digest(bin_dir, "gdaemon")?,
        })
    }

    fn kept_ids<'g>(&self, generations: &'g [Generation]) -> HashSet<&'g str> {
        let mut kept = HashSet::new();
        let mut counts = HashMap::<&str, usize>::new();
        for entry in generations.iter().rev() {
            for name in entry.members.keys() {
                let count = counts.entry(name).or_default();
                if *count < KEEP {
                    *count += 1;
                    kept.insert(entry.id.as_str());
                }
            }
            let protected = self.pins.contains(entry.id.as_str())
                || self
                    .first_held_sequence
                    .is_some_and(|first| entry.seq >= first)
                || self
                    .daemon_digest
                    .as_deref()
                    .zip(entry.digest("gdaemon"))
                    .is_some_and(|(installed, recorded)| {
                        constant_time_eq(installed.as_bytes(), recorded.as_bytes())
                    });
            if protected {
                kept.insert(entry.id.as_str());
            }
        }
        kept
    }
}

fn prune(store: &Path, generations: &[Generation], kept: &HashSet<&str>) -> io::Result<()> {
    for entry in generations {
        if !kept.contains(entry.id.as_str()) {
            remove_tree(&store.join(&entry.id));
        }
    }
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b".") && entry.file_type()?.is_dir() {
            remove_tree(&entry.path());
        }
    }
    Ok(())
}

fn remove_tree(path: &Path) {
    let result = is_directory(path).and_then(|exists| {
        if exists {
            fs::remove_dir_all(path)
        } else {
            Ok(())
        }
    });
    if let Err(error) = result {
        tracing::warn!(error_kind = ?error.kind(), "could not remove generation directory");
    }
}

fn is_directory(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => Ok(true),
        Ok(_) => Err(invalid_data("generation carrier is not a real directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && is_directory(path)? => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_lock(bin_dir: &Path, filename: &str) -> io::Result<File> {
    let directory = bin_dir.join(".locks");
    create_directory(&directory)?;
    #[cfg(unix)]
    let lock = {
        use rustix::fs::{Mode, OFlags, open, openat};
        let directory = open(
            &directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        File::from(openat(
            &directory,
            filename,
            flags,
            Mode::from_raw_mode(0o644),
        )?)
    };
    #[cfg(not(unix))]
    let lock = {
        let mut options = OpenOptions::new();
        no_follow(options.read(true).write(true).create(true).truncate(false));
        options.open(directory.join(filename))?
    };
    let metadata = lock.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(invalid_data("generation lock is not a regular file"));
    }
    Ok(lock)
}

pub(super) fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = options;
}

pub(super) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?
            .sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    let status = rustix::fs::statvfs(path)?;
    Ok(status.f_bavail.saturating_mul(status.f_frsize))
}

#[cfg(windows)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut path: Vec<_> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    path.push(0);
    let mut free = 0;
    // SAFETY: the path is NUL-terminated and free is writable; omitted outputs may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(free)
    }
}

#[cfg(not(any(unix, windows)))]
fn free_bytes(_: &Path) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}
