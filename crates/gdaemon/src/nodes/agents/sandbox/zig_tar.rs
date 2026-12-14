//! The Zig package tarball reader (D125, ruled in 57c44efa): gzip through flate2 and a ustar
//! walk, with nothing fetched. It accepts regular files, directories, the ustar name prefix,
//! GNU long names and pax path records. It refuses absolute and `..` member paths and every
//! other member type, links included, each by name; Python's data filter would extract a
//! contained link, and no machine package carries one (record.md).

use flate2::read::MultiGzDecoder;
use std::{
    fmt,
    fs::{self, File},
    io::{self, BufReader, Read},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

const BLOCK: u64 = 512;
/// The largest GNU long name or pax header body read into memory.
const META_LIMIT: u64 = 1 << 20;

/// Why an archive member was not extracted.
#[derive(Debug)]
pub(super) enum ZigTarError {
    /// Reading the archive or writing below the destination failed.
    Io(io::Error),
    /// A member names an absolute path.
    AbsolutePath(String),
    /// A member's path leaves the destination.
    OutsideDestination(String),
    /// A symbolic or hard link member.
    Link(String),
    /// A device, fifo or other special member, or an unsupported header.
    SpecialFile(String),
    /// A header the reader cannot parse.
    Malformed(String),
}

impl fmt::Display for ZigTarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::AbsolutePath(name) => write!(f, "member {name:?} has an absolute path"),
            Self::OutsideDestination(name) => {
                write!(
                    f,
                    "member {name:?} would be extracted outside the destination"
                )
            }
            Self::Link(name) => write!(f, "member {name:?} is a link"),
            Self::SpecialFile(name) => write!(f, "member {name:?} is a special file"),
            Self::Malformed(detail) => write!(f, "malformed archive: {detail}"),
        }
    }
}

impl From<io::Error> for ZigTarError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn malformed(detail: &str) -> ZigTarError {
    ZigTarError::Malformed(detail.to_owned())
}

/// Unpacks a `.tar.gz` below `dest`, which must exist. The walk ends at the first zero block,
/// as Python's `tarfile` does. A refused member stops it; members already written stay for
/// the caller's staging directory to discard.
pub(super) fn extract_tar_gz(tarball: &Path, dest: &Path) -> Result<(), ZigTarError> {
    let mut archive = MultiGzDecoder::new(BufReader::new(File::open(tarball)?));
    let mut long_name: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    while let Some(block) = read_block(&mut archive)? {
        if block.iter().all(|byte| *byte == 0) {
            break;
        }
        verify_checksum(&block)?;
        let typeflag = block[156];
        let size = number(&block[124..136], "size")?;
        if typeflag == b'L' {
            long_name = Some(utf8(read_meta(&mut archive, size)?)?);
            continue;
        }
        if typeflag == b'x' {
            (pax_path, pax_size) = pax_records(&read_meta(&mut archive, size)?)?;
            continue;
        }
        let header = header_name(&block)?;
        // Both overrides apply to this member only; a pax path wins over a GNU long name.
        let long = long_name.take();
        let name = pax_path.take().or(long).unwrap_or(header);
        let size = pax_size.take().unwrap_or(size);
        let target = member_target(dest, &name)?;
        match typeflag {
            b'0' | b'\0' | b'7' => {
                let mode = data_filter_mode(number(&block[100..108], "mode")?);
                write_member(&mut archive, &target, size, mode)?;
            }
            b'5' => {
                fs::create_dir_all(&target)?;
                skip(&mut archive, size)?;
                skip(&mut archive, padding(size))?;
            }
            b'1' | b'2' => return Err(ZigTarError::Link(name)),
            _ => return Err(ZigTarError::SpecialFile(name)),
        }
    }
    Ok(())
}

/// The next header block, or `None` at a clean end of the stream.
fn read_block(archive: &mut impl Read) -> Result<Option<[u8; 512]>, ZigTarError> {
    let mut block = [0u8; 512];
    let mut filled = 0;
    while filled < block.len() {
        match archive.read(&mut block[filled..])? {
            0 if filled == 0 => return Ok(None),
            0 => return Err(malformed("truncated header")),
            read => filled += read,
        }
    }
    Ok(Some(block))
}

/// Python's `tarfile` accepts the unsigned or the signed byte sum, the checksum field
/// counted as spaces.
fn verify_checksum(block: &[u8; 512]) -> Result<(), ZigTarError> {
    let stored = number(&block[148..156], "checksum")?;
    let (mut unsigned, mut signed) = (0u64, 0i64);
    for (index, byte) in block.iter().enumerate() {
        let byte = if (148..156).contains(&index) {
            b' '
        } else {
            *byte
        };
        unsigned += u64::from(byte);
        signed += i64::from(byte as i8);
    }
    if stored == unsigned || i64::try_from(stored).is_ok_and(|stored| stored == signed) {
        Ok(())
    } else {
        Err(malformed("bad header checksum"))
    }
}

