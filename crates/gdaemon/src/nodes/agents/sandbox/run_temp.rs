use serde::{Deserialize, Serialize};
use std::{fs::File, io};
use uuid::Uuid;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunTempBinding {
    run_id: Uuid,
    leaf: String,
}

impl RunTempBinding {
    pub fn capture(_run_id: Uuid, _parent: &File, _leaf: &str, _temp: &File) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn reopen(&self, _expected_run: Uuid, _parent: &File) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests;
