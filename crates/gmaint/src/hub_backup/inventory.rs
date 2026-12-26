use std::{
    fmt::Write as _,
    io::{self, BufReader, Cursor, Read},
    path::Path,
};

use flate2::bufread::MultiGzDecoder;
use serde::Serialize;
use serde_json::{Number, Value, json};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};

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
    let mut archive = Archive::new(source);
    let mut records = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path_bytes();
        let raw_path = std::str::from_utf8(&raw_path).map_err(io::Error::other)?;
        let path = normalized_member_path(raw_path)
            .ok_or_else(|| invalid(format!("{label} refuses unsafe member path: {raw_path:?}")))?;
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
        let mut encoded = String::new();
        encode_json(&record, &mut encoded);
        records.push(encoded.into_bytes());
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

pub fn qdrant_points_digest(points: &[Value]) -> io::Result<String> {
    let mut records = Vec::with_capacity(points.len());
    for point in points {
        let id = point
            .get("id")
            .ok_or_else(|| invalid("Qdrant point content inventory requires a point id"))?;
        let mut encoded = String::from("{\"id\":");
        encode_json(id, &mut encoded);
        encoded.push_str(",\"payload\":");
        encode_json(&point["payload"], &mut encoded);
        encoded.push_str(",\"vector\":");
        encode_json(&point["vector"], &mut encoded);
        encoded.push('}');
        records.push(<[u8; 32]>::from(Sha256::digest(encoded.as_bytes())));
    }
    Ok(aggregate_digest(&mut records))
}

fn aggregate_digest<Record: AsRef<[u8]> + Ord>(records: &mut [Record]) -> String {
    records.sort_unstable();
    let mut aggregate = Sha256::new();
    for record in records {
        let bytes = record.as_ref();
        aggregate.update((bytes.len() as u64).to_be_bytes());
        aggregate.update(bytes);
    }
    hex_digest(&aggregate.finalize())
}

// Match the v3 producer's compact, sorted Python JSON, including escaped Unicode.
fn encode_json(value: &Value, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => encode_number(number, output),
        Value::String(text) => encode_string(text, output),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                encode_json(item, output);
            }
            output.push(']');
        }
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_unstable_by_key(|(key, _)| *key);
            output.push('{');
            for (index, (key, item)) in fields.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                encode_string(key, output);
                output.push(':');
                encode_json(item, output);
            }
            output.push('}');
        }
    }
}

fn encode_string(text: &str, output: &mut String) {
    output.push('"');
    for ch in text.chars() {
        match ch {
            '\u{8}' => output.push_str("\\b"),
            '\u{c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{20}'..='\u{7e}' => output.push(ch),
            _ => {
                for unit in ch.encode_utf16(&mut [0; 2]) {
                    let _ = write!(output, "\\u{unit:04x}");
                }
            }
        }
    }
    output.push('"');
}

fn encode_number(number: &Number, output: &mut String) {
    if !number.is_f64() {
        let _ = write!(output, "{number}");
        return;
    }
    let Some(value) = number.as_f64() else {
        return;
    };
    let shortest = format!("{value:?}");
    if let Some((mantissa, exponent)) = shortest.split_once('e')
        && let Ok(exponent) = exponent.parse::<i16>()
    {
        let _ = write!(output, "{mantissa}e{exponent:+03}");
    } else {
        output.push_str(&shortest);
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
