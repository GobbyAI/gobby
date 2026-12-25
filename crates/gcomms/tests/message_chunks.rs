//! Message splitting vectors. `fixtures/message_chunks.json` holds texts with the parts
//! Python's `chunk_message` (`src/gobby/communications/adapters/base.py`) made of them.

use std::num::NonZeroUsize;

use gobby_comms::message_chunks::chunk_message;
use serde::Deserialize;

#[derive(Deserialize)]
struct Case {
    content: String,
    limit: NonZeroUsize,
    chunks: Vec<String>,
}

#[test]
fn messages_split_where_python_splits_them() {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("fixtures/message_chunks.json")).expect("fixture");
    assert_eq!(cases.len(), 25);
    for case in cases {
        assert_eq!(
            chunk_message(&case.content, case.limit),
            case.chunks,
            "{:?} at {}",
            case.content,
            case.limit
        );
    }
}
