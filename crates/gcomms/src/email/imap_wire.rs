//! IMAP response framing seam.

pub(super) fn guard<R>(reader: R, _payload_cap: usize) -> R {
    reader
}
