//! The assets that a datastore install writes.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

#[test]
fn copies_equal_their_originals() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let copies = root.join("assets/install");
    let originals = root.join("../../src/gobby/data");
    for name in [
        "docker-compose.services.yml",
        "postgres-pgsearch/Dockerfile",
        "postgres-pgsearch/initdb.d/01-pg_search.sql",
        "postgres-pgsearch/initdb.d/02-pgaudit.sql",
        "postgres-pgsearch/initdb.d/03-pgcrypto.sql",
        "postgres-pgsearch/version.json",
    ] {
        let original =
            fs::read(originals.join(name)).with_context(|| format!("original {name}"))?;
        let copy = fs::read(copies.join(name)).with_context(|| format!("embedded copy {name}"))?;
        assert!(copy == original, "asset differs from its original: {name}");
    }
    Ok(())
}
