//! A read-only check of the stored transcript paths that the Rust readers would refuse.
//!
//! Every reader opens a session's stored `transcript_path` only through its source's own
//! folder ([`TranscriptFolders::confine`], then the held open). A path stored before a folder
//! setting changed, one under another provider's folder, one whose project folder now leads
//! out through a link, a linked or hard-linked file: Python reads each of these by path, and
//! the Rust readers treat each as no transcript. Run before the hooks switch, this check names
//! the rows of this hub that would hit that, so the switch can wait on an empty answer.
//!
//! It writes nothing: the connection is read only, each file is opened and closed unread,
//! and the report names no path, folder, database address or credential.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::path::Path;

use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres::connect_readonly;
use serde::Serialize;
use uuid::Uuid;

use crate::register::LIVE_STATUSES;
use crate::transcript_service::MISSING_TRANSCRIPT_PATH;
use crate::transcripts::paths::TranscriptFolders;
use crate::transcripts::raw_read::{TranscriptReferenceError, resolve_root};

/// This hub's rows that are not expired or deleted and store a transcript path. The only
/// statement the check runs.
const CHECKED_ROWS: &str = "SELECT id, source, status, transcript_path FROM sessions \
     WHERE machine_id = $1 \
     AND status IS DISTINCT FROM 'expired' AND status IS DISTINCT FROM 'deleted' \
     AND transcript_path IS NOT NULL AND transcript_path <> '' AND transcript_path <> $2 \
     ORDER BY id";

/// What opening one row's stored path through its source's folder gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Confined and opened.
    Ok,
    /// The name resolves inside the folder, but no file is there.
    Missing,
    /// The path resolves outside its source's usable folder.
    OutsideRoot,
    /// The source has no usable folder: unknown, missing, or itself a link.
    NoRoot,
    /// Confined, but the held open refuses the file itself: a link, more than one hard link,
    /// or not a regular file.
    RefusedFile,
    /// A system error while confining or opening, such as a permission refusal.
    Unreadable,
}

impl Outcome {
    /// Whether a Rust reader would treat the row as having no transcript where Python reads one.
    pub fn is_stale(self) -> bool {
        !matches!(self, Self::Ok | Self::Missing)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::OutsideRoot => "outside_root",
            Self::NoRoot => "no_root",
            Self::RefusedFile => "refused_file",
            Self::Unreadable => "unreadable",
        }
    }
}

/// One stale row. The fields are fixed: no path, external id, project or error text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StaleRow {
    pub session_id: Uuid,
    pub source: String,
    pub status: String,
    pub outcome: Outcome,
}

/// How many checked rows of one source had one outcome, split by live status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Count {
    pub source: String,
    pub outcome: Outcome,
    /// Rows in one of Python's `LIVE_SESSION_STATUSES`.
    pub live: u64,
    /// Every other checked row: not live, and not expired or deleted.
    pub other: u64,
}

/// The check's answer: counts for every checked row, and each stale row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub counts: Vec<Count>,
    pub stale: Vec<StaleRow>,
}

impl Report {
    /// 0 when no checked row is stale, 1 when any is, live or other.
    pub fn exit_code(&self) -> i32 {
        i32::from(!self.stale.is_empty())
    }

    /// The report as text: one line per source and outcome, then one per stale row.
    pub fn render_text(&self) -> String {
        let counts = self.counts.iter().map(|count| {
            format!(
                "{} {}: live {}, other {}\n",
                count.source,
                count.outcome.as_str(),
                count.live,
                count.other
            )
        });
        let stale = self.stale.iter().map(|row| {
            format!(
                "stale {} {} {} {}\n",
                row.session_id,
                row.source,
                row.status,
                row.outcome.as_str()
            )
        });
        counts.chain(stale).collect()
    }
}

/// Why the check could not run. Each prints a fixed class and never its cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    /// The hub's machine id is missing, empty, nil or not a UUID.
    NoHubId,
    /// The active configuration could not be read.
    ConfigUnreadable,
    /// The hub database could not be reached or read.
    DatabaseUnreachable,
}

