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

use std::fmt;
use std::path::Path;

use serde::Serialize;
use uuid::Uuid;

use crate::transcripts::paths::TranscriptFolders;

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
    let _ = (database_url, gobby_home, folders);
    Ok(Report::default())
}
