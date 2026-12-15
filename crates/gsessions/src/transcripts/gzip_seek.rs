use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use flate2::{Compression, GzBuilder, bufread::GzDecoder};
use gobby_core::durable_file::durable_replace;
use serde::{Deserialize, Serialize};

use super::paths::absolute_path;
use super::raw_read::{TranscriptFile, open_regular_io};

pub(crate) const DEFAULT_BLOCK_SIZE: usize = 8 * 1024 * 1024;
const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GzipBlock {
    pub compressed_start: u64,
    pub compressed_end: u64,
    pub uncompressed_start: u64,
    pub uncompressed_end: u64,
    pub raw_line_start: usize,
    pub raw_line_end: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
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
    source: &mut impl BufRead,
    destination: &Path,
    block_size: usize,
) -> io::Result<GzipBlockIndex> {
    stage_blocked_gzip(source, destination, block_size)?.publish()
}

pub fn ensure_gzip_block_index(path: &Path, block_size: usize) -> io::Result<GzipBlockIndex> {
    let path = absolute_path(path)?;
    let block_size = block_size.max(1);
    if let Some(index) =
        load_gzip_block_index(&path)?.filter(|index| index.block_size == block_size)
    {
        return Ok(index);
    }
    let source = open_regular_io(&path)?;
    let before = snapshot(&source.metadata()?)?;
    let mut reader = BufReader::new(GzipReader::new(BufReader::new(source)));
    write_and_publish(&mut reader, &path, block_size, Some(before))
}

pub fn load_gzip_block_index(path: &Path) -> io::Result<Option<GzipBlockIndex>> {
    let metadata = open_regular_io(path)?.metadata()?;
    load_gzip_block_index_for(path, &metadata)
}

pub(super) fn load_gzip_block_index_for<'a>(
    file: impl Into<TranscriptFile<'a>>,
    metadata: &Metadata,
) -> io::Result<Option<GzipBlockIndex>> {
    let transcript = file.into();
    let path = absolute_path(transcript.path)?;
    let (mtime_ns, size) = snapshot(metadata)?;
    let Ok(file) = transcript.open_beside(&sidecar_path(&path)) else {
        return Ok(None);
    };
    let Ok(payload) = serde_json::from_reader::<_, Sidecar>(BufReader::new(file)) else {
        return Ok(None);
    };
    let index = payload.index;
    Ok((payload.schema_version == SCHEMA_VERSION
        && index.source_path == path
        && index.mtime_ns == mtime_ns
        && index.size == size
        && valid_layout(&index))
    .then_some(index))
}

pub fn read_gzip_block_lines(
    path: &Path,
    index: &GzipBlockIndex,
    start_byte: u64,
    start_line_no: usize,
    limit: usize,
) -> io::Result<Vec<PositionedLine>> {
    let mut lines = Vec::new();
    if limit == 0 {
        return Ok(lines);
    }
    visit_gzip_lines(path, Some(index), start_byte, start_line_no, |line| {
        lines.push(line);
        lines.len() < limit
    })?;
    Ok(lines)
}

