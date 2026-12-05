use std::io::{Read, Seek};

pub fn read_current_user_prompt(_reader: &mut (impl Read + Seek)) -> Option<String> {
    None
}
