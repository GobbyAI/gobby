use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GzipBlock {
    pub compressed_start: u64,
    pub compressed_end: u64,
    pub uncompressed_start: u64,
    pub uncompressed_end: u64,
    pub raw_line_start: usize,
    pub raw_line_end: usize,
}

#[derive(Clone, Debug)]
pub struct GzipBlockIndex {
    pub source_path: PathBuf,
    pub mtime_ns: u64,
    pub size: u64,
    pub block_size: usize,
    pub uncompressed_size: u64,
    pub raw_line_count: usize,
    pub blocks: Vec<GzipBlock>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PositionedLine {
    pub byte_offset: u64,
    pub raw_line_no: usize,
    pub text: String,
}

pub fn write_blocked_gzip(
    _source: &mut impl BufRead,
    _destination: &Path,
    _block_size: usize,
) -> io::Result<GzipBlockIndex> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn ensure_gzip_block_index(_path: &Path, _block_size: usize) -> io::Result<GzipBlockIndex> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn load_gzip_block_index(_path: &Path) -> io::Result<Option<GzipBlockIndex>> {
    Ok(None)
}

pub fn read_gzip_block_lines(
    _path: &Path,
    _index: &GzipBlockIndex,
    _start_byte: u64,
    _start_line_no: usize,
    _limit: usize,
) -> io::Result<Vec<PositionedLine>> {
    Ok(Vec::new())
}
