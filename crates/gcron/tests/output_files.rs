#[cfg(windows)]
#[test]
fn native_windows_refuses_private_output_before_open() -> anyhow::Result<()> {
    use gobby_core::files_home::FilesHomeError;
    use gobby_cron::output_files::OutputFiles;

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("missing-cron-root");
    assert!(matches!(
        OutputFiles::hold(&root),
        Err(FilesHomeError::Unsupported)
    ));
    assert!(!root.exists());
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::io::{self, Cursor, Read};
    use std::os::unix::fs::{PermissionsExt, symlink};

    use anyhow::{Context, Result};
    use gobby_core::files_home::{FilesHome, Unlinked};
    use gobby_cron::output_files::OutputFiles;
    use uuid::Uuid;

    fn output_root() -> Result<(tempfile::TempDir, OutputFiles)> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let files = OutputFiles::new(FilesHome::hold(root.path())?);
        Ok((root, files))
    }

    #[test]
    fn retention_removes_only_the_expected_file() -> Result<()> {
        let (root, files) = output_root()?;
        let run = Uuid::new_v4();
        let output = files.capture(run, Cursor::new(b"owned bytes"));
        assert!(
            output.is_ok(),
            "capture must publish a private file: {output:?}"
        );
        let output = output?;
        let path = root.path().join(&output.facts.reference);
        assert_eq!(output.facts.reference, format!("cron/{run}/output.raw"));
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved)?;
        std::fs::write(&path, b"replacement")?;
        assert_eq!(
            files.unlink_if(run, output.facts.identity)?,
            Unlinked::Changed
        );
        assert_eq!(std::fs::read(path)?, b"replacement");
        assert_eq!(std::fs::read(moved)?, b"owned bytes");
        Ok(())
    }

    #[test]
    fn cleanup_recovers_after_commit_or_unlink_failure() -> Result<()> {
        let (root, files) = output_root()?;
        let outside = tempfile::tempdir()?;
        let run = Uuid::new_v4();
        let output = files.capture(run, Cursor::new(b"retained until cleanup"));
        assert!(
            output.is_ok(),
            "cleanup requires a published capture: {output:?}"
        );
        let output = output?;
        let path = root.path().join(&output.facts.reference);
        let directory = path.parent().context("run directory")?;
        let moved = directory.with_extension("moved");
        std::fs::rename(directory, &moved)?;
        std::fs::write(outside.path().join("output.raw"), b"outside")?;
        symlink(outside.path(), directory)?;
        assert!(files.unlink_if(run, output.facts.identity).is_err());
        assert_eq!(
            std::fs::read(outside.path().join("output.raw"))?,
            b"outside"
        );
        std::fs::remove_file(directory)?;
        std::fs::rename(moved, directory)?;
        assert_eq!(
            files.unlink_if(run, output.facts.identity)?,
            Unlinked::Removed
        );
        assert_eq!(
            files.unlink_if(run, output.facts.identity)?,
            Unlinked::Missing
        );
        assert!(!path.exists());
        Ok(())
    }

    struct BrokenStream;

    impl Read for BrokenStream {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("fixture pipe stopped"))
        }
    }

    #[test]
    fn publication_failure_preserves_partial_outcome() -> Result<()> {
        let (root, files) = output_root()?;
        let raw = b"provable prefix";
        let input = Cursor::new(raw).chain(BrokenStream);
        let output = files.capture(Uuid::new_v4(), input);
        assert!(
            output.is_ok(),
            "capture must keep the provable prefix: {output:?}"
        );
        let output = output?;
        assert_eq!(output.facts.bytes_seen, raw.len() as u64);
        assert_eq!(
            output
                .facts
                .input_error
                .context("partial stream must be reported as failed")?
                .to_string(),
            "fixture pipe stopped"
        );
        assert_eq!(
            std::fs::read(root.path().join(output.facts.reference))?,
            raw
        );
        Ok(())
    }

    #[test]
    fn inline_nul_expansion_counts_toward_the_decoded_budget() -> Result<()> {
        let (root, files) = output_root()?;
        let half = 524_288;
        let raw = vec![0; half * 2 / 3 + 1];
        let capture = files.capture(Uuid::new_v4(), raw.as_slice())?;

        assert!(
            capture.facts.truncated,
            "NUL replacement exceeds the inline budget"
        );
        assert_eq!(capture.facts.bytes_seen, raw.len() as u64);
        assert_eq!(capture.output, "\u{fffd}".repeat(2 * (half / 3)));
        assert_eq!(
            std::fs::read(root.path().join(capture.facts.reference))?,
            raw
        );
        Ok(())
    }
}
