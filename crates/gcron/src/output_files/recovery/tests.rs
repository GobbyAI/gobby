use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use anyhow::{Context, Result};
use tempfile::TempDir;

use super::{FilesHomeError, InterruptedCapture, OutputFiles, Uuid, receipt_path};

fn captured_output() -> Result<(TempDir, OutputFiles, Uuid)> {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let files = OutputFiles::hold(root.path())?;
    let run = Uuid::new_v4();
    files.capture(run, b"original output".as_slice())?;
    Ok((root, files, run))
}

#[test]
fn legacy_receipt_bytes_and_recovery() -> Result<()> {
    let (root, files, run) = captured_output()?;
    let raw = root.path().join(format!("cron/{run}/output.raw"));
    let metadata = raw.metadata()?;
    let mut expected = run.as_bytes().to_vec();
    expected.extend(metadata.dev().to_be_bytes());
    expected.extend(metadata.ino().to_be_bytes());
    let receipt = root.path().join(receipt_path(run)?.as_str());

    assert_eq!(fs::read(receipt)?, expected);
    assert!(matches!(
        files.interrupted_capture(run)?,
        InterruptedCapture::Published
    ));
    Ok(())
}

#[test]
fn nonconforming_receipts_are_invalid_data() -> Result<()> {
    let (root, files, run) = captured_output()?;
    let receipt = root.path().join(receipt_path(run)?.as_str());
    let legacy = fs::read(&receipt)?;
    let mut oversized = legacy.clone();
    oversized.push(0);
    let mut wrong_run = legacy.clone();
    wrong_run[0] ^= 1;

    for (case, bytes) in [
        ("short", &legacy[..31]),
        ("oversized", oversized.as_slice()),
        ("foreign format", &[b'X'; 44]),
        ("wrong run", wrong_run.as_slice()),
    ] {
        fs::write(&receipt, bytes)?;
        assert!(
            matches!(files.interrupted_capture(run), Err(FilesHomeError::Io(error))
                if error.kind() == io::ErrorKind::InvalidData),
            "{case} receipt must be invalid data before comparing identity"
        );
    }
    assert_eq!(
        fs::read(root.path().join(format!("cron/{run}/output.raw")))?,
        b"original output"
    );
    Ok(())
}

#[test]
fn receipt_recovery_refuses_unproven_identity() -> Result<()> {
    let (root, files, run) = captured_output()?;
    let raw = root.path().join(format!("cron/{run}/output.raw"));
    let previous_raw = raw.with_extension("old");
    fs::rename(&raw, &previous_raw)?;
    fs::write(&raw, b"foreign output")?;
    assert!(matches!(
        files.interrupted_capture(run)?,
        InterruptedCapture::Unproven
    ));

    let receipt_path = root.path().join(receipt_path(run)?.as_str());
    files.remove_receipt(files.read_receipt(run)?.context("original receipt")?)?;
    assert_eq!(fs::read(&raw)?, b"foreign output");
    assert!(receipt_path.is_file());

    fs::remove_file(&raw)?;
    symlink(&previous_raw, &raw)?;
    assert!(matches!(
        files.interrupted_capture(run),
        Err(FilesHomeError::Symlink)
    ));
    assert_eq!(fs::read(&previous_raw)?, b"original output");

    fs::remove_file(&raw)?;
    fs::rename(&previous_raw, &raw)?;
    let admitted_receipt = files.read_receipt(run)?.context("admitted receipt")?;
    let previous_receipt = receipt_path.with_extension("old");
    fs::rename(&receipt_path, previous_receipt)?;
    fs::write(&receipt_path, b"foreign receipt")?;
    files.remove_receipt(admitted_receipt)?;
    assert!(!raw.exists());
    assert_eq!(fs::read(receipt_path)?, b"foreign receipt");
    Ok(())
}
