use std::io::{self, Read, Seek, SeekFrom};

use super::index::TranscriptIndex;
use super::parser::CliFormat;
use super::raw_read::TranscriptFile;

pub(super) fn can_resume(
    file: TranscriptFile<'_>,
    format: CliFormat,
    index: &TranscriptIndex,
) -> io::Result<bool> {
    Ok(index.seek_mode == "byte" && format != CliFormat::Droid && ends_line(file, index.size)?)
}

/// Whether the first `size` bytes of `file` end with a whole line.
pub(super) fn ends_line(file: TranscriptFile<'_>, size: u64) -> io::Result<bool> {
    if size == 0 {
        return Ok(true);
    }
    let mut file = file.open()?;
    file.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}
