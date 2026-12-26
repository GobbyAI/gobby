use std::{io, path::Path};

use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
pub struct ContentInventory {
    pub members: usize,
    pub sha256: String,
}

pub fn archive_inventory(_path: &Path, _label: &str) -> io::Result<ContentInventory> {
    Err(io::Error::other("archive inventory is not implemented"))
}

pub fn qdrant_points_digest(_points: &[Value]) -> io::Result<String> {
    Err(io::Error::other("point digest is not implemented"))
}
