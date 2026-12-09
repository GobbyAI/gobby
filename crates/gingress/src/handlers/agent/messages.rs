//! Pending inter-session message reservations.

use std::collections::BTreeSet;
use std::time::Instant;

#[derive(Debug, Eq, PartialEq)]
pub struct PendingMessageReservation {
    pub token: u64,
    pub message_ids: BTreeSet<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReservationError {
    Unavailable,
}

#[derive(Debug, Default)]
pub struct PendingMessageReservations;

impl PendingMessageReservations {
    pub fn reserve(
        &self,
        _session_id: &str,
        _message_ids: &[String],
        _now: Instant,
    ) -> Result<PendingMessageReservation, ReservationError> {
        Ok(PendingMessageReservation {
            token: 0,
            message_ids: BTreeSet::new(),
        })
    }

    pub fn release(
        &self,
        _session_id: &str,
        _reservation: &PendingMessageReservation,
        _message_ids: &[String],
    ) -> Result<(), ReservationError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
