//! The local transcript service the Sessions routes and tools share, and the row-backed
//! rendered reader.
//!
//! Every surface resolves the session row first and checks that this machine owns it before
//! it touches a path. The machine is the daemon home's `machine_id` file: a missing,
//! unreadable or nil identity owns nothing. Blocking file work runs on the blocking pool under
//! one of the host's permits, taken for one step and released when that step ends, so no
//! permit is held while a response waits on its client.

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use crate::family::SESSIONS;
use crate::model::SessionRow;
use crate::refs::python_uuid;
use crate::transcript_restore::{RestoreError, RestoreOutcome, StdPublishOps, Target};
use crate::transcript_store::literal_row;
use crate::transcripts::index::{build_index, build_index_with_clock};
use crate::transcripts::paths::{
    DiscoveryContext, DiscoveryOptions, TranscriptFolders, find_transcript_on_disk,
};
use crate::transcripts::raw_read::{
    ConfinedPrimary, TranscriptFile, TranscriptReference, TranscriptReferenceError,
    TranscriptRoots, archive_file_name, archive_lines, open_regular_io, regular_file_metadata,
};
use crate::transcripts::reader::{TranscriptCounts, cli_format, index_activity, live_counts};
use crate::transcripts::render::RenderedMessage;
use crate::transcripts::source::resolve_effective_source;
use crate::transcripts::window::{WindowOrder, WindowRequest, render_indexed_window};

/// Blocking steps the transcript surfaces may run at once, across both transports.
const BLOCKING_PERMITS: usize = 4;
/// Python's `RENDERED_LIMIT_MAX`.
pub(crate) const RENDERED_LIMIT_MAX: i64 = 200;
const ARCHIVE_DIR_KEY: &str = "session_lifecycle.transcript_archive_dir";
/// Python's `MISSING_TRANSCRIPT_PATH`, the recorded path of a session with no transcript.
pub(crate) const MISSING_TRANSCRIPT_PATH: &str = "missing_transcript";
const SOURCE_SAMPLE_LINES: usize = 64;
/// Python's `find_transcript_on_disk` default window.
const RECOVERY_MAX_AGE_DAYS: u32 = 90;

/// The transcripts this hub may open: the folders each source keeps them in, for rows of the
/// machine `hub`.
#[derive(Clone, Debug)]
pub struct HubTranscripts {
    pub hub: Uuid,
    pub folders: TranscriptFolders,
}

/// Reads the hub's transcripts as configured now.
pub type HubTranscriptsSource = Arc<dyn Fn() -> Option<HubTranscripts> + Send + Sync>;

impl HubTranscripts {
    /// The bound Sessions family's, `None` until the daemon inserts its transcript host.
    pub fn bound() -> Option<Self> {
        let services = SESSIONS.services()?;
        services
            .transcripts()?
            .hub_transcripts(Some(&services.config_epoch()))
    }

    /// Opens `path`, a transcript of `source` stored by a row of `machine`. Another machine's
    /// row is refused before any file call; otherwise the path must open inside that source's
    /// own folder.
    pub fn open(
        &self,
        machine: Uuid,
        source: &str,
        path: &Path,
    ) -> Result<fs::File, TranscriptReferenceError> {
        if machine != self.hub {
            return Err(TranscriptReferenceError::ForeignMachine);
        }
        self.folders.open(source, path)
    }
}

/// The one transcript service the HTTP routes and the MCP tools share: the serve pool, the
/// daemon home, whose `machine_id` file is the verified local identity, the user's home,
/// which holds the transcript folders no setting names, and the permits every blocking step
/// takes.
#[derive(Clone)]
pub struct TranscriptHost {
    pool: Arc<Pool>,
    home: PathBuf,
    user_home: Option<PathBuf>,
    permits: Arc<Semaphore>,
    config: Arc<OnceLock<watch::Receiver<ConfigEpoch>>>,
}