impl CheckError {
    /// The check did not run.
    pub fn exit_code(self) -> i32 {
        2
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoHubId => "no hub id",
            Self::ConfigUnreadable => "config unreadable",
            Self::DatabaseUnreachable => "database unreachable",
        })
    }
}

impl std::error::Error for CheckError {}

/// Checks every row of this hub that is not expired or deleted and stores a transcript path.
///
/// `gobby_home` holds the hub's `machine_id`; `folders` are the transcript folders of the
/// active configuration. The database is read through a read-only connection.
pub fn check(
    database_url: &str,
    gobby_home: &Path,
    folders: &TranscriptFolders,
) -> Result<Report, CheckError> {
    let hub = hub_id(gobby_home)?;
    let mut client = connect_readonly(database_url).map_err(|_| CheckError::DatabaseUnreachable)?;
    let rows = client
        .query(CHECKED_ROWS, &[&hub, &MISSING_TRANSCRIPT_PATH])
        .map_err(|_| CheckError::DatabaseUnreachable)?;
    let mut roots: HashMap<String, Option<Outcome>> = HashMap::new();
    let mut counts: BTreeMap<(String, Outcome), (u64, u64)> = BTreeMap::new();
    let mut stale = Vec::new();
    for row in &rows {
        let unreadable = |_| CheckError::DatabaseUnreachable;
        let session_id: Uuid = row.try_get(0).map_err(unreadable)?;
        let source: String = row.try_get(1).map_err(unreadable)?;
        let status: Option<String> = row.try_get(2).map_err(unreadable)?;
        let path: String = row.try_get(3).map_err(unreadable)?;
        let status = status.unwrap_or_default();
        let refused_root = *roots
            .entry(source.clone())
            .or_insert_with(|| root_refusal(folders, &source));
        let outcome = refused_root.unwrap_or_else(|| opened(folders, &source, Path::new(&path)));
        let tally = counts.entry((source.clone(), outcome)).or_default();
        if LIVE_STATUSES.contains(&status.as_str()) {
            tally.0 += 1;
        } else {
            tally.1 += 1;
        }
        if outcome.is_stale() {
            stale.push(StaleRow {
                session_id,
                source,
                status,
                outcome,
            });
        }
    }
    let counts = counts
        .into_iter()
        .map(|((source, outcome), (live, other))| Count {
            source,
            outcome,
            live,
            other,
        })
        .collect();
    Ok(Report { counts, stale })
}

/// The hub's machine id from `gobby_home`: present, a UUID, and not nil.
fn hub_id(gobby_home: &Path) -> Result<Uuid, CheckError> {
    read_machine_id_from_home(gobby_home)
        .ok()
        .and_then(|id| Uuid::parse_str(&id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(CheckError::NoHubId)
}

/// Why no row of `source` can open, or `None` when its configured folder is usable. Only the
/// configured folder is examined here; a stored path is touched only through confine.
fn root_refusal(folders: &TranscriptFolders, source: &str) -> Option<Outcome> {
    let Some(root) = folders.of(source) else {
        return Some(Outcome::NoRoot);
    };
    match resolve_root(root) {
        Ok(Some(_)) => None,
        Ok(None) => Some(Outcome::NoRoot),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Outcome::NoRoot),
        Err(_) => Some(Outcome::Unreadable),
    }
}

/// Confines `path` to `source`'s usable folder and opens it through the held folder, reading
/// nothing; the file is closed at once.
fn opened(folders: &TranscriptFolders, source: &str, path: &Path) -> Outcome {
    let confined = match folders.confine(source, path) {
        Ok(confined) => confined,
        Err(TranscriptReferenceError::OutsideRoots) => return Outcome::OutsideRoot,
        Err(TranscriptReferenceError::Missing) => return Outcome::Missing,
        Err(_) => return Outcome::Unreadable,
    };
    match confined.open() {
        Ok(_file) => Outcome::Ok,
        Err(TranscriptReferenceError::Missing) => Outcome::Missing,
        // The held open refuses a link, a hard-linked file and anything not regular as
        // invalid input; a system error keeps its own kind.
        Err(TranscriptReferenceError::Unreadable(error))
            if error.kind() == io::ErrorKind::InvalidInput =>
        {
            Outcome::RefusedFile
        }
        Err(_) => Outcome::Unreadable,
    }
}
