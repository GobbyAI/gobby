use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_skills::archive::{ZipLimits, ZipSkill, read_zip};
use gobby_skills::sources::{GitHubSource, SkillSource, acquire_github_snapshot, classify_source};
use rawzip::{CompressionMethod, ZipArchiveWriter};
use uuid::Uuid;

struct GitHubFixture(PathBuf);

impl GitHubFixture {
    fn new() -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-skills-sources-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for GitHubFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_error(error: io::Error) -> DomainError {
    DomainError::internal(error)
}

fn write_skill(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    fs::write(
        directory.join("SKILL.md"),
        "---\nname: fixture\ndescription: Source fixture\n---\nSelected content\n",
    )
}

#[test]
fn github_source_explicit_reference_overrides_local_and_bare_prefers_local() -> anyhow::Result<()> {
    let fixture = GitHubFixture::new()?;
    let local = fixture.path().join("example/skills");
    fs::create_dir_all(&local)?;
    assert_eq!(
        classify_source(fixture.path(), "example/skills")?,
        SkillSource::Local(local)
    );
    assert!(matches!(
        classify_source(fixture.path(), "github:example/skills")?,
        SkillSource::GitHub(_)
    ));
    assert!(matches!(
        classify_source(fixture.path(), "example/other")?,
        SkillSource::GitHub(_)
    ));
    assert_eq!(
        classify_source(fixture.path(), "./skills.zip")?,
        SkillSource::Zip(fixture.path().join("skills.zip"))
    );
    Ok(())
}

#[test]
fn github_source_retains_repository_ref_and_checkout_relative_path() -> anyhow::Result<()> {
    let source =
        GitHubSource::parse(" https://github.com/example/skills/tree/stable/docs/fixture ")?;
    assert_eq!(source.owner(), "example");
    assert_eq!(source.repository(), "skills");
    assert_eq!(source.reference(), Some("stable"));
    assert_eq!(source.path(), Some(Path::new("docs/fixture")));

    let source = GitHubSource::parse("github:example/skills.git#release/stable")?;
    assert_eq!(source.repository(), "skills");
    assert_eq!(source.reference(), Some("release/stable"));
    assert_eq!(source.path(), None);
    Ok(())
}

#[test]
fn github_source_provenance_and_timeout_match() -> anyhow::Result<()> {
    let fixture = GitHubFixture::new()?;
    let source = GitHubSource::parse("https://github.com/example/skills/tree/stable/docs/fixture")?;
    let snapshot = acquire_github_snapshot(
        fixture.path(),
        source,
        || false,
        |checkout, source, deadline| {
            assert!(checkout.starts_with(fixture.path()));
            assert_ne!(checkout.parent(), Some(fixture.path()));
            assert_eq!(source.reference(), Some("stable"));
            assert_eq!(deadline, Duration::from_secs(120));
            write_skill(&checkout.join("docs/fixture")).map_err(fixture_error)
        },
    )?;
    assert_eq!(snapshot.skill.name, "fixture");
    assert_eq!(snapshot.source.owner(), "example");
    assert_eq!(snapshot.source.repository(), "skills");
    assert_eq!(snapshot.source.reference(), Some("stable"));
    assert_eq!(snapshot.source.path(), Some(Path::new("docs/fixture")));
    assert_eq!(fs::read_dir(fixture.path())?.count(), 0);
    Ok(())
}

#[test]
fn github_source_failed_checkout_discards_partial_stage() -> anyhow::Result<()> {
    let fixture = GitHubFixture::new()?;
    let reached = Cell::new(false);
    let result = acquire_github_snapshot(
        fixture.path(),
        GitHubSource::parse("github:example/skills")?,
        || false,
        |checkout, _, _| {
            write_skill(checkout).map_err(fixture_error)?;
            reached.set(true);
            Err(fixture_error(io::Error::other("fixture checkout failed")))
        },
    );
    assert!(reached.get());
    assert!(result.is_err());
    assert_eq!(fs::read_dir(fixture.path())?.count(), 0);
    Ok(())
}

#[test]
fn github_source_cancelled_checkout_discards_completed_stage() -> anyhow::Result<()> {
    let fixture = GitHubFixture::new()?;
    let cancelled = Cell::new(false);
    let result = acquire_github_snapshot(
        fixture.path(),
        GitHubSource::parse("github:example/skills")?,
        || cancelled.get(),
        |checkout, _, _| {
            write_skill(checkout).map_err(fixture_error)?;
            cancelled.set(true);
            Ok(())
        },
    );
    assert!(cancelled.get());
    assert!(result.is_err());
    assert_eq!(fs::read_dir(fixture.path())?.count(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn github_source_selection_refuses_link_to_sibling_directory() -> anyhow::Result<()> {
    let fixture = GitHubFixture::new()?;
    let outside = fixture.path().join("unselected");
    write_skill(&outside)?;
    let entered = Cell::new(false);
    let result = acquire_github_snapshot(
        fixture.path(),
        GitHubSource::parse("https://github.com/example/skills/tree/stable/docs")?,
        || false,
        |checkout, _, _| {
            fs::create_dir_all(checkout).map_err(fixture_error)?;
            std::os::unix::fs::symlink(&outside, checkout.join("docs")).map_err(fixture_error)?;
            entered.set(true);
            Ok(())
        },
    );
    assert!(entered.get());
    assert!(result.is_err());
    assert!(outside.join("SKILL.md").is_file());
    assert_eq!(fs::read_dir(fixture.path())?.count(), 1);
    Ok(())
}

fn read_fixture_zip(bytes: &[u8]) -> Result<Vec<ZipSkill>, DomainError> {
    read_zip(
        Cursor::new(bytes),
        None,
        false,
        ZipLimits {
            compressed_bytes: bytes.len() as u64,
            load_all_decoded_bytes: 0,
        },
    )
}

fn selected(bytes: &[u8]) -> anyhow::Result<String> {
    let snapshots = read_fixture_zip(bytes)?;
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
    let snapshots = read_fixture_zip(&archive)?;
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
    read_fixture_zip(bytes).expect_err("invalid ZIP must produce no selected snapshot")
}

#[test]
fn zip_checks_configured_input_ceiling_before_reading() -> anyhow::Result<()> {
    let bytes = include_bytes!("fixtures/zip/stored.zip");
    assert_eq!(read_fixture_zip(bytes)?.len(), 1);

    struct ObservedArchive<'a> {
        bytes: Cursor<&'a [u8]>,
        read_called: &'a Cell<bool>,
    }

    impl Read for ObservedArchive<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.read_called.set(true);
            self.bytes.read(buffer)
        }
    }

    impl Seek for ObservedArchive<'_> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(position)
        }
    }

    let read_called = Cell::new(false);
    let result = read_zip(
        ObservedArchive {
            bytes: Cursor::new(bytes.as_slice()),
            read_called: &read_called,
        },
        None,
        false,
        ZipLimits {
            compressed_bytes: bytes.len() as u64 - 1,
            load_all_decoded_bytes: 0,
        },
    );
    let error = result.expect_err("ZIP beyond the configured input ceiling must fail");
    assert_eq!(error.class(), DomainErrorClass::Validation);
    assert!(!read_called.get());
    Ok(())
}

