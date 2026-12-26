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

#[test]
fn every_copy_has_an_original() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let copies = root.join("assets/install");
    let originals = root.join("../../src/gobby/data");
    let mut pending = vec![copies.clone()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(&copies)?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else {
                assert!(
                    kind.is_file(),
                    "invalid install asset: {}",
                    relative.display()
                );
                let original = fs::read(originals.join(relative))
                    .with_context(|| format!("original {}", relative.display()))?;
                assert_eq!(fs::read(&path)?, original, "{}", relative.display());
            }
        }
    }
    Ok(())
}
