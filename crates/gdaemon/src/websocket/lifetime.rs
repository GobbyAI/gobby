//! The credential an admitted public socket was opened with.

/// What a connection keeps of its credential. It never leaves this process.
#[cfg_attr(not(test), expect(dead_code))]
#[derive(Debug)]
pub(super) struct Record {
    pub(super) digest: String,
}

#[cfg(test)]
mod tests {
    use super::Record;

    #[test]
    fn debug_output_holds_no_digest() {
        let record = Record {
            digest: "fixture-digest".into(),
        };
        let text = format!("{record:?} {record:#?}");
        assert!(!text.contains("fixture-digest"));
    }
}
