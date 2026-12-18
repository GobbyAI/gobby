use std::fs;
use std::io::{self, Read};

use gobby_voice::stt::artifact::publish_byte_response;
use reqwest::StatusCode;

const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

struct UnreadableBody;

impl Read for UnreadableBody {
    fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
        panic!("a refused response must not read the body");
    }
}

#[test]
fn complete_matching_response_replaces_cache_entry() -> io::Result<()> {
    let cache = tempfile::tempdir()?;
    let destination = cache.path().join("model.bin");
    fs::write(&destination, b"old")?;

    publish_byte_response(StatusCode::OK, &b"abc"[..], &destination, ABC_SHA256)?;

    assert_eq!(fs::read(destination)?, b"abc");
    assert_eq!(fs::read_dir(cache.path())?.count(), 1);
    Ok(())
}

#[test]
fn complete_mismatched_response_preserves_cache_entry() -> io::Result<()> {
    let cache = tempfile::tempdir()?;
    let destination = cache.path().join("model.bin");
    fs::write(&destination, b"old")?;

    let error = publish_byte_response(StatusCode::OK, &b"abd"[..], &destination, ABC_SHA256)
        .expect_err("mismatched bytes must be refused");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(destination)?, b"old");
    assert_eq!(fs::read_dir(cache.path())?.count(), 1);
    Ok(())
}

#[test]
fn refuses_other_statuses_before_body_or_destination_access() -> io::Result<()> {
    let cache = tempfile::tempdir()?;
    let destination = cache.path().join("missing-parent").join("model.bin");
    for status in [
        StatusCode::PARTIAL_CONTENT,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::NOT_MODIFIED,
        StatusCode::NOT_FOUND,
    ] {
        let error = publish_byte_response(status, UnreadableBody, &destination, ABC_SHA256)
            .expect_err("only a complete response can be published");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{status}");
    }
    assert_eq!(fs::read_dir(cache.path())?.count(), 0);
    Ok(())
}
