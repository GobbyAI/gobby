use std::io::{Read, Seek};

use sha2::Sha256;

pub const TRANSCRIPT_READ_CHUNK_BYTES: usize = 65_536;

pub struct RolloutPrefix {
    pub size: u64,
    pub digest: [u8; 32],
}

impl RolloutPrefix {
    pub fn verified_hash(&self, _reader: &mut (impl Read + Seek)) -> Option<Sha256> {
        None
    }
}
