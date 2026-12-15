//! Observe bounded complete lines independently of the retained output cap.

use tokio::sync::oneshot;

use super::LinePredicate;

pub(in crate::child) struct LineTap {
    matches: LinePredicate,
    limit: usize,
    line: Vec<u8>,
    discarding: bool,
    notify: Option<oneshot::Sender<()>>,
}

impl LineTap {
    pub(super) fn new(matches: LinePredicate, limit: usize, notify: oneshot::Sender<()>) -> Self {
        Self {
            matches,
            limit,
            line: Vec::new(),
            discarding: false,
            notify: Some(notify),
        }
    }

    pub(in crate::child) fn observe(&mut self, chunk: &[u8]) {
        if self.notify.as_ref().is_none_or(oneshot::Sender::is_closed) {
            self.line = Vec::new();
            self.notify = None;
            return;
        }
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if !self.discarding {
                if part.len() > self.limit.saturating_sub(self.line.len()) {
                    self.line = Vec::new();
                    self.discarding = true;
                } else {
                    self.line.extend_from_slice(part);
                }
            }
            if part.last() == Some(&b'\n') {
                if !self.discarding && (self.matches)(&self.line) {
                    self.line = Vec::new();
                    if let Some(notify) = self.notify.take() {
                        let _ = notify.send(());
                    }
                    return;
                }
                self.line.clear();
                self.discarding = false;
            }
        }
    }
}
