//! Submit a staged compact command within one terminal action hold.

use std::future::Future;

use gobby_core::route_family::BoxFut;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    Renewed,
    EffectInFlight,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    Refused,
    Unconfirmed,
    Submitted,
}

/// One held and verified terminal composer. Its guard releases on drop.
/// These operations must check the same live binding and hold before a write.
pub trait CompactComposer: Send + Sync {
    fn renew(&self) -> BoxFut<'_, Renewal>;
    fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool>;
    fn prepare<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool>;
    fn wipe(&self) -> BoxFut<'_, bool>;
    fn submit<'a>(&'a self, command: &'a str, enter_only: bool) -> BoxFut<'a, Submission>;
}

pub async fn submit_compact_command<F>(
    _composer: impl CompactComposer,
    _command: &str,
    _arm_waiter: impl FnOnce() -> F,
) -> Submission
where
    F: Future<Output = bool>,
{
    Submission::Refused
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
