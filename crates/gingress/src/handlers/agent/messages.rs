//! Pending inter-session message reservations.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The receipt redelivery grace period (also the reservation lifetime).
const RESERVATION_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Eq, PartialEq)]
pub struct PendingMessageReservation {
    pub token: u64,
    pub message_ids: BTreeSet<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReservationError {
    Unavailable,
}

impl fmt::Display for ReservationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("pending message reservations unavailable")
    }
}

impl std::error::Error for ReservationError {}

#[derive(Debug)]
struct Grant {
    expires_at: Option<Instant>,
    token: u64,
}

#[derive(Debug, Default)]
struct ReservationState {
    next_token: u64,
    by_session: HashMap<String, HashMap<String, Grant>>,
}

/// One process-owned reservation book, shared by all hook readers.
#[derive(Debug, Default)]
pub struct PendingMessageReservations {
    state: Mutex<ReservationState>,
}

impl PendingMessageReservations {
    #[cfg(any(test, feature = "test-support"))]
    pub fn poison_for_test(&self) {
        let _ = std::panic::catch_unwind(|| {
            let _guard = self.state.lock().expect("reservation book starts healthy");
            panic!("poison reservation book for test");
        });
    }

    pub fn reserve(
        &self,
        session_id: &str,
        message_ids: &[String],
        now: Instant,
    ) -> Result<PendingMessageReservation, ReservationError> {
        let expires_at = now
            .checked_add(RESERVATION_TTL)
            .ok_or(ReservationError::Unavailable)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ReservationError::Unavailable)?;
        let token = state
            .next_token
            .checked_add(1)
            .ok_or(ReservationError::Unavailable)?;
        state.next_token = token;
        let held = state.by_session.entry(session_id.to_owned()).or_default();
        held.retain(|_, grant| grant.expires_at.is_none_or(|expires| expires > now));
        let mut granted = BTreeSet::new();
        for id in message_ids {
            if let std::collections::hash_map::Entry::Vacant(entry) = held.entry(id.clone()) {
                entry.insert(Grant {
                    expires_at: Some(expires_at),
                    token,
                });
                granted.insert(id.clone());
            }
        }
        if held.is_empty() {
            state.by_session.remove(session_id);
        }
        Ok(PendingMessageReservation {
            token,
            message_ids: granted,
        })
    }

    /// Keep a complete selection exclusive while its receipt is being prepared.
    /// The caller releases it on failure and restores its expiry on success.
    pub fn pin(
        &self,
        session_id: &str,
        reservation: &PendingMessageReservation,
        message_ids: &[String],
        now: Instant,
    ) -> Result<bool, ReservationError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ReservationError::Unavailable)?;
        let Some(held) = state.by_session.get_mut(session_id) else {
            return Ok(false);
        };
        if !message_ids.iter().all(|id| {
            held.get(id).is_some_and(|grant| {
                grant.token == reservation.token
                    && grant.expires_at.is_some_and(|expires| expires > now)
            })
        }) {
            return Ok(false);
        }
        for id in message_ids {
            if let Some(grant) = held.get_mut(id) {
                grant.expires_at = None;
            }
        }
        Ok(true)
    }

    pub fn restore_expiry(
        &self,
        session_id: &str,
        reservation: &PendingMessageReservation,
        message_ids: &[String],
        now: Instant,
    ) -> Result<(), ReservationError> {
        let expires_at = now
            .checked_add(RESERVATION_TTL)
            .ok_or(ReservationError::Unavailable)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ReservationError::Unavailable)?;
        if let Some(held) = state.by_session.get_mut(session_id) {
            for id in message_ids {
                if let Some(grant) = held
                    .get_mut(id)
                    .filter(|grant| grant.token == reservation.token)
                {
                    grant.expires_at = Some(expires_at);
                }
            }
        }
        Ok(())
    }

    pub fn release(
        &self,
        session_id: &str,
        reservation: &PendingMessageReservation,
        message_ids: &[String],
    ) -> Result<(), ReservationError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ReservationError::Unavailable)?;
        let Some(held) = state.by_session.get_mut(session_id) else {
            return Ok(());
        };
        for id in message_ids {
            if held
                .get(id)
                .is_some_and(|grant| grant.token == reservation.token)
            {
                held.remove(id);
            }
        }
        if held.is_empty() {
            state.by_session.remove(session_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
