use std::{io, path::Path};

use super::manifest::ArtifactRecord;

pub fn verify_artifacts(_root: &Path, _artifacts: &[ArtifactRecord]) -> io::Result<()> {
    Err(io::Error::other("artifact verification is not implemented"))
}
