//! Team reds: admission, spawn scope and naming against in-memory owner ports.

use std::future::Future;
use std::task::{Context, Poll, Waker};

use super::records::TeamBinding;
use super::{TeamError, TeamRefusal, TeamRefusalCode};

mod admission;
mod diagnostics;
mod fixtures;
mod readers;
mod spawn;

/// A call's answer when it returns a binding.
type Bound = Result<TeamBinding, TeamError>;

/// One scripted change to the fixture store.
type Change = fn(&mut fixtures::State);

/// Drive a fixture-backed future. Fixture ports are always ready, so a pending poll is a bug.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("team fixture futures are always ready"),
    }
}

/// The refusal a call must return.
fn refused<T>(code: TeamRefusalCode, message: impl Into<String>) -> Result<T, TeamError> {
    Err(TeamError::Refused(TeamRefusal::new(code, message)))
}

/// The refusal code of a result, without panicking on any other answer.
fn code_of<T>(result: &Result<T, TeamError>) -> Option<TeamRefusalCode> {
    match result {
        Err(TeamError::Refused(refusal)) => Some(refusal.code),
        _ => None,
    }
}
