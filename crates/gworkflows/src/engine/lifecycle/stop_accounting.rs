use super::state::{State, count};

const STOP_ATTEMPTS: &str = "stop_attempts";

pub(super) fn charge(state: &mut State, durable_wait: bool) {
    let attempts = state.get(STOP_ATTEMPTS);
    if !durable_wait {
        state.set(STOP_ATTEMPTS, count(attempts).saturating_add(1).into());
    } else if attempts.is_none() {
        state.set(STOP_ATTEMPTS, 0.into());
    }
}
