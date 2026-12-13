use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use super::index::TranscriptIndex;
use super::parser::CliFormat;
use super::raw_read::open_regular_io;

pub(super) fn can_resume(
    path: &Path,
    format: CliFormat,
    index: &TranscriptIndex,
) -> io::Result<bool> {
    if index.seek_mode != "byte" || format == CliFormat::Droid {
        return Ok(false);
    }
    if index.size == 0 {
        return Ok(true);
    }
    let mut file = open_regular_io(path)?;
    file.seek(SeekFrom::Start(index.size - 1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}