#[test]
fn zip_load_all_enforces_one_decoded_budget_for_selected_skills() -> anyhow::Result<()> {
    let files = [
        (
            "alpha/SKILL.md",
            "---\nname: alpha\ndescription: Alpha fixture.\n---\nAlpha.\n",
        ),
        ("alpha/references/note.txt", "Alpha note.\n"),
        (
            "beta/SKILL.md",
            "---\nname: beta\ndescription: Beta fixture.\n---\nBeta.\n",
        ),
        ("beta/references/note.txt", "Beta note.\n"),
    ];
    let mut archive = ZipArchiveWriter::new(Vec::new());
    for (path, content) in files {
        let (mut entry, config) = archive
            .new_file(path)
            .compression_method(CompressionMethod::STORE)
            .start()?;
        let mut writer = config.wrap(&mut entry);
        writer.write_all(content.as_bytes())?;
        let (_, descriptor) = writer.finish()?;
        entry.finish(descriptor)?;
    }
    let archive = archive.finish()?;
    let decoded_bytes = files.iter().map(|(_, text)| text.len()).sum::<usize>();
    let load = |budget| {
        read_zip(
            Cursor::new(archive.as_slice()),
            None,
            true,
            ZipLimits {
                compressed_bytes: archive.len() as u64,
                load_all_decoded_bytes: budget,
            },
        )
    };
    let snapshots = load(decoded_bytes)?;
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].files["references/note.txt"], "Alpha note.\n");
    assert_eq!(snapshots[1].files["references/note.txt"], "Beta note.\n");

    let error =
        load(decoded_bytes - 1).expect_err("the combined decoded output exceeds the budget");
    assert_eq!(error.class(), DomainErrorClass::Validation);
    Ok(())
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
