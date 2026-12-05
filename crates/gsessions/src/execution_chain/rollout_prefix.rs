use std::io::{Read, Seek, SeekFrom};

use sha2::{Digest, Sha256};

pub const TRANSCRIPT_READ_CHUNK_BYTES: usize = 65_536;

pub struct RolloutPrefix {
    pub size: u64,
    pub digest: [u8; 32],
}

impl RolloutPrefix {
    /// Verify the saved prefix and leave the reader positioned for an append.
    pub fn verified_hash(&self, reader: &mut (impl Read + Seek)) -> Option<Sha256> {
        reader.seek(SeekFrom::Start(0)).ok()?;
        let mut hash = Sha256::new();
        if self.size == 0 {
            return Some(hash);
        }

        let mut prefix = (&mut *reader).take(self.size);
        let mut chunk = [0; TRANSCRIPT_READ_CHUNK_BYTES];
        while prefix.limit() > 0 {
            match prefix.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => hash.update(&chunk[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if prefix.limit() == 0 && hash.clone().finalize()[..] == self.digest {
            return Some(hash);
        }

        reader.seek(SeekFrom::Start(0)).ok()?;
        None
    }
}
