//! Incremental resumption of transcript evidence from a durable checkpoint.
//!
//! Ports src/gobby/tasks/transcript_evidence_snapshots.py:133-146 (`_snapshot_offsets_valid`)
//! and :174-228 (`read_transcript_suffix`). The tail check and the suffix read share one
//! handle, so a rename-over between them cannot pass the check with one file and serve the
//! suffix of another. The byte work is the shared reader's
//! (`gobby_sessions::transcripts::raw_read::read_transcript_suffix`).

use gobby_sessions::transcripts::raw_read::{
    EvidenceSnapshot, TAIL_CHECK_BYTES, TranscriptRead, read_transcript_suffix,
};

use super::{EvidenceReadUnavailable, SuffixRequest, TranscriptEvidenceReads, TranscriptScope};

/// Resume the scoped transcript after `snapshot`'s watermark.
///
/// `Ok(None)` means a full parse is due: the offsets are invalid (a negative value, a tail
/// longer than 64 KiB or than the watermark, checked before any read), the transcript cannot
/// be opened or read, it is shorter than the watermark, or the bytes ending at the watermark
/// no longer hash to the checkpoint. `Err` is the strict UTF-8 decode failure of the suffix,
/// which Python lets propagate as transcript evidence being unavailable rather than turning it
/// into a full parse.
///
/// The handle answers absolute seeks: the shared reader seeks to its end, then to
/// `tail_start`, and reads the tail and the suffix from there.
pub fn resume_from_checkpoint(
    reads: &mut dyn TranscriptEvidenceReads,
    scope: &TranscriptScope,
    snapshot: &EvidenceSnapshot,
) -> Result<Option<TranscriptRead>, EvidenceReadUnavailable> {
    let (Ok(watermark), Ok(tail_len)) = (
        u64::try_from(snapshot.watermark),
        u64::try_from(snapshot.tail_len),
    ) else {
        return Ok(None);
    };
    if tail_len > watermark || tail_len > TAIL_CHECK_BYTES as u64 {
        return Ok(None);
    }
    let request = SuffixRequest {
        scope,
        tail_start: watermark - tail_len,
        tail_len,
        suffix_start: watermark,
    };
    let Ok(handle) = reads.open_suffix(&request) else {
        return Ok(None);
    };
    read_transcript_suffix(handle, snapshot).map_err(|_| EvidenceReadUnavailable)
}
