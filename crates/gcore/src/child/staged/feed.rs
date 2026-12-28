use std::fs::File;
use std::io::Write;

use super::super::cleanup::Streams;
use super::{InputCompletion, StageRest};

impl Streams {
    /// Write the first chunk and optionally wait for release before writing the rest.
    pub(super) fn feed(
        mut input: File,
        bytes: Vec<u8>,
        rest: Option<StageRest>,
        completion: Option<InputCompletion>,
    ) {
        let _ = std::thread::Builder::new()
            .name("child-stdin".into())
            .spawn(move || {
                let result = input.write_all(&bytes);
                if result.is_ok()
                    && let Some(rest) = rest
                    && rest.release.blocking_recv().is_ok()
                {
                    let _ = input.write_all(&rest.bytes);
                }
                drop(input);
                if let Some(completion) = completion {
                    let _ = completion.send(result.map_err(|error| error.kind()));
                }
            });
    }
}
