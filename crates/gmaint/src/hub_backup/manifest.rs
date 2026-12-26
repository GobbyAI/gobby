use std::{io, path::Path};

pub struct HubBackupManifest;

pub struct ArtifactRecord {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

pub fn load_manifest(_path: &Path) -> io::Result<HubBackupManifest> {
    Err(io::Error::other("manifest decoding is not implemented"))
}

pub fn write_manifest(_manifest: &HubBackupManifest, _path: &Path) -> io::Result<()> {
    Err(io::Error::other("manifest writing is not implemented"))
}
