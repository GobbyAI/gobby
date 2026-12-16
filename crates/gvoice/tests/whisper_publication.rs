use std::fs;
use std::io::{self, Read};

use gobby_voice::stt::artifact::publish_artifact;

const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn replaces_existing_destination_with_verified_bytes() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let destination = directory.path().join("model.bin");
    fs::write(&destination, b"previous")?;

    publish_artifact(b"abc".as_slice(), &destination, ABC_SHA256)?;

    assert_eq!(fs::read(&destination)?, b"abc");
    assert_eq!(directory.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
fn keeps_existing_destination_on_digest_mismatch() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let destination = directory.path().join("model.bin");
    fs::write(&destination, b"previous")?;

    let error = publish_artifact(b"abd".as_slice(), &destination, ABC_SHA256)
        .expect_err("digest mismatch must be reported");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&destination)?, b"previous");
    assert_eq!(directory.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
fn keeps_existing_destination_on_reader_error() -> io::Result<()> {
    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }

    let directory = tempfile::tempdir()?;
    let destination = directory.path().join("model.bin");
    fs::write(&destination, b"previous")?;
    let reader = b"abc".as_slice().chain(FailingReader);

    let error = publish_artifact(reader, &destination, ABC_SHA256)
        .expect_err("reader error must be propagated");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(fs::read(&destination)?, b"previous");
    assert_eq!(directory.path().read_dir()?.count(), 1);
    Ok(())
}
