use std::io::{self, Read};

use gobby_voice::stt::artifact::verify_sha256;

const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn matches_complete_bytes_across_partial_reads() -> io::Result<()> {
    let reader = b"a".as_slice().chain(b"bc".as_slice());
    assert!(verify_sha256(reader, ABC_SHA256)?);
    Ok(())
}

#[test]
fn refuses_changed_or_trailing_bytes() -> io::Result<()> {
    assert!(!verify_sha256(&b"abd"[..], ABC_SHA256)?);
    assert!(!verify_sha256(&b"abc\0"[..], ABC_SHA256)?);
    Ok(())
}

#[test]
fn propagates_a_read_error_after_the_matching_prefix() {
    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("artifact reader failed"))
        }
    }

    let reader = b"abc".as_slice().chain(FailingReader);
    let error = verify_sha256(reader, ABC_SHA256).expect_err("read error must propagate");
    assert_eq!(error.to_string(), "artifact reader failed");
}
