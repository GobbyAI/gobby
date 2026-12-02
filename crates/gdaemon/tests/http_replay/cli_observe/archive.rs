//! The bytes of the `archive` cwd fixture's synthetic pack archive.
//!
//! The layout is the one `tests/contracts/recorder_v3_cli_fixtures.py` documents and builds with
//! Python's tarfile: a gzip file holding one stored deflate block, with a zero mtime, no file name
//! and the unknown-OS byte, around a USTAR tar stream. The stream holds the variant's
//! `gobby/manifest.json` (the fixture's manifest, keys sorted, two-space indent, no trailing
//! newline) when it has one, then each fixture file in name order, every member a regular file of
//! mode 0644, uid and gid 0, empty owner names and the fixture's `mtime`, then the end-of-archive
//! blocks padded to a 10240-byte record. Both sides check the result against the variant's pinned
//! sha256.

use serde::Serialize;
use serde_json::Value;
use serde_json::ser::{PrettyFormatter, Serializer};

/// The archive member unpack reads first.
const MANIFEST: &str = "gobby/manifest.json";
const BLOCK: usize = 512;
const RECORD: usize = BLOCK * 20;
/// A stored deflate block holds at most this many bytes.
const STORED_BLOCK_MAX: usize = 0xFFFF;

/// `value` with every object's keys in sorted order; serde_json keeps insertion order here.
fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_unstable();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), sorted_keys(&object[key.as_str()])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// `value` as Python's `json.dumps(value, indent=2, sort_keys=True)` writes it, for the ASCII
/// manifest the fixture file gives.
fn python_json(value: &Value) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut serializer = Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(b"  "));
    sorted_keys(value)
        .serialize(&mut serializer)
        .map_err(|error| format!("the archive manifest does not serialize: {error}"))?;
    if !out.is_ascii() {
        return Err("the archive manifest is not ASCII".to_owned());
    }
    Ok(out)
}

/// The members of `variant` in archive order: its manifest, then each fixture file.
fn members(spec: &Value, variant: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut members = Vec::new();
    let with_manifest = spec["variants"][variant]["manifest"]
        .as_bool()
        .ok_or_else(|| format!("the archive variant {variant:?} gives no manifest flag"))?;
    if with_manifest {
        members.push((MANIFEST.to_owned(), python_json(&spec["manifest"])?));
    }
    let files = spec["files"]
        .as_object()
        .ok_or_else(|| "the archive fixture gives no files".to_owned())?;
    let mut names: Vec<&String> = files.keys().collect();
    names.sort_unstable();
    for name in names {
        let text = files[name.as_str()]
            .as_str()
            .ok_or_else(|| format!("the archive fixture file {name} is not text"))?;
        members.push((name.clone(), text.as_bytes().to_vec()));
    }
    Ok(members)
}

/// Write `value` as `width - 1` zero-padded octal digits and a NUL, as tarfile's `itn` does.
fn octal(field: &mut [u8], value: u64) -> Result<(), String> {
    let digits = format!("{value:0width$o}", width = field.len() - 1);
    if digits.len() != field.len() - 1 {
        return Err(format!(
            "{value} does not fit a {}-byte tar field",
            field.len()
        ));
    }
    field[..digits.len()].copy_from_slice(digits.as_bytes());
    field[digits.len()] = 0;
    Ok(())
}

/// One USTAR header block for a regular file `name` of `size` bytes.
fn header(name: &str, size: usize, mtime: u64) -> Result<[u8; BLOCK], String> {
    if name.len() >= 100 {
        return Err(format!(
            "the archive member name {name} needs a USTAR prefix"
        ));
    }
    let mut block = [0u8; BLOCK];
    block[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut block[100..108], 0o644)?;
    octal(&mut block[108..116], 0)?;
    octal(&mut block[116..124], 0)?;
    octal(&mut block[124..136], size as u64)?;
    octal(&mut block[136..148], mtime)?;
    block[148..156].copy_from_slice(b"        ");
    block[156] = b'0';
    block[257..265].copy_from_slice(b"ustar\x0000");
    let checksum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
    let written = format!("{checksum:06o}\0");
    block[148..148 + written.len()].copy_from_slice(written.as_bytes());
    Ok(block)
}

/// The variant's USTAR tar stream.
fn tar_stream(spec: &Value, variant: &str) -> Result<Vec<u8>, String> {
    let mtime = spec["mtime"]
        .as_u64()
        .ok_or_else(|| "the archive fixture gives no mtime".to_owned())?;
    let mut out = Vec::new();
    for (name, data) in members(spec, variant)? {
        out.extend_from_slice(&header(&name, data.len(), mtime)?);
        out.extend_from_slice(&data);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
    }
    out.resize(out.len() + 2 * BLOCK, 0);
    out.resize(out.len().div_ceil(RECORD) * RECORD, 0);
    Ok(out)
}

/// The CRC-32 (IEEE, reflected) gzip's trailer carries.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// `data` as a gzip file of one stored deflate block.
fn gzip_stored(data: &[u8]) -> Result<Vec<u8>, String> {
    let length = u16::try_from(data.len())
        .ok()
        .filter(|_| data.len() <= STORED_BLOCK_MAX)
        .ok_or_else(|| {
            format!(
                "the archive fixture's tar stream of {} bytes is too large",
                data.len()
            )
        })?;
    let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff, 0x01];
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&(length ^ 0xFFFF).to_le_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&u32::from(length).to_le_bytes());
    Ok(out)
}

/// The bytes of the archive fixture's `variant`, from the fixture's `spec`.
pub(super) fn archive_bytes(spec: &Value, variant: &str) -> Result<Vec<u8>, String> {
    gzip_stored(&tar_stream(spec, variant)?)
}