/// A numeric field: NUL-terminated octal text, or GNU base-256 when the first byte is 0x80.
fn number(field: &[u8], what: &str) -> Result<u64, ZigTarError> {
    let bad = || ZigTarError::Malformed(format!("bad {what} field"));
    if field[0] == 0x80 {
        return field[1..].iter().try_fold(0u64, |value, byte| {
            value
                .checked_mul(256)
                .and_then(|value| value.checked_add(u64::from(*byte)))
                .ok_or_else(bad)
        });
    }
    let digits = std::str::from_utf8(until_nul(field))
        .map_err(|_| bad())?
        .trim();
    if digits.is_empty() {
        Ok(0)
    } else {
        u64::from_str_radix(digits, 8).map_err(|_| bad())
    }
}

fn until_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

fn utf8(bytes: Vec<u8>) -> Result<String, ZigTarError> {
    String::from_utf8(bytes).map_err(|_| malformed("member name is not UTF-8"))
}

/// The header's own name, joined to the ustar prefix when the magic is POSIX ustar.
fn header_name(block: &[u8; 512]) -> Result<String, ZigTarError> {
    let name = utf8(until_nul(&block[..100]).to_vec())?;
    let prefix = if &block[257..263] == b"ustar\0" {
        utf8(until_nul(&block[345..500]).to_vec())?
    } else {
        String::new()
    };
    Ok(if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    })
}

/// A long name or pax body, its block padding consumed and trailing NULs dropped.
fn read_meta(archive: &mut impl Read, size: u64) -> Result<Vec<u8>, ZigTarError> {
    if size > META_LIMIT {
        return Err(ZigTarError::Malformed(format!(
            "{size}-byte extended header"
        )));
    }
    let mut body = Vec::new();
    archive.by_ref().take(size).read_to_end(&mut body)?;
    if body.len() as u64 != size {
        return Err(malformed("unexpected end of data"));
    }
    skip(archive, padding(size))?;
    while body.last() == Some(&0) {
        body.pop();
    }
    Ok(body)
}

/// The `path` and `size` records of a pax extended header; other keys are ignored.
fn pax_records(body: &[u8]) -> Result<(Option<String>, Option<u64>), ZigTarError> {
    let bad = || malformed("bad pax record");
    let (mut path, mut size) = (None, None);
    let mut rest = body;
    while !rest.is_empty() {
        let space = rest.iter().position(|byte| *byte == b' ').ok_or_else(bad)?;
        let length: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|length| length.parse().ok())
            .filter(|length| *length > space + 1 && *length <= rest.len())
            .ok_or_else(bad)?;
        let record = rest[space + 1..length]
            .strip_suffix(b"\n")
            .ok_or_else(bad)?;
        match std::str::from_utf8(record)
            .map_err(|_| bad())?
            .split_once('=')
        {
            Some(("path", value)) => path = Some(value.to_owned()),
            Some(("size", value)) => size = Some(value.parse().map_err(|_| bad())?),
            Some(_) => {}
            None => return Err(bad()),
        }
        rest = &rest[length..];
    }
    Ok((path, size))
}

/// Where a member lands below `dest`; absolute and `..` paths are refused.
fn member_target(dest: &Path, name: &str) -> Result<PathBuf, ZigTarError> {
    let path = Path::new(name);
    if path.has_root() {
        return Err(ZigTarError::AbsolutePath(name.to_owned()));
    }
    let mut target = dest.to_path_buf();
    for component in path.components() {
        match component {
            Component::Normal(part) => target.push(part),
            Component::CurDir => {}
            _ => return Err(ZigTarError::OutsideDestination(name.to_owned())),
        }
    }
    Ok(target)
}

/// Python's data filter: no high bits and no group or other write, owner read and write
/// always, execute bits only when the owner may execute.
fn data_filter_mode(mode: u64) -> u32 {
    let mut mode = (mode & 0o755) as u32;
    if mode & 0o100 == 0 {
        mode &= !0o111;
    }
    mode | 0o600
}

fn write_member(
    archive: &mut impl Read,
    target: &Path,
    size: u64,
    mode: u32,
) -> Result<(), ZigTarError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(target)?;
    if io::copy(&mut archive.by_ref().take(size), &mut file)? != size {
        return Err(malformed("unexpected end of data"));
    }
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    skip(archive, padding(size))
}

/// The zero bytes that round a member body up to a whole block; no size can overflow it.
fn padding(size: u64) -> u64 {
    (BLOCK - size % BLOCK) % BLOCK
}

fn skip(archive: &mut impl Read, count: u64) -> Result<(), ZigTarError> {
    if io::copy(&mut archive.by_ref().take(count), &mut io::sink())? == count {
        Ok(())
    } else {
        Err(malformed("unexpected end of data"))
    }
}
