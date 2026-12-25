//! Bound IMAP control lines and literals before giving them to the protocol decoder.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader, ReadBuf};

/// Bound greeting, authentication, search and fetch framing independently of mail bytes.
const IMAP_CONTROL_BYTE_BUDGET: usize = 1024 * 1024;

pub(super) struct PayloadBudget {
    remaining: AtomicUsize,
    fetching: AtomicBool,
    rejected: AtomicBool,
}

impl PayloadBudget {
    pub(super) fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            remaining: AtomicUsize::new(cap),
            fetching: AtomicBool::new(false),
            rejected: AtomicBool::new(false),
        })
    }

    pub(super) fn remaining(&self) -> usize {
        self.remaining.load(Relaxed)
    }

    pub(super) fn fetching(&self, enabled: bool) {
        self.fetching.store(enabled, Relaxed);
    }

    pub(super) fn rejected(&self) -> bool {
        self.rejected.load(Relaxed)
    }

    fn admit(&self, size: usize) -> bool {
        self.fetching.load(Relaxed) && size <= self.remaining()
    }

    pub(super) fn charge_quoted(&self, size: usize) -> io::Result<()> {
        if !self.admit(size) {
            return Err(self.reject());
        }
        self.remaining.fetch_sub(size, Relaxed);
        Ok(())
    }

    fn reject(&self) -> io::Error {
        self.rejected.store(true, Relaxed);
        io::Error::new(io::ErrorKind::InvalidData, "invalid IMAP response framing")
    }
}

pub(super) struct Guard<R> {
    stream: BufReader<R>,
    payload: Arc<PayloadBudget>,
    control_left: usize,
    line: Vec<u8>,
    line_offset: usize,
    line_ready: bool,
    literal_left: usize,
}

impl<R: AsyncRead> Guard<R> {
    pub(super) fn new(stream: R, payload: Arc<PayloadBudget>) -> Self {
        Self {
            stream: BufReader::new(stream),
            payload,
            control_left: IMAP_CONTROL_BYTE_BUDGET,
            line: Vec::new(),
            line_offset: 0,
            line_ready: false,
            literal_left: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Guard<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.payload.rejected() {
            return Poll::Ready(Err(this.payload.reject()));
        }
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.line_ready {
                let count = out.remaining().min(this.line.len() - this.line_offset);
                out.put_slice(&this.line[this.line_offset..this.line_offset + count]);
                this.line_offset += count;
                if this.line_offset == this.line.len() {
                    this.line_ready = false;
                    this.line_offset = 0;
                    this.line.clear();
                }
                return Poll::Ready(Ok(()));
            }

            if this.literal_left != 0 {
                let bytes = ready!(Pin::new(&mut this.stream).poll_fill_buf(cx))?;
                let count = bytes.len().min(out.remaining()).min(this.literal_left);
                if count == 0 {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                out.put_slice(&bytes[..count]);
                Pin::new(&mut this.stream).consume(count);
                this.literal_left -= count;
                this.payload.remaining.fetch_sub(count, Relaxed);
                return Poll::Ready(Ok(()));
            }

            let bytes = ready!(Pin::new(&mut this.stream).poll_fill_buf(cx))?;
            if bytes.is_empty() {
                return if this.line.is_empty() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
                };
            }
            let newline = bytes.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(bytes.len(), |index| index + 1);
            let Some(remaining) = this.control_left.checked_sub(count) else {
                return Poll::Ready(Err(this.payload.reject()));
            };
            this.control_left = remaining;
            this.line.extend_from_slice(&bytes[..count]);
            Pin::new(&mut this.stream).consume(count);
            if newline.is_none() {
                continue;
            }

            let Some(line) = this.line.strip_suffix(b"\r\n") else {
                return Poll::Ready(Err(this.payload.reject()));
            };
            match announced_literal(line) {
                Ok(Some(size)) if this.payload.admit(size) => this.literal_left = size,
                Ok(None) => {}
                _ => return Poll::Ready(Err(this.payload.reject())),
            }
            this.line_ready = true;
        }
    }
}

fn announced_literal(line: &[u8]) -> Result<Option<usize>, ()> {
    let Some(prefix) = line.strip_suffix(b"}") else {
        return Ok(None);
    };
    let Some(index) = prefix.iter().rposition(|&byte| byte == b'{') else {
        return Ok(None);
    };
    let length = &prefix[index + 1..];
    let length = length.strip_suffix(b"+").unwrap_or(length);
    if length.is_empty() || !length.iter().all(u8::is_ascii_digit) {
        return Err(());
    }
    std::str::from_utf8(length)
        .map_err(|_| ())?
        .parse()
        .map(Some)
        .map_err(|_| ())
}

impl<R: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Guard<R> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.get_mut().stream.get_mut()).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.get_mut().stream.get_mut()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.get_mut().stream.get_mut()).poll_shutdown(cx)
    }
}

#[cfg(test)]
pub(super) fn guard<R: AsyncRead>(reader: R, cap: usize) -> Guard<R> {
    let budget = PayloadBudget::new(cap);
    budget.fetching(true);
    Guard::new(reader, budget)
}
