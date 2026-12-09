use std::io::{Cursor, Read};

use super::{FRAME_LIMIT, FrameError, read_frame, read_reply, write_frame};

fn header(length: u64) -> Vec<u8> {
    length.to_be_bytes().to_vec()
}

#[test]
fn oversized_header_is_refused_before_any_body_byte() {
    for length in [FRAME_LIMIT + 1, u64::MAX] {
        let mut channel = Cursor::new([header(length), vec![0x5a; 64]].concat());
        assert!(matches!(
            read_frame(&mut channel),
            Err(FrameError::TooLarge)
        ));
        assert_eq!(channel.position(), 8, "no body byte may be read");
    }
}

#[test]
fn header_at_the_bound_reads_its_body_and_short_bodies_end_the_channel() {
    let mut whole = Cursor::new([header(3), b"abc".to_vec()].concat());
    assert_eq!(read_frame(&mut whole).ok().flatten(), Some(b"abc".to_vec()));

    let mut short = Cursor::new([header(FRAME_LIMIT), vec![1; 64]].concat());
    assert!(matches!(read_frame(&mut short), Ok(None)));
    assert_eq!(short.position(), 72, "a header at the bound is admitted");

    assert!(matches!(read_frame(&mut Cursor::new(vec![0; 3])), Ok(None)));
}

#[test]
fn write_frame_round_trips_and_refuses_an_oversized_body() {
    let mut wire = Vec::new();
    write_frame(&mut wire, b"{}").expect("write a frame");
    assert_eq!(
        read_frame(&mut Cursor::new(wire)).ok().flatten(),
        Some(b"{}".to_vec())
    );
    let oversized = vec![0_u8; usize::try_from(FRAME_LIMIT).unwrap() + 1];
    assert!(write_frame(&mut Vec::new(), &oversized).is_err());
}

#[test]
fn reply_reader_stops_at_the_bound() {
    let limit = usize::try_from(FRAME_LIMIT).unwrap();
    let mut at_bound = Cursor::new([vec![b'x'; limit], b"\nrest".to_vec()].concat());
    assert_eq!(
        read_reply(&mut at_bound).map(|line| line.len()).ok(),
        Some(limit)
    );

    let mut over = std::io::repeat(b'x').take(FRAME_LIMIT + 2);
    assert!(
        read_reply(&mut over).is_err(),
        "a reply over the bound is refused"
    );
    assert_eq!(
        over.limit(),
        1,
        "the reader stops at the first byte past the bound"
    );

    let mut line = Cursor::new(b"{\"Spawned\":{\"pid\":7}}\n".to_vec());
    assert_eq!(
        read_reply(&mut line).ok(),
        Some(b"{\"Spawned\":{\"pid\":7}}".to_vec())
    );
}
