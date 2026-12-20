use gobby_core::route_family::BoxFut;

use super::{CompiledRuleSource, DriverStore, NativeRuleDriver};
use crate::engine::driver::{DriverError, DriverInput, DriverOutcome, StopAnalysisHost};

impl<S: CompiledRuleSource, T: DriverStore> NativeRuleDriver<S, T> {
    /// Evaluate an admitted event with the caller's dormant Stop analysis binding.
    pub fn evaluate_with_stop_analysis<'a>(
        &'a self,
        input: DriverInput<'a>,
        host: StopAnalysisHost<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_delivery(input, None, Some(host), None)
    }
}
