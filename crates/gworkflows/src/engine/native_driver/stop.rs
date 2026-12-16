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
        self.evaluate_with_optional_stop_analysis(input, Some(host))
    }

    pub(super) fn evaluate_with_optional_stop_analysis<'a>(
        &'a self,
        input: DriverInput<'a>,
        host: Option<StopAnalysisHost<'a>>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let deadline = input.deadline;
            tokio::time::timeout_at(deadline.into(), self.admitted(input, host, None))
                .await
                .unwrap_or(Err(DriverError::DeadlineExceeded))
        })
    }
}