impl TranscriptHost {
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        Self {
            pool,
            home,
            user_home: std::env::home_dir(),
            permits: Arc::new(Semaphore::new(BLOCKING_PERMITS)),
            config: Arc::new(OnceLock::new()),
        }
    }

    /// Share the live serve configuration with registry callers even when HTTP is proxied.
    pub fn bind_config(&self, config: watch::Receiver<ConfigEpoch>) {
        let _ = self.config.set(config);
    }

    pub(crate) fn config_epoch(&self) -> Option<ConfigEpoch> {
        self.config.get().map(|config| config.borrow().clone())
    }

    /// This host with `user_home` in place of the process's own.
    pub fn with_user_home(mut self, user_home: PathBuf) -> Self {
        self.user_home = Some(user_home);
        self
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    pub fn permits(&self) -> &Arc<Semaphore> {
        &self.permits
    }

    pub fn archive_root(&self, config: Option<&ConfigEpoch>) -> PathBuf {
        archive_root(&self.home, config)
    }

    fn folders(&self, config: Option<&ConfigEpoch>) -> Option<TranscriptFolders> {
        self.user_home
            .as_deref()
            .map(|home| TranscriptFolders::new(home, config))
    }

    /// This hub's machine and folders, `None` without a verified identity or a user home.
    pub fn hub_transcripts(&self, config: Option<&ConfigEpoch>) -> Option<HubTranscripts> {
        Some(HubTranscripts {
            hub: self.machine()?,
            folders: self.folders(config)?,
        })
    }

    /// The verified local machine; a missing, unreadable or nil identity is none.
    pub(crate) fn machine(&self) -> Option<Uuid> {
        read_machine_id_from_home(&self.home)
            .ok()
            .and_then(|machine| python_uuid(machine.trim()))
            .filter(|machine| !machine.is_nil())
    }

    /// The folders a live transcript may be read from.
    pub(crate) fn transcript_roots(&self, config: Option<&ConfigEpoch>) -> Vec<PathBuf> {
        self.folders(config)
            .map_or_else(Vec::new, |folders| folders.roots())
    }

    /// Run one blocking step under a permit.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        step: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        blocking_step(&self.permits, step).await
    }

    /// `row` with the archive root, when this machine owns it. Nothing on disk is touched.
    pub(crate) fn owned(
        &self,
        row: SessionRow,
        config: Option<&ConfigEpoch>,
    ) -> Result<Owned, NotOwned> {
        match self.machine() {
            Some(machine) if machine == row.machine_id => Ok(Owned {
                archive_root: archive_root(&self.home, config),
                folders: self.folders(config),
                row,
            }),
            _ => Err(NotOwned),
        }
    }
}

/// Run `step` on the blocking pool under one of `permits`. The permit moves into the step,
/// so a caller that stops waiting still frees it once the step ends.
pub(crate) async fn blocking_step<T: Send + 'static>(
    permits: &Arc<Semaphore>,
    step: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let permit = Arc::clone(permits)
        .acquire_owned()
        .await
        .map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        step()
    })
    .await
    .map_err(io::Error::other)
}

/// The session belongs to another machine, or this machine's identity is unknown.
#[derive(Debug)]
pub(crate) struct NotOwned;

/// A session row this machine owns, and the folders its surfaces use. Without a user home
/// there are no transcript folders to search.
pub(crate) struct Owned {
    pub(crate) row: SessionRow,
    pub(crate) archive_root: PathBuf,
    folders: Option<TranscriptFolders>,
}

impl Owned {
    /// The session's own archive file. An identifier that would leave the root has none.
    pub(crate) fn archive_file(&self) -> Option<PathBuf> {
        archive_file_name(&self.row.external_id).map(|name| self.archive_root.join(name))
    }

    /// Prepare the archive root for restore after ownership is proven.
    fn create_root(&self) -> io::Result<()> {
        fs::create_dir_all(&self.archive_root)
    }

    /// The transcript folders. Without a user home there are none, so nothing is inside them.
    fn roots(&self) -> Vec<PathBuf> {
        self.folders
            .as_ref()
            .map_or_else(Vec::new, TranscriptFolders::roots)
    }

    /// Holds the folder of the transcript `path` when it resolves inside a transcript folder.
    pub(crate) fn confine(&self, path: &Path) -> Result<ConfinedPrimary, TranscriptReferenceError> {
        ConfinedPrimary::new(path.to_path_buf(), &self.roots())
    }

    /// Restore the archive to the recorded path `destination`, which must lie inside a
    /// transcript folder.
    pub(crate) async fn restore_recorded(
        self,
        host: &TranscriptHost,
        destination: PathBuf,
    ) -> Result<RestoreOutcome, RestoreError> {
        let roots = self.roots();
        self.restore(host, destination, Some(roots), true).await
    }

