//! The transcript backup the processing step binds: its source is opened only inside the
//! transcript folders, through its held folder and never through a link.

use std::fs;

use anyhow::Result;
use gobby_sessions::transcript_restore::{backup_confined_transcript, stage_confined_backup};

const TEXT: &str = "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n";

#[test]
fn a_confined_backup_archives_only_inside_the_transcript_folders() -> Result<()> {
    let base = tempfile::tempdir()?;
    let root = base.path().join("transcripts");
    let outside = base.path().join("outside");
    let archive = base.path().join("archive");
    for folder in [&root, &outside, &archive] {
        fs::create_dir(folder)?;
    }
    let inside = root.join("inside.jsonl");
    fs::write(&inside, TEXT)?;
    let stray = outside.join("stray.jsonl");
    fs::write(&stray, TEXT)?;
    let roots = [root.clone()];

    assert_eq!(
        backup_confined_transcript("inside", &inside, &roots, &archive),
        Some(archive.join("inside.jsonl.gz")),
        "a transcript inside a root is archived"
    );
    assert_eq!(
        backup_confined_transcript("stray", &stray, &roots, &archive),
        None,
        "a transcript outside every root is not"
    );
    assert!(!archive.join("stray.jsonl.gz").exists());
    assert_eq!(
        backup_confined_transcript("missing", &root.join("missing.jsonl"), &roots, &archive),
        None,
        "a missing transcript is skipped"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_confined_backup_refuses_a_linked_folder_or_file() -> Result<()> {
    use std::os::unix::fs::symlink;

    let base = tempfile::tempdir()?;
    let root = base.path().join("transcripts");
    let outside = base.path().join("outside");
    let archive = base.path().join("archive");
    for folder in [&root, &outside, &archive] {
        fs::create_dir(folder)?;
    }
    let stray = outside.join("stray.jsonl");
    fs::write(&stray, TEXT)?;
    symlink(&outside, root.join("linked"))?;
    symlink(&stray, root.join("link.jsonl"))?;
    let roots = [root.clone()];

    assert_eq!(
        backup_confined_transcript(
            "through-folder",
            &root.join("linked").join("stray.jsonl"),
            &roots,
            &archive
        ),
        None,
        "a folder link out of the root is refused"
    );
    assert_eq!(
        backup_confined_transcript("through-file", &root.join("link.jsonl"), &roots, &archive),
        None,
        "a file link out of the root is refused"
    );
    assert_eq!(
        fs::read_dir(&archive)?.count(),
        0,
        "nothing is published for a refused source"
    );
    Ok(())
}

/// Staging only writes a hidden file: the archive appears when the stage is published, and a
/// stage dropped unpublished, as a cancelled caller drops it, leaves nothing behind.
#[test]
fn a_staged_backup_publishes_nothing_until_it_is_published() -> Result<()> {
    let base = tempfile::tempdir()?;
    let root = base.path().join("transcripts");
    let archive = base.path().join("archive");
    for folder in [&root, &archive] {
        fs::create_dir(folder)?;
    }
    let inside = root.join("inside.jsonl");
    fs::write(&inside, TEXT)?;
    let roots = [root.clone()];
    let published = archive.join("inside.jsonl.gz");

    let staged = stage_confined_backup("inside", &inside, &roots, &archive)
        .ok_or_else(|| anyhow::anyhow!("a transcript inside a root is staged"))?;
    assert!(!published.exists(), "staging publishes no archive");
    drop(staged);
    assert_eq!(
        fs::read_dir(&archive)?.count(),
        0,
        "a stage dropped unpublished leaves nothing behind"
    );

    let staged = stage_confined_backup("inside", &inside, &roots, &archive)
        .ok_or_else(|| anyhow::anyhow!("a transcript inside a root is staged again"))?;
    assert_eq!(
        staged.publish(),
        Some(published.clone()),
        "publishing names the archive"
    );
    assert!(published.exists(), "the published archive is in place");
    Ok(())
}
