use std::io::{self, Write};

use flate2::{Compression, write::GzEncoder};

use super::{PaxScope, TarCompletion, TarError, pax_records, read_gzip_tar};

#[test]
fn local_pax_ignores_binary_provenance_and_keeps_path_and_size() -> Result<(), TarError> {
    let body = b"12 path=abc\n28 com.apple.provenance=\0\xff\x80\n9 size=4\n";

    for scope in [PaxScope::Local, PaxScope::StrictLocal] {
        assert_eq!(pax_records(body, scope)?, (Some("abc".into()), Some(4)));
    }
    Ok(())
}

#[test]
fn local_pax_rejects_malformed_path_and_size_values() {
    for body in [b"9 path=\xff\n", b"9 size=\xff\n", b"9 size=x\n"] {
        assert!(matches!(
            pax_records(body, PaxScope::StrictLocal),
            Err(TarError::Malformed(_))
        ));
    }
}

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
