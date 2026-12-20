//! Inbound email state seam.

pub(super) struct RejectionDiagnostics;

impl RejectionDiagnostics {
    pub(super) fn new() -> Self {
        Self
    }

    pub(super) fn record(&mut self, _uidvalidity: u32, _uid: u32) -> bool {
        false
    }

    pub(super) fn retained(&self) -> usize {
        0
    }
}