    /// As [`Self::restore_recorded`], for an archive a batch listed: the archive root is never
    /// created, so a root removed after the listing stays removed and its archive is missing.
    pub(crate) async fn restore_listed(
        self,
        host: &TranscriptHost,
        destination: PathBuf,
    ) -> Result<RestoreOutcome, RestoreError> {
        let roots = self.roots();
        self.restore(host, destination, Some(roots), false).await
    }

    /// Restore the archive to `destination`, a path an operator chose.
    pub(crate) async fn restore_chosen(
        self,
        host: &TranscriptHost,
        destination: PathBuf,
    ) -> Result<RestoreOutcome, RestoreError> {
        self.restore(host, destination, None, true).await
    }

    /// The destination is refused before anything is created.
    async fn restore(
        self,
        host: &TranscriptHost,
        destination: PathBuf,
        roots: Option<Vec<PathBuf>>,
        create_root: bool,
    ) -> Result<RestoreOutcome, RestoreError> {
        let archive = self.archive_file();
        host.blocking(move || {
            let target = Target::locate(&destination, roots.as_deref())?;
            if create_root {
                self.create_root().map_err(RestoreError::Io)?;
            }
            let archive = archive.ok_or(RestoreError::ArchiveMissing)?;
            target.restore(&archive, &StdPublishOps)
        })
        .await
        .map_err(RestoreError::Io)?
    }
}

/// The configured archive directory, or `<home>/session_transcripts` when it is unset.
pub(crate) fn archive_root(home: &Path, config: Option<&ConfigEpoch>) -> PathBuf {
    configured_archive_dir(config).unwrap_or_else(|| home.join("session_transcripts"))
}

/// The archive directory `config` sets, if it sets one.
pub fn configured_archive_dir(config: Option<&ConfigEpoch>) -> Option<PathBuf> {
    configured_folder(config, ARCHIVE_DIR_KEY)
}

/// The folder the setting `key` names. A null or empty value names none.
pub(crate) fn configured_folder(config: Option<&ConfigEpoch>, key: &str) -> Option<PathBuf> {
    config?
        .active_values
        .get(key)?
        .as_str()
        .filter(|directory| !directory.is_empty())
        .map(expand_user)
}

pub(crate) fn expand_user(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(user)) if rest.is_empty() || rest.starts_with('/') => {
            user.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

/// The rich status failed; the route answers its generic 500.
#[derive(Debug)]
pub(crate) struct StatusFailed;

/// Python's rich transcript status for the session the path names.
pub(crate) async fn rich_status(
    host: &TranscriptHost,
    config: Option<&ConfigEpoch>,
    reference: &str,
) -> Result<Value, StatusFailed> {
    let id = python_uuid(reference).ok_or(StatusFailed)?;
    let Some(row) = literal_row(host.pool(), id)
        .await
        .map_err(|_| StatusFailed)?
    else {
        return Ok(missing_status(reference));
    };
    let owned = host.owned(row, config).map_err(|_| StatusFailed)?;
    let session_id = reference.to_owned();
    host.blocking(move || inspect(&owned, &session_id))
        .await
        .map_err(|_| StatusFailed)
}

fn missing_status(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "live_exists": false,
        "archive_exists": false,
        "availability": "missing",
        "content_state": "missing",
        "session_source": null,
        "detected_source": null,
        "source_mismatch": false,
        "raw_record_count": 0,
        "parsed_message_count": 0,
    })
}

fn inspect(owned: &Owned, session_id: &str) -> Value {
    let live = live_transcript(owned);
    let archive = owned
        .archive_file()
        .filter(|path| regular_file_metadata(path).is_some());
    let source = owned.row.source.as_str();
    let counts = match (&live, &archive) {
        (Some(live), _) => live_counts(live.file(), Some(source), session_id),
        (None, Some(path)) => archive_counts(path, source, session_id),
        (None, None) => TranscriptCounts::default(),
    };
    final_status(
        session_id,
        source,
        live.is_some(),
        archive.is_some(),
        counts,
    )
}

