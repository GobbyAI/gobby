use std::io::{self, Read, Write};

use gobby_voice::stt::artifact::verify_installed_artifact;

const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn returns_verified_handle_rewound() -> io::Result<()> {
    let mut file = tempfile::tempfile()?;
    file.write_all(b"abc")?;

    let mut verified = verify_installed_artifact(file, ABC_SHA256)?;

    let mut bytes = Vec::new();
    verified.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"abc");
    Ok(())
}

#[test]
fn refuses_mismatched_digest() -> io::Result<()> {
    let mut file = tempfile::tempfile()?;
    file.write_all(b"abd")?;

    let error = verify_installed_artifact(file, ABC_SHA256).expect_err("digest must match");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[cfg(unix)]
#[test]
fn refuses_directory_descriptor() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let file = std::fs::File::open(directory.path())?;

    let error = verify_installed_artifact(file, ABC_SHA256).expect_err("must be a regular file");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}
