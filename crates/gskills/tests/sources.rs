use std::io::Cursor;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_skills::archive::read_zip;

fn selected(bytes: &[u8]) -> anyhow::Result<String> {
    let snapshots = read_zip(Cursor::new(bytes), None, false)?;
    let [snapshot] = snapshots.as_slice() else {
        anyhow::bail!("expected one selected ZIP skill, got {}", snapshots.len());
    };
    assert_eq!(snapshot.skill.name, "sample");
    assert_eq!(snapshot.skill.body.trim(), "Read the sample.");
    assert_eq!(
        snapshot
            .files
            .get("references/note.txt")
            .map(String::as_str),
        Some("Synthetic companion.\n")
    );
    assert_eq!(snapshot.files.len(), 1);
    Ok(snapshot.path.clone())
}

#[test]
fn zip_stored() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/stored.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_preserves_literal_unix_filename_characters() -> anyhow::Result<()> {
    let mut archive = *include_bytes!("fixtures/zip/stored.zip");
    let original = b"references/note.txt";
    let replacement = b"references/n:t\\.txt";
    let names: Vec<_> = archive
        .windows(original.len())
        .enumerate()
        .filter_map(|(offset, name)| (name == original).then_some(offset))
        .collect();
    assert_eq!(names.len(), 2, "expected the local and central names");
    for offset in names {
        archive[offset..offset + original.len()].copy_from_slice(replacement);
    }
    let snapshots = read_zip(Cursor::new(archive), None, false)?;
    assert_eq!(
        snapshots[0]
            .files
            .get(r"references/n:t\.txt")
            .map(String::as_str),
        Some("Synthetic companion.\n")
    );
    Ok(())
}

#[test]
fn zip_deflate() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/deflate.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_bzip2() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/bzip2.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_lzma() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/lzma.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_zstd() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/zstd.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_rejects_legacy_zstd_as_unsupported() {
    for bytes in [
        include_bytes!("fixtures/zip/zstd-legacy.zip").as_slice(),
        include_bytes!("fixtures/zip/unsupported.zip").as_slice(),
    ] {
        let error = rejected(bytes);
        assert_eq!(error.class(), DomainErrorClass::Validation);
        assert_eq!(error.message(), "Unsupported ZIP compression method");
    }
}

#[test]
fn zip64_with_prelude() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/zip64.zip"))?,
        "SKILL.md"
    );
    Ok(())
}

#[test]
fn zip_ignores_unselected_stream() -> anyhow::Result<()> {
    assert_eq!(
        selected(include_bytes!("fixtures/zip/ignored.zip"))?,
        "sample/SKILL.md"
    );
    Ok(())
}

fn rejected(bytes: &[u8]) -> DomainError {
    read_zip(Cursor::new(bytes), None, false)
        .expect_err("invalid ZIP must produce no selected snapshot")
}

#[test]
fn zip_rejects_size_lie() {
    assert_eq!(
        rejected(include_bytes!("fixtures/zip/size-lie.zip")).class(),
        DomainErrorClass::Validation
    );
}

#[test]
fn zip_rejects_bad_crc() {
    assert_eq!(
        rejected(include_bytes!("fixtures/zip/bad-crc.zip")).class(),
        DomainErrorClass::Validation
    );
}

#[test]
fn zip_rejects_truncated_stream() {
    assert_eq!(
        rejected(include_bytes!("fixtures/zip/truncated.zip")).class(),
        DomainErrorClass::Validation
    );
}

#[test]
fn zip_rejects_path_outside_root() {
    assert_eq!(
        rejected(include_bytes!("fixtures/zip/outside.zip")).class(),
        DomainErrorClass::Validation
    );
}
