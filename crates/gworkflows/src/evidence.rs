//! Transcript evidence: background notices, shell outcomes, snapshots and tool errors.
//!
//! Every transcript byte arrives through [`TranscriptEvidenceReads`], which opens the
//! authorized transcript of one session by identity. No caller hands this module a path.

use std::fmt::Write as _;
use std::io::{Read, Seek};

pub mod command_equivalence;
pub mod latest_turn;
pub mod launchers;
pub mod notice;
pub mod outcomes;
pub mod output_retention;
pub mod policy;
pub mod receipt;
pub mod snapshot_cache;
pub mod snapshots;
pub mod tool_errors;

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to String is infallible");
    }
    encoded
}

/// The transcript one rule evaluation may read: its session and that session's transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptScope {
    pub session: String,
    pub transcript: String,
    pub provider: String,
}

/// A newest-first scan of the scoped transcript for rows holding `needle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReverseRequest<'a> {
    pub scope: &'a TranscriptScope,
    pub needle: &'a str,
    pub chunk_bytes: usize,
}

/// A suffix read that first re-checks the retained tail on the same handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuffixRequest<'a> {
    pub scope: &'a TranscriptScope,
    pub tail_start: u64,
    pub tail_len: u64,
    pub suffix_start: u64,
}

/// The transcript could not be opened or read; evidence treats it as absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceReadUnavailable;

/// A readable, seekable transcript handle.
pub trait TranscriptHandle: Read + Seek {}
impl<T: Read + Seek> TranscriptHandle for T {}

/// Opens the scoped session's transcript. Implementations resolve the transcript from the
/// session's own row and its authorized roots, never from a path in event data.
pub trait TranscriptEvidenceReads {
    fn open_reverse(
        &mut self,
        request: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable>;

    fn open_suffix(
        &mut self,
        request: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable>;
}

/// The production reader: one session's transcript, resolved by SES-3A from that session's
/// own row on this machine and confined to the authorized transcript roots.
pub struct SessionTranscript {
    scope: TranscriptScope,
    reference: gobby_sessions::transcripts::raw_read::TranscriptReference,
}

impl SessionTranscript {
    /// Binds `reference`, built with `TranscriptReference::from_session_row` for the row of
    /// `scope.session`, to that scope. Requests for any other scope are refused.
    pub fn new(
        scope: TranscriptScope,
        reference: gobby_sessions::transcripts::raw_read::TranscriptReference,
    ) -> Self {
        Self { scope, reference }
    }

    fn open(
        &self,
        scope: &TranscriptScope,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        if *scope != self.scope {
            return Err(EvidenceReadUnavailable);
        }
        match self.reference.open_primary() {
            Ok(file) => Ok(Box::new(file)),
            Err(_) => Err(EvidenceReadUnavailable),
        }
    }
}

impl TranscriptEvidenceReads for SessionTranscript {
    fn open_reverse(
        &mut self,
        request: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        self.open(request.scope)
    }

    fn open_suffix(
        &mut self,
        request: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        self.open(request.scope)
    }
}

/// Why evidence was refused rather than answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceRefusal {
    /// The request named a session outside the evaluation's scope.
    ScopeDenied,
    /// Recovery is pending; nothing after the stop boundary may earn credit.
    PendingRecovery { boundary: u64 },
}
