use std::collections::BTreeMap;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;

use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use sha2::{Digest, Sha256};

use crate::json::{CANONICAL, Json, dumps};

/// Lossless JSON fields, including Python integers wider than a machine word.
pub type PidRecord = BTreeMap<String, Box<RawValue>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Daemon,
    Maintenance,
}

impl Role {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Maintenance => "maintenance",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeState {
    Absent,
    Daemon,
    Maintenance,
    LiveReservation,
    StaleReservation,
    Transitioning,
}

/// Immutable projection of a service reservation. Nonces are not diagnostic data.
#[cfg(unix)]
#[derive(Clone, PartialEq)]
pub struct ServiceReservation {
    pub backend: String,
    pub nonce: String,
    pub nonce_path: PathBuf,
    pub issued_at: f64,
    pub boot_id: String,
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `json.dumps(record, sort_keys=True, separators=(",", ":"))` is the checksum
/// contract; the parsed value keeps integer digits as written and floats as floats.
fn canonical(raw: &RawValue) -> io::Result<String> {
    let value = Json::parse(raw.get()).map_err(io::Error::other)?;
    dumps(&value, CANONICAL)
        .map_err(|error| io::Error::other(format!("pid record is not encodable: {error:?}")))
}

pub fn encode_record<T: Serialize + ?Sized>(record: &T) -> io::Result<Vec<u8>> {
    let mut body: PidRecord =
        serde_json::from_str(to_raw_value(record).map_err(io::Error::other)?.get())
            .map_err(io::Error::other)?;
    body.remove("checksum");
    let checksum = hex(&Sha256::digest(
        canonical(&to_raw_value(&body).map_err(io::Error::other)?)?.as_bytes(),
    ));
    body.insert(
        "checksum".into(),
        to_raw_value(&checksum).map_err(io::Error::other)?,
    );
    Ok(canonical(&to_raw_value(&body).map_err(io::Error::other)?)?.into_bytes())
}

pub fn decode_record(raw: &[u8]) -> Option<PidRecord> {
    let mut body: PidRecord = serde_json::from_slice(raw).ok()?;
    let checksum = body.remove("checksum")?;
    let expected = hex(&Sha256::digest(
        canonical(&to_raw_value(&body).ok()?).ok()?.as_bytes(),
    ));
    if serde_json::from_str::<String>(checksum.get()).ok()? != expected {
        return None;
    }
    body.insert("checksum".into(), checksum);
    Some(body)
}
