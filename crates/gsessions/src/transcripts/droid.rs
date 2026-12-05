use std::io::{Read, Seek};

pub fn droid_transcript_has_tool_id(_reader: &mut (impl Read + Seek), _tool_id: &str) -> bool {
    false
}

pub fn droid_transcript_confirms_turn_cancellation(
    _reader: &mut (impl Read + Seek),
    _provider_turn_key: Option<&str>,
    _notification_message_id: Option<&str>,
) -> bool {
    false
}
