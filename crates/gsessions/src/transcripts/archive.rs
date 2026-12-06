use std::io::{self, Read, Write};

pub fn decompress_archive(_reader: &mut impl Read, _writer: &mut impl Write) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}
