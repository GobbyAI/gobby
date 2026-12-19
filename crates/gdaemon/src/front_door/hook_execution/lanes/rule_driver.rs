//! The door's rule driver: the bound rule pass, with the door's own refusals around it.

use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};

use super::Lanes;

/// One delivery's rule driver, over the rule pass bound to it.
pub struct DoorRuleDriver<'a> {
    inner: &'a dyn RuleDriver,
}

impl Lanes {
    /// The rule driver one delivery dispatches through, over its bound pass and its rows.
    pub fn rule_driver<'a>(
        &'a self,
        inner: &'a dyn RuleDriver,
        _rows: &'a HookRows<'a>,
    ) -> DoorRuleDriver<'a> {
        DoorRuleDriver { inner }
    }
}

impl RuleDriver for DoorRuleDriver<'_> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.inner.evaluate(input)
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.inner.outcome_snapshot()
    }
}