/// The recorded live transcript, else one re-derived on disk. A re-derived path counts only
/// when it resolves to a regular file, and it is not persisted: Compare mode runs this read
/// too and must not write. Either counts only inside the transcript folders.
fn live_transcript(owned: &Owned) -> Option<ConfinedPrimary> {
    let row = &owned.row;
    let live = |path: &Path| owned.confine(path).ok().filter(ConfinedPrimary::is_live);
    let recorded = row
        .transcript_path
        .as_deref()
        .filter(|path| !path.is_empty() && *path != MISSING_TRANSCRIPT_PATH)
        .and_then(|path| live(Path::new(path)));
    if recorded.is_some() {
        return recorded;
    }
    let source = Some(row.source.as_str())
        .filter(|source| !source.is_empty())
        .unwrap_or("claude");
    let options = DiscoveryOptions {
        context: DiscoveryContext::Recovery,
        cwd: None,
        max_age_days: RECOVERY_MAX_AGE_DAYS,
    };
    let folders = owned.folders.as_ref()?;
    let derived = find_transcript_on_disk(folders, source, &row.external_id, options)
        .ok()
        .flatten()?;
    live(&derived)
}

fn archive_counts(path: &Path, stored_source: &str, session_id: &str) -> TranscriptCounts {
    let read = || -> io::Result<TranscriptCounts> {
        let invalid = |_| io::Error::from(io::ErrorKind::InvalidData);
        let sample = archive_lines(open_regular_io(path)?)
            .take(SOURCE_SAMPLE_LINES)
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        let lines: Vec<_> = sample.iter().map(String::as_str).collect();
        let source = resolve_effective_source(Some(stored_source), None, &lines)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let index = build_index(path, cli_format(&source.effective), session_id)?;
        Ok(TranscriptCounts {
            raw_record_count: index.raw_record_count,
            parsed_message_count: index.parsed_message_count,
            detected_source: source.detected,
            unparseable: false,
        })
    };
    read().unwrap_or(TranscriptCounts {
        unparseable: true,
        ..TranscriptCounts::default()
    })
}

fn final_status(
    session_id: &str,
    session_source: &str,
    live_exists: bool,
    archive_exists: bool,
    counts: TranscriptCounts,
) -> Value {
    let availability = match (live_exists, archive_exists) {
        (true, _) => "live",
        (false, true) => "archive_only",
        (false, false) => "missing",
    };
    let content_state = if availability == "missing" {
        "missing"
    } else if counts.unparseable {
        "unparseable"
    } else if counts.parsed_message_count > 0 {
        "messages"
    } else if counts.raw_record_count > 0 && counts.detected_source.is_none() {
        "unparseable"
    } else {
        "empty"
    };
    let source_mismatch = counts
        .detected_source
        .as_deref()
        .is_some_and(|detected| !session_source.is_empty() && detected != session_source);
    json!({
        "session_id": session_id,
        "live_exists": live_exists,
        "archive_exists": archive_exists,
        "availability": availability,
        "content_state": content_state,
        "session_source": session_source,
        "detected_source": counts.detected_source,
        "source_mismatch": source_mismatch,
        "raw_record_count": counts.raw_record_count,
        "parsed_message_count": counts.parsed_message_count,
    })
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TranscriptReaderError {
    #[error("transcript could not be read")]
    Unavailable,
    #[error("session belongs to another machine")]
    ForeignMachine,
    #[error("session not found")]
    SessionNotFound,
}

/// Python's `get_activity_counts`: the session's tool calls, then its turns, from the live
/// transcript, else the archive. `None` when there is no session or no transcript to count.
pub async fn activity_counts(
    host: &TranscriptHost,
    config: Option<&ConfigEpoch>,
    session_id: Uuid,
) -> Result<Option<[i64; 2]>, TranscriptReaderError> {
    let Some(row) = literal_row(host.pool(), session_id)
        .await
        .map_err(|_| TranscriptReaderError::Unavailable)?
    else {
        return Ok(None);
    };
    let owned = host
        .owned(row, config)
        .map_err(|NotOwned| TranscriptReaderError::ForeignMachine)?;
    host.blocking(move || count_activity(&owned))
        .await
        .and_then(|counts| counts)
        .map_err(|_| TranscriptReaderError::Unavailable)
}

fn count_activity(owned: &Owned) -> io::Result<Option<[i64; 2]>> {
    let count = |file: TranscriptFile<'_>| -> io::Result<Option<[i64; 2]>> {
        let format = cli_format(&effective_source(file, &owned.row.source)?);
        let session = owned.row.id.to_string();
        let index = build_index_with_clock(file, format, &session, chrono::Utc::now)?;
        let counts = index_activity(&index);
        Ok(Some(
            [counts.tool_call_count, counts.turn_count]
                .map(|count| i64::try_from(count).unwrap_or(i64::MAX)),
        ))
    };
    if let Some(live) = live_transcript(owned) {
        return count(live.file());
    }
    let archive = owned
        .archive_file()
        .filter(|path| regular_file_metadata(path).is_some());
    let Some(archive) = archive else {
        return Ok(None);
    };
    match count(TranscriptFile::from(archive.as_path())) {
        // Python reads an archive it cannot decompress as no transcript.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(None)
        }
        counts => counts,
    }
}

