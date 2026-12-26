#[cfg(unix)]
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use gobby_core::files_home::{Cancel, Durability};
use gobby_core::files_home::{FilesHome, FilesHomeError, Identity, RelPath, Unlinked};
use uuid::Uuid;

mod recovery;

pub(crate) use recovery::{InterruptedCapture, remove_outputs};

#[cfg(unix)]
const HALF_OUTPUT: usize = 524_288;
#[cfg(unix)]
pub(crate) const INLINE_OUTPUT: usize = 2 * HALF_OUTPUT;

#[cfg(unix)]
pub(crate) fn bounded_inline_text(text: String) -> String {
    if text.len() <= INLINE_OUTPUT && !text.contains('\0') {
        return text;
    }
    let mut inline = InlineOutput::default();
    inline.push_text(&text);
    inline.finish()
}

#[derive(Debug)]
pub struct CapturedOutput {
    pub facts: CaptureFacts,
    pub output: String,
}

#[derive(Clone, Debug)]
pub struct CaptureFacts {
    pub(crate) run_id: Uuid,
    pub reference: String,
    pub identity: Identity,
    pub bytes_seen: u64,
    pub truncated: bool,
    pub input_error: Option<Arc<io::Error>>,
    #[cfg(unix)]
    pub(crate) decoded_chars: u64,
}

#[derive(Clone)]
pub struct OutputFiles(Arc<FilesHome>);

impl OutputFiles {
    pub fn new(home: FilesHome) -> Self {
        Self(Arc::new(home))
    }

    /// Hold the private output root before any action can open or publish a file.
    pub fn hold(root: &Path) -> Result<Self, FilesHomeError> {
        Self::require_receipt_support()?;
        FilesHome::hold(root).map(Self::new)
    }

    pub(crate) fn require_receipt_support() -> Result<(), FilesHomeError> {
        if cfg!(unix) {
            Ok(())
        } else {
            Err(FilesHomeError::Unsupported)
        }
    }

    #[cfg(unix)]
    pub fn capture(
        &self,
        run_id: Uuid,
        source: impl Read,
    ) -> Result<CapturedOutput, FilesHomeError> {
        let directory = RelPath::new(&format!("cron/{run_id}"))?;
        let path = output_path(run_id)?;
        self.0.ensure_dir(&directory)?;
        let mut reader = CaptureReader {
            source,
            inline: InlineOutput::default(),
            bytes_seen: 0,
            input_error: None,
        };
        // Shell output has no byte cap on disk. Its decoded inline representation is bounded.
        let published = self.0.write_stream_before_publish(
            &path,
            &mut reader,
            u64::MAX,
            &Cancel::new(),
            |identity| self.write_receipt(run_id, identity),
        )?;
        if published.durability != Durability::Complete {
            return Err(
                io::Error::other("cron output publication could not be made durable").into(),
            );
        }
        let decoded_chars = reader.inline.decoded_chars;
        let truncated = reader.inline.tail.is_some();
        Ok(CapturedOutput {
            facts: CaptureFacts {
                run_id,
                reference: path.as_str().to_owned(),
                identity: published.identity,
                bytes_seen: reader.bytes_seen,
                truncated,
                input_error: reader.input_error.map(Arc::new),
                decoded_chars,
            },
            output: reader.inline.finish(),
        })
    }

    #[cfg(not(unix))]
    pub fn capture(
        &self,
        _run_id: Uuid,
        _source: impl Read,
    ) -> Result<CapturedOutput, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    #[cfg(unix)]
    pub(crate) fn open_capture(
        &self,
        capture: &CaptureFacts,
    ) -> Result<gobby_core::files_home::Admitted<std::fs::File>, FilesHomeError> {
        self.open_published(
            capture.run_id,
            &capture.reference,
            capture.identity,
            capture.bytes_seen,
        )
    }

    pub(crate) fn open_published(
        &self,
        run: Uuid,
        reference: &str,
        identity: Identity,
        bytes_seen: u64,
    ) -> Result<gobby_core::files_home::Admitted<std::fs::File>, FilesHomeError> {
        let path = output_path(run)?;
        if path.as_str() != reference {
            return Err(io::Error::other("cron output locator does not belong to the run").into());
        }
        let file = self.0.open_read(&path)?;
        if file.identity() != identity || file.len() != bytes_seen {
            return Err(io::Error::other("cron output changed after publication").into());
        }
        Ok(file)
    }

    pub(crate) fn read_range(
        &self,
        file: &gobby_core::files_home::Admitted<std::fs::File>,
        range: std::ops::Range<u64>,
        out: &mut impl io::Write,
    ) -> Result<u64, FilesHomeError> {
        self.0.read_range(file, range, out)
    }

    pub fn unlink_if(&self, run_id: Uuid, expected: Identity) -> Result<Unlinked, FilesHomeError> {
        Self::require_receipt_support()?;
        self.0.unlink_if(&output_path(run_id)?, expected)
    }
}

fn output_path(run_id: Uuid) -> Result<RelPath, FilesHomeError> {
    RelPath::new(&format!("cron/{run_id}/output.raw"))
}

#[cfg(unix)]
struct CaptureReader<R> {
    source: R,
    inline: InlineOutput,
    bytes_seen: u64,
    input_error: Option<io::Error>,
}

