//! Dormant typed delivery for a settled SessionStart continuation.

use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::ComposerRead;

use super::compact_continuation::{Delivery, Effect, Target, TypedDelivery};

/// One read of the admitted session and its current turn.
pub struct TurnState {
    pub status: String,
    pub generation: i64,
    pub has_input_or_approval_wait: bool,
}

/// Whether terminal input may have reached the composer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalWrite {
    Delivered,
    Uncertain,
    Refused,
}

/// Watches the exact continuation prompt for one admitted target and pane.
/// Dropping the receipt retires its registration.
pub trait PromptReceipt: Send + Sync {
    /// Start accepting evidence at the first submit boundary.
    fn arm(&self);

    /// Generation of the admitted matching hook, if one has arrived since arming.
    fn confirmed_generation(&self) -> Option<i64>;
}

/// An acquired composer for the verified local terminal. Dropping it releases the lock.
pub trait ComposerAttempt: Send + Sync {
    fn watch_prompt<'a>(
        &'a self,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>>;
    fn acknowledge_command(&self, command: &'static str) -> BoxFut<'_, Effect<bool>>;
    fn read(&self) -> BoxFut<'_, Effect<ComposerRead>>;
    fn drain(&self, observed: ComposerRead) -> BoxFut<'_, Effect<bool>>;
    fn prove_empty(&self) -> BoxFut<'_, Effect<bool>>;
    fn type_and_submit<'a>(&'a self, prompt: &'a str) -> BoxFut<'a, Effect<TerminalWrite>>;
    fn enter(&self) -> BoxFut<'_, Effect<TerminalWrite>>;
}

/// Both reads recheck the target against the current scoped session and pane binding.
/// A missing or replaced binding returns `None`.
pub trait ContinuationHost: Send + Sync {
    fn turn<'a>(&'a self, target: &'a Target) -> BoxFut<'a, Effect<Option<TurnState>>>;
    fn acquire<'a>(
        &'a self,
        target: &'a Target,
    ) -> BoxFut<'a, Effect<Option<Box<dyn ComposerAttempt + 'a>>>>;
}

pub struct ContinuationDelivery<H> {
    host: H,
}

impl<H: ContinuationHost> ContinuationDelivery<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }
}

impl<H: ContinuationHost> Delivery for ContinuationDelivery<H> {
    fn acknowledge_command<'a>(
        &'a self,
        _target: &'a Target,
        _command: &'static str,
    ) -> BoxFut<'a, Effect<bool>> {
        let _ = &self.host;
        Box::pin(async { Ok(false) })
    }

    fn submit<'a>(
        &'a self,
        _target: &'a Target,
        _prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        Box::pin(async { Ok(TypedDelivery::NotSent) })
    }
}

#[cfg(test)]
mod tests;
