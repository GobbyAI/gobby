//! The per-turn interrupt observer, in the call shape of Python's
//! `turn_interrupt_initiated` (sessions/transcript_interrupt.py:186). Dormant: until an
//! owner binds it, [`Unbound`] answers with
//! [`MirrorError::SeamUnavailable`](crate::transcript_mirror::MirrorError::SeamUnavailable).

use std::path::Path;

pub use crate::transcript_mirror::Unbound;
use crate::transcript_mirror::{Effect, unavailable};

/// The per-turn interrupt fact derived from a provider transcript. A source other than
/// `claude` or `codex`, or none, observes `false`. The caller passes only a transcript
/// path it has validated, or none; the observer reads that path as given and never
/// resolves one itself.
pub trait TurnInterruptObserver: Send + Sync {
    fn turn_interrupt_initiated<'a>(
        &'a self,
        source: Option<&'a str>,
        transcript_path: Option<&'a Path>,
    ) -> Effect<'a, bool>;
}

impl TurnInterruptObserver for Unbound {
    fn turn_interrupt_initiated<'a>(
        &'a self,
        _source: Option<&'a str>,
        _transcript_path: Option<&'a Path>,
    ) -> Effect<'a, bool> {
        unavailable()
    }
}