#[cfg(unix)]
impl<R: Read> Read for CaptureReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.source.read(buffer) {
            Ok(0) => {
                self.inline.end_input();
                Ok(0)
            }
            Ok(read) => {
                self.bytes_seen += read as u64;
                self.inline.push_bytes(&buffer[..read]);
                Ok(read)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => {
                // EOF at the file boundary publishes the provable prefix. The action still
                // fails explicitly and must never present the result as a complete capture.
                self.inline.end_input();
                self.input_error = Some(error);
                Ok(0)
            }
        }
    }
}

#[cfg(unix)]
#[derive(Default)]
struct InlineOutput {
    text: String,
    tail: Option<VecDeque<u8>>,
    carry: [u8; 4],
    carried: usize,
    decoded_chars: u64,
}

#[cfg(unix)]
impl InlineOutput {
    fn push_bytes(&mut self, mut bytes: &[u8]) {
        if self.carried != 0 {
            let previous = self.carried;
            let take = (4 - previous).min(bytes.len());
            let mut joined = self.carry;
            joined[previous..previous + take].copy_from_slice(&bytes[..take]);
            // Only decode the previously incomplete prefix here. The remaining bytes go
            // through the normal decoder, including a fresh incomplete final sequence.
            match std::str::from_utf8(&joined[..previous + take]) {
                Ok(text) => {
                    self.carried = 0;
                    self.push_text(text);
                    bytes = &bytes[take..];
                }
                Err(error) if error.valid_up_to() != 0 => {
                    let valid = error.valid_up_to();
                    self.carried = 0;
                    self.push_text(std::str::from_utf8(&joined[..valid]).expect("valid prefix"));
                    bytes = &bytes[valid - previous..];
                }
                Err(error) => match error.error_len() {
                    Some(invalid) => {
                        self.carried = 0;
                        self.push_text("\u{fffd}");
                        bytes = &bytes[invalid - previous..];
                    }
                    None => {
                        self.carry = joined;
                        self.carried = previous + take;
                        return;
                    }
                },
            }
        }
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.push_text(text);
                    break;
                }
                Err(error) => {
                    let (valid, rest) = bytes.split_at(error.valid_up_to());
                    self.push_text(std::str::from_utf8(valid).expect("valid prefix"));
                    match error.error_len() {
                        Some(invalid) => {
                            self.push_text("\u{fffd}");
                            bytes = &rest[invalid..];
                        }
                        None => {
                            self.carry[..rest.len()].copy_from_slice(rest);
                            self.carried = rest.len();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn push_text(&mut self, text: &str) {
        self.decoded_chars += text.chars().count() as u64;
        // PostgreSQL TEXT rejects NUL. The raw file is written from the original input.
        for part in text.split_inclusive('\0') {
            if let Some(before_nul) = part.strip_suffix('\0') {
                self.retain_text(before_nul);
                self.retain_text("\u{fffd}");
            } else {
                self.retain_text(part);
            }
        }
    }

    fn retain_text(&mut self, text: &str) {
        if let Some(tail) = &mut self.tail {
            push_tail(tail, text);
            return;
        }
        if text.len() <= INLINE_OUTPUT - self.text.len() {
            self.text.push_str(text);
            return;
        }
        let prefix = if self.text.len() >= HALF_OUTPUT {
            floor_char_boundary(&self.text, HALF_OUTPUT)
        } else {
            let take = floor_char_boundary(text, HALF_OUTPUT - self.text.len());
            self.text.push_str(&text[..take]);
            let mut tail = VecDeque::with_capacity(HALF_OUTPUT);
            push_tail(&mut tail, &text[take..]);
            self.tail = Some(tail);
            return;
        };
        let mut tail = VecDeque::with_capacity(HALF_OUTPUT);
        push_tail(&mut tail, &self.text[prefix..]);
        self.text.truncate(prefix);
        push_tail(&mut tail, text);
        self.tail = Some(tail);
    }

    fn end_input(&mut self) {
        if std::mem::take(&mut self.carried) != 0 {
            self.push_text("\u{fffd}");
        }
    }

    fn finish(mut self) -> String {
        if let Some(mut tail) = self.tail {
            let suffix = std::str::from_utf8(tail.make_contiguous()).expect("UTF-8 tail");
            self.text.push_str(suffix);
        }
        self.text
    }
}

#[cfg(unix)]
fn push_tail(tail: &mut VecDeque<u8>, text: &str) {
    if text.len() >= HALF_OUTPUT {
        tail.clear();
        let suffix = text.len() - HALF_OUTPUT;
        let suffix = (suffix..=text.len())
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(text.len());
        tail.extend(&text.as_bytes()[suffix..]);
    } else {
        let excess = (tail.len() + text.len()).saturating_sub(HALF_OUTPUT);
        tail.drain(..excess);
        while tail.front().is_some_and(|byte| byte & 0xc0 == 0x80) {
            tail.pop_front();
        }
        tail.extend(text.as_bytes());
    }
}

#[cfg(unix)]
fn floor_char_boundary(text: &str, index: usize) -> usize {
    (0..=index)
        .rev()
        .find(|offset| text.is_char_boundary(*offset))
        .unwrap_or(0)
}