pub(super) fn visit_gzip_lines<'a>(
    file: impl Into<TranscriptFile<'a>>,
    index: Option<&GzipBlockIndex>,
    start_byte: u64,
    start_line_no: usize,
    mut visit: impl FnMut(PositionedLine) -> bool,
) -> io::Result<u64> {
    let (compressed_start, mut offset, mut number, size) = if let Some(index) = index {
        let size = index.uncompressed_size;
        if start_byte >= size || start_line_no >= index.raw_line_count {
            return Ok(size);
        }
        let Some(block) = index.blocks.get(
            index
                .blocks
                .partition_point(|block| block.uncompressed_start <= start_byte)
                .saturating_sub(1),
        ) else {
            return Ok(size);
        };
        (
            block.compressed_start,
            block.uncompressed_start,
            block.raw_line_start,
            Some(size),
        )
    } else {
        (0, 0, 0, None)
    };
    let mut source = file.into().open()?;
    if compressed_start != 0 {
        source.seek(SeekFrom::Start(compressed_start))?;
    }
    let mut reader = BufReader::new(GzipReader::new(BufReader::new(source)));
    let mut line = Vec::new();
    while size.is_none_or(|size| offset < size) {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)?;
        if count == 0 {
            return if size.is_some() {
                Err(io::ErrorKind::UnexpectedEof.into())
            } else {
                Ok(offset)
            };
        }
        if offset >= start_byte
            && number >= start_line_no
            && !visit(PositionedLine {
                byte_offset: offset,
                raw_line_no: number,
                text: String::from_utf8_lossy(&line).into_owned(),
            })
        {
            return Ok(offset + count as u64);
        }
        offset += count as u64;
        number += 1;
    }
    // Consume the decoder's stream end so a corrupt last member cannot report a full read.
    if !reader.fill_buf()?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gzip index logical size mismatch",
        ));
    }
    Ok(offset)
}

#[derive(Deserialize, Serialize)]
struct Sidecar {
    schema_version: u32,
    #[serde(flatten)]
    index: GzipBlockIndex,
}

fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".gobby-gzip-index.json");
    PathBuf::from(name)
}

fn snapshot(metadata: &Metadata) -> io::Result<(u64, u64)> {
    let time = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let nanos = u64::try_from(time.as_nanos()).map_err(io::Error::other)?;
    Ok((nanos, metadata.len()))
}

fn valid_layout(index: &GzipBlockIndex) -> bool {
    if index.block_size == 0 {
        return false;
    }
    if index.blocks.is_empty() {
        return index.raw_line_count == 0 && index.uncompressed_size == 0;
    }
    let mut endpoints = (0, 0, 0);
    for block in &index.blocks {
        if endpoints
            != (
                block.compressed_start,
                block.uncompressed_start,
                block.raw_line_start,
            )
            || block.compressed_end <= block.compressed_start
            || block.uncompressed_end <= block.uncompressed_start
            || block.raw_line_end <= block.raw_line_start
        {
            return false;
        }
        endpoints = (
            block.compressed_end,
            block.uncompressed_end,
            block.raw_line_end,
        );
    }
    endpoints == (index.size, index.uncompressed_size, index.raw_line_count)
}

fn write_and_publish(
    source: &mut impl BufRead,
    path: &Path,
    block_size: usize,
    replaced: Option<(u64, u64)>,
) -> io::Result<GzipBlockIndex> {
    let staged = stage_gzip(source, path, block_size)?;
    if let Some(before) = replaced
        && snapshot(&open_regular_io(path)?.metadata()?)? != before
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "gzip archive changed during reblocking",
        ));
    }
    staged.publish()
}

/// A blocked gzip archive written to a hidden file beside its destination and not yet
/// published. Dropped unpublished, it removes that file.
pub(crate) struct StagedGzip {
    temporary: TemporaryArchive,
    path: PathBuf,
    index: GzipBlockIndex,
}

/// Writes `source` as a blocked gzip archive for `destination` without publishing it.
pub(crate) fn stage_blocked_gzip(
    source: &mut impl BufRead,
    destination: &Path,
    block_size: usize,
) -> io::Result<StagedGzip> {
    stage_gzip(source, &absolute_path(destination)?, block_size.max(1))
}

fn stage_gzip(source: &mut impl BufRead, path: &Path, block_size: usize) -> io::Result<StagedGzip> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "gzip archive has no parent"))?;
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".gzip-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&temporary)?;
    let temporary = TemporaryArchive(temporary);
    // Keep the snapshot of the file we wrote, even if another writer replaces it.
    let index = write_members(source, file, path, block_size)?;
    Ok(StagedGzip {
        temporary,
        path: path.to_path_buf(),
        index,
    })
}

