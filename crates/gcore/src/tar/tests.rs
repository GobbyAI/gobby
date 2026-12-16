use std::io::{self, Write};

use flate2::{Compression, write::GzEncoder};

use super::{TarCompletion, TarError, read_gzip_tar};

#[test]
fn bounded_tar_counts_decoded_padding_after_the_terminator() -> io::Result<()> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&[0; 1536])?;
    let compressed = encoder.finish()?;
    for (decoded_limit, accepted) in [(1536, true), (1535, false)] {
        let result = read_gzip_tar::<TarError>(
            compressed.as_slice(),
            TarCompletion::Bounded { decoded_limit },
            |_, _| unreachable!("zero blocks contain no members"),
        );
        if accepted {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(matches!(result, Err(TarError::DecodedLimit)), "{result:?}");
        }
    }
    Ok(())
}
