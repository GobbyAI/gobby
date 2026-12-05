use std::collections::BTreeSet;
use std::io::{Read, Seek};

#[derive(Default)]
pub struct NativeFailureReceipts {
    _private: (),
}

impl NativeFailureReceipts {
    pub fn failed_native_outer_calls(
        &mut self,
        _reader: &mut (impl Read + Seek),
        _candidates: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        BTreeSet::new()
    }
}