/// Python's `get_rendered_messages`: a head window of at most 200 rendered groups from the
/// live transcript, else the archive. The index is built in memory, so the read leaves no
/// cache behind.
pub async fn get_rendered_messages(
    pool: &Pool,
    roots: &TranscriptRoots<'_>,
    local_machine_id: Uuid,
    session_id: Uuid,
    limit: Option<i64>,
    offset: i64,
) -> Result<Vec<RenderedMessage>, TranscriptReaderError> {
    let row = literal_row(pool, session_id)
        .await
        .map_err(|_| TranscriptReaderError::Unavailable)?
        .ok_or(TranscriptReaderError::SessionNotFound)?;
    let reference = match TranscriptReference::from_session_row(&row, local_machine_id, roots) {
        Ok(reference) => Some(reference),
        Err(TranscriptReferenceError::ForeignMachine) => {
            return Err(TranscriptReaderError::ForeignMachine);
        }
        Err(TranscriptReferenceError::NoTranscript | TranscriptReferenceError::Missing) => None,
        Err(TranscriptReferenceError::OutsideRoots | TranscriptReferenceError::Unreadable(_)) => {
            return Err(TranscriptReaderError::Unavailable);
        }
    };
    let archive = archive_file_name(&row.external_id).map(|name| roots.archive_dir.join(name));
    let limit = limit.map_or(RENDERED_LIMIT_MAX, |limit| {
        limit.clamp(0, RENDERED_LIMIT_MAX)
    });
    let request = WindowRequest {
        order: WindowOrder::Head,
        offset: usize::try_from(offset.max(0)).unwrap_or(usize::MAX),
        limit: usize::try_from(limit).unwrap_or(0),
        max_span: None,
    };
    let session = row.id.to_string();
    let source = row.source;
    tokio::task::spawn_blocking(move || {
        render_reference(reference, archive, &source, &session, request)
    })
    .await
    .map_err(|_| TranscriptReaderError::Unavailable)?
    .map_err(|_: io::Error| TranscriptReaderError::Unavailable)
}

/// Renders the referenced live transcript, else the archive; neither is an empty page.
fn render_reference(
    reference: Option<TranscriptReference>,
    archive: Option<PathBuf>,
    source: &str,
    session: &str,
    request: WindowRequest,
) -> io::Result<Vec<RenderedMessage>> {
    let live = match &reference {
        Some(reference) => reference.live()?,
        None => None,
    };
    let archive = archive.filter(|path| regular_file_metadata(path).is_some());
    let Some(file) = live.or_else(|| archive.as_deref().map(TranscriptFile::from)) else {
        return Ok(Vec::new());
    };
    let format = cli_format(&effective_source(file, source)?);
    let clock = chrono::Utc::now;
    let index = build_index_with_clock(file, format, session, clock)?;
    render_indexed_window(file, format, session, &index, request, clock).map(|window| window.groups)
}

pub(crate) fn effective_source<'a>(
    file: impl Into<TranscriptFile<'a>>,
    stored_source: &str,
) -> io::Result<String> {
    let file = file.into();
    let path = file.path;
    let opened = file.open()?;
    let sample = if path.extension().is_some_and(|extension| extension == "gz") {
        archive_lines(opened)
            .take(SOURCE_SAMPLE_LINES)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?
    } else {
        BufReader::new(opened)
            .lines()
            .take(SOURCE_SAMPLE_LINES)
            .collect::<io::Result<Vec<_>>>()?
    };
    let lines: Vec<_> = sample.iter().map(String::as_str).collect();
    resolve_effective_source(Some(stored_source), Some(path), &lines)
        .map(|source| source.effective)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