impl StagedGzip {
    /// Renames the staged archive into place and stores its block index beside it.
    pub(crate) fn publish(self) -> io::Result<GzipBlockIndex> {
        fs::rename(&self.temporary.0, &self.path)?;
        let payload = Sidecar {
            schema_version: SCHEMA_VERSION,
            index: self.index,
        };
        durable_replace(
            &sidecar_path(&self.path),
            &serde_json::to_vec(&payload)?,
            0o600,
        )?;
        Ok(payload.index)
    }
}

struct TemporaryArchive(PathBuf);

impl Drop for TemporaryArchive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_members(
    source: &mut impl BufRead,
    mut dest: File,
    path: &Path,
    block_size: usize,
) -> io::Result<GzipBlockIndex> {
    let mut blocks = Vec::new();
    let mut offset = 0;
    let mut number = 0;
    let mut line = Vec::new();
    let mut count = source.read_until(b'\n', &mut line)?;
    while count != 0 {
        let compressed_start = dest.stream_position()?;
        let uncompressed_start = offset;
        let raw_line_start = number;
        let mut encoder = gzip_encoder(dest);
        while count != 0 && offset - uncompressed_start < block_size as u64 {
            encoder.write_all(&line)?;
            offset += count as u64;
            number += 1;
            line.clear();
            count = source.read_until(b'\n', &mut line)?;
        }
        dest = encoder.finish()?;
        blocks.push(GzipBlock {
            compressed_start,
            compressed_end: dest.stream_position()?,
            uncompressed_start,
            uncompressed_end: offset,
            raw_line_start,
            raw_line_end: number,
        });
    }
    if blocks.is_empty() {
        dest = gzip_encoder(dest).finish()?;
    }
    dest.sync_all()?;
    let (mtime_ns, size) = snapshot(&dest.metadata()?)?;
    Ok(GzipBlockIndex {
        source_path: path.to_owned(),
        mtime_ns,
        size,
        block_size,
        uncompressed_size: offset,
        raw_line_count: number,
        blocks,
    })
}

fn gzip_encoder(dest: File) -> flate2::write::GzEncoder<File> {
    GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(dest, Compression::best())
}

/// Read verified gzip members while tolerating the zero padding permitted by Python gzip.
pub(crate) struct GzipReader<R: BufRead> {
    state: GzipReadState<R>,
}

enum GzipReadState<R: BufRead> {
    Start(R),
    Member(GzDecoder<R>),
    Between(R),
    End,
}

impl<R: BufRead> GzipReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            state: GzipReadState::Start(reader),
        }
    }
}

impl<R: BufRead> Read for GzipReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            match &mut self.state {
                GzipReadState::Start(reader) => {
                    if reader.fill_buf()?.is_empty() {
                        self.state = GzipReadState::End;
                    } else if let GzipReadState::Start(reader) =
                        std::mem::replace(&mut self.state, GzipReadState::End)
                    {
                        self.state = GzipReadState::Member(GzDecoder::new(reader));
                    }
                }
                GzipReadState::Member(decoder) => {
                    let count = decoder.read(output)?;
                    if count > 0 {
                        return Ok(count);
                    }
                    if let GzipReadState::Member(decoder) =
                        std::mem::replace(&mut self.state, GzipReadState::End)
                    {
                        self.state = GzipReadState::Between(decoder.into_inner());
                    }
                }
                GzipReadState::Between(reader) => {
                    let buffer = reader.fill_buf()?;
                    if buffer.is_empty() {
                        self.state = GzipReadState::End;
                    } else {
                        let padding = buffer.iter().position(|byte| *byte != 0);
                        let count = padding.unwrap_or(buffer.len());
                        reader.consume(count);
                        if padding.is_some()
                            && let GzipReadState::Between(reader) =
                                std::mem::replace(&mut self.state, GzipReadState::End)
                        {
                            self.state = GzipReadState::Member(GzDecoder::new(reader));
                        }
                    }
                }
                GzipReadState::End => return Ok(0),
            }
        }
    }
}
