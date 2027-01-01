#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use std::collections::HashSet;
use std::{
    io::{self, BufReader, Cursor, Read},
    path::Path,
};

use flate2::bufread::MultiGzDecoder;
use gobby_core::json::{CANONICAL, Json, dumps};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tar::{Archive, Entry, EntryType};

use super::integrity::{digest_reader, hex_digest, open_regular_binary};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContentInventory {
    pub members: usize,
    pub sha256: String,
}

pub fn archive_inventory(path: &Path, label: &str) -> io::Result<ContentInventory> {
    tar_stream_inventory(open_regular_binary(path)?, label)
}

pub fn tar_stream_inventory(mut source: impl Read, label: &str) -> io::Result<ContentInventory> {
    let mut prefix = Vec::with_capacity(2);
    (&mut source).take(2).read_to_end(&mut prefix)?;
    let gzip = prefix == [0x1f, 0x8b];
    let input = BufReader::new(Cursor::new(prefix).chain(source));
    if gzip {
        tar_inventory(MultiGzDecoder::new(input), label)
    } else {
        tar_inventory(input, label)
    }
}

fn tar_inventory(source: impl Read, label: &str) -> io::Result<ContentInventory> {
    tar_inventory_with(source, label, |_, _| Ok(()))
}

fn tar_inventory_with<Source: Read>(
    source: Source,
    label: &str,
    mut admit: impl FnMut(&str, &mut Entry<'_, Source>) -> io::Result<()>,
) -> io::Result<ContentInventory> {
    let mut archive = Archive::new(source);
    let mut records = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path_bytes();
        let raw_path = std::str::from_utf8(&raw_path).map_err(io::Error::other)?;
        let path = normalized_member_path(raw_path)
            .ok_or_else(|| invalid(format!("{label} refuses unsafe member path: {raw_path:?}")))?;
        admit(&path, &mut entry)?;
        let kind = entry.header().entry_type();
        let record = if kind.is_dir() {
            json!({"path": path, "type": "directory"})
        } else if matches!(
            kind,
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse
        ) {
            let expected = entry.size();
            let (sha256, size) = digest_reader(&mut entry)?;
            if size != expected {
                return Err(invalid(format!("{label} member {path:?} is truncated")));
            }
            json!({"path": path, "type": "file", "size": size, "sha256": sha256})
        } else {
            return Err(invalid(format!(
                "{label} refuses linked or special member: {path:?}"
            )));
        };
        records.push(canonical_json(&Json::from(&record))?.into_bytes());
    }
    if records.is_empty() {
        return Err(invalid(format!(
            "{label} contains 0 members; archive is empty or corrupt"
        )));
    }
    // Finish the input so a compressed stream's checksum and trailer are checked.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(ContentInventory {
        members: records.len(),
        sha256: aggregate_digest(&mut records),
    })
}

/// Reads a gzipped volume archive to its end and refuses what a restore must not extract.
/// `reserved` is the top folder that the restore itself uses.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) fn check_volume_archive(
    source: impl Read,
    label: &str,
    reserved: &str,
    limit: u64,
) -> io::Result<()> {
    const MEMBERS: usize = 1_000_000;
    let mut source = MultiGzDecoder::new(BufReader::new(source)).take(limit);
    let mut paths = HashSet::new();
    tar_inventory_with(&mut source, label, |path, entry| {
        if path.split('/').next() == Some(reserved) {
            return Err(invalid(format!(
                "{path:?} uses the reserved name {reserved}"
            )));
        }
        if entry.header().mode()? & 0o6000 != 0 {
            return Err(invalid(format!("{path:?} has a setuid or setgid bit")));
        }
        for extension in entry.pax_extensions()?.into_iter().flatten() {
            let key = extension?.key_bytes().to_ascii_lowercase();
            if [&b"xattr"[..], b"acl", b"fflags"]
                .iter()
                .any(|name| key.windows(name.len()).any(|part| part == *name))
            {
                return Err(invalid(format!(
                    "{path:?} has extended attributes or access lists"
                )));
            }
        }
        if !paths.insert(path.to_owned()) {
            return Err(invalid(format!("{path:?} appears more than once")));
        }
        if paths.len() > MEMBERS {
            return Err(invalid(format!("more than {MEMBERS} members")));
        }
        Ok(())
    })
    .and_then(|_| {
        // At the limit the input only looks finished, and what follows was not checked.
        if source.limit() == 0 {
            return Err(invalid(format!("it unpacks to {limit} bytes or more")));
        }
        Ok(())
    })
    .map_err(|error| io::Error::new(error.kind(), format!("{label} is refused: {error}")))
}

fn normalized_member_path(path: &str) -> Option<String> {
    if path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return None;
    }
    let normalized = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect::<Vec<_>>()
        .join("/");
    Some(if normalized.is_empty() {
        ".".into()
    } else {
        normalized
    })
}

/// Hash Qdrant JSON points with signed or unsigned 64-bit integers and binary64 floats.
pub fn qdrant_points_digest(points: &[Value]) -> io::Result<String> {
    let mut records = points
        .iter()
        .map(qdrant_point_digest)
        .collect::<io::Result<Vec<_>>>()?;
    Ok(aggregate_digest(&mut records))
}

pub(super) fn qdrant_point_digest(point: &Value) -> io::Result<[u8; 32]> {
    let id = point
        .get("id")
        .ok_or_else(|| invalid("Qdrant point content inventory requires a point id"))?;
    let record = Json::Object(vec![
        ("id".into(), Json::from(id)),
        ("payload".into(), Json::from(&point["payload"])),
        ("vector".into(), Json::from(&point["vector"])),
    ]);
    let encoded = canonical_json(&record)?;
    Ok(Sha256::digest(encoded.as_bytes()).into())
}

fn canonical_json(value: &Json) -> io::Result<String> {
    dumps(value, CANONICAL).map_err(|error| invalid(format!("cannot encode inventory: {error:?}")))
}

pub(super) fn aggregate_digest<Record: AsRef<[u8]> + Ord>(records: &mut [Record]) -> String {
    records.sort_unstable();
    let mut aggregate = Sha256::new();
    for record in records {
        let bytes = record.as_ref();
        aggregate.update((bytes.len() as u64).to_be_bytes());
        aggregate.update(bytes);
    }
    hex_digest(&aggregate.finalize())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn a_volume_archive_that_reaches_the_limit_is_refused() -> io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_path("data")?;
        header.set_size(4);
        header.set_mode(0o600);
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &b"data"[..])?;
        let mut plain = builder.into_inner()?;
        let end = plain.len() as u64;
        // The tar ends here. What follows lies behind the limit of the first check.
        plain.extend([0; 4096]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&plain)?;
        let archive = gzip.finish()?;

        let check = |limit| check_volume_archive(archive.as_slice(), "volume", "reserved", limit);
        let refusal = check(end).err().map(|error| error.to_string());
        assert!(
            refusal.is_some_and(|reason| reason.contains("unpacks to")),
            "the rest was not checked"
        );
        check(1 << 20)
    }
}
