use std::io::{self, BufReader, Read, Write};

use super::gzip_seek::GzipReader;

pub fn decompress_archive(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<u64> {
    io::copy(&mut GzipReader::new(BufReader::new(reader)), writer)
}
