//! Streaming gzip TAR member framing shared by sandbox and Skills consumers.

use std::{
    fmt,
    io::{self, Read},
};

use flate2::read::MultiGzDecoder;

#[cfg(test)]
#[path = "tar/tests.rs"]
mod tests;

const BLOCK: u64 = 512;
const META_LIMIT: u64 = 1 << 20;

/// Archive framing failed before the current member could be completed.
#[derive(Debug)]
pub enum TarError {
    Io(io::Error),
    Malformed(String),
    DecodedLimit,
}

impl From<io::Error> for TarError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for TarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => fmt::Display::fmt(error, formatter),
            Self::Malformed(detail) => write!(formatter, "malformed archive: {detail}"),
            Self::DecodedLimit => formatter.write_str("archive decoded stream cap exceeded"),
        }
    }
}

impl std::error::Error for TarError {}

/// How the caller finishes the archive after the last logical member.
#[derive(Clone, Copy, Debug)]
pub enum TarCompletion {
    /// Keep the existing sandbox reader's EOF and first-zero-block behavior.
    FirstEndMarker,
    /// Require the full TAR terminator and gzip integrity within a decoded-byte cap.
    Bounded { decoded_limit: u64 },
}

/// One logical member after applying its local GNU or PAX overrides.
pub struct TarMember {
    pub name: String,
    pub kind: u8,
    pub size: u64,
    mode: [u8; 8],
}

impl TarMember {
    /// Parse the mode when the caller needs to preserve executable bits.
    pub fn mode(&self) -> Result<u64, TarError> {
        number(&self.mode, "mode")
    }
}

/// Visit logical members with a body reader confined to the effective member size.
/// Any unread body and its padding are consumed before the next header.
pub fn read_gzip_tar<E: From<TarError>>(
    compressed: impl Read,
    completion: TarCompletion,
    mut visit: impl FnMut(TarMember, &mut dyn Read) -> Result<(), E>,
) -> Result<(), E> {
    match completion {
        TarCompletion::FirstEndMarker => {
            read_members(&mut MultiGzDecoder::new(compressed), false, &mut visit)
        }
        TarCompletion::Bounded { decoded_limit } => {
            let mut archive = MultiGzDecoder::new(compressed).take(decoded_limit.saturating_add(1));
            let result = read_members(&mut archive, true, &mut visit);
            if archive.limit() == 0 {
                return Err(TarError::DecodedLimit.into());
            }
            result
        }
    }
}

fn read_members<E: From<TarError>>(
    archive: &mut impl Read,
    require_complete: bool,
    visit: &mut impl FnMut(TarMember, &mut dyn Read) -> Result<(), E>,
) -> Result<(), E> {
    let mut long_name = None;
    let mut pax_path = None;
    let mut pax_size = None;
    let mut local_metadata = false;
    while let Some(block) = read_block(archive)? {
        if block.iter().all(|byte| *byte == 0) {
            if require_complete {
                if local_metadata {
                    return Err(malformed("extended header has no member").into());
                }
                finish_archive(archive)?;
            }
            return Ok(());
        }
        verify_checksum(&block)?;
        let kind = block[156];
        let size = number(&block[124..136], "size")?;
        match kind {
            b'L' => {
                long_name = Some(utf8(read_meta(archive, size)?)?);
                local_metadata = true;
                continue;
            }
            b'x' => {
                let scope = if require_complete {
                    PaxScope::StrictLocal
                } else {
                    PaxScope::Local
                };
                (pax_path, pax_size) = pax_records(&read_meta(archive, size)?, scope)?;
                local_metadata = true;
                continue;
            }
            b'g' if require_complete => {
                pax_records(&read_meta(archive, size)?, PaxScope::GlobalComment)?;
                continue;
            }
            _ => {}
        }

        let header = header_name(&block)?;
        local_metadata = false;
        let long = long_name.take();
        let name = pax_path.take().or(long).unwrap_or(header);
        let size = pax_size.take().unwrap_or(size);
        let mut mode = [0; 8];
        mode.copy_from_slice(&block[100..108]);
        let mut body = archive.by_ref().take(size);
        visit(
            TarMember {
                name,
                kind,
                size,
                mode,
            },
            &mut body,
        )?;
        let remaining = body.limit();
        skip(&mut body, remaining)?;
        skip(archive, padding(size))?;
    }

    if require_complete {
        Err(malformed("missing archive terminator").into())
    } else {
        Ok(())
    }
}

fn finish_archive(archive: &mut impl Read) -> Result<(), TarError> {
    let zero = [0; 512];
    if read_block(archive)? != Some(zero) {
        return Err(malformed("missing second terminator block"));
    }
    while let Some(block) = read_block(archive)? {
        if block != zero {
            return Err(malformed("nonzero data after archive terminator"));
        }
    }
    Ok(())
}

fn malformed(detail: &str) -> TarError {
    TarError::Malformed(detail.to_owned())
}

#[derive(Clone, Copy)]
enum PaxScope {
    Local,
    StrictLocal,
    GlobalComment,
}

fn read_block(archive: &mut impl Read) -> Result<Option<[u8; 512]>, TarError> {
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

fn verify_checksum(block: &[u8; 512]) -> Result<(), TarError> {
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

fn number(field: &[u8], what: &str) -> Result<u64, TarError> {
    let bad = || TarError::Malformed(format!("bad {what} field"));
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

fn utf8(bytes: Vec<u8>) -> Result<String, TarError> {
    String::from_utf8(bytes).map_err(|_| malformed("member name is not UTF-8"))
}

fn header_name(block: &[u8; 512]) -> Result<String, TarError> {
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

fn read_meta(archive: &mut impl Read, size: u64) -> Result<Vec<u8>, TarError> {
    if size > META_LIMIT {
        return Err(TarError::Malformed(format!("{size}-byte extended header")));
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

fn pax_records(body: &[u8], scope: PaxScope) -> Result<(Option<String>, Option<u64>), TarError> {
    let bad = || malformed("bad pax record");
    if body.is_empty() && matches!(scope, PaxScope::GlobalComment) {
        return Err(bad());
    }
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
        let equals = record
            .iter()
            .position(|byte| *byte == b'=')
            .ok_or_else(bad)?;
        let key = &record[..equals];
        let value = &record[equals + 1..];
        // Ignored metadata can have binary values, such as macOS extended attributes.
        match key {
            b"comment" if matches!(scope, PaxScope::GlobalComment) => {}
            _ if matches!(scope, PaxScope::GlobalComment) => {
                return Err(malformed("unsupported global pax record"));
            }
            key if matches!(scope, PaxScope::StrictLocal)
                && (key == b"GNU.sparse" || key.starts_with(b"GNU.sparse.")) =>
            {
                return Err(malformed("unsupported sparse pax record"));
            }
            b"path" => path = Some(std::str::from_utf8(value).map_err(|_| bad())?.to_owned()),
            b"size" => {
                let value = std::str::from_utf8(value).map_err(|_| bad())?;
                size = Some(value.parse().map_err(|_| bad())?);
            }
            _ => {}
        }
        rest = &rest[length..];
    }
    Ok((path, size))
}

fn padding(size: u64) -> u64 {
    (BLOCK - size % BLOCK) % BLOCK
}

fn skip(archive: &mut impl Read, count: u64) -> Result<(), TarError> {
    if io::copy(&mut archive.by_ref().take(count), &mut io::sink())? == count {
        Ok(())
    } else {
        Err(malformed("unexpected end of data"))
    }
}
