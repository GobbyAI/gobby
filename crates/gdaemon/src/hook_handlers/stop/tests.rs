use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::Stop;
    assert_unavailable(kind, stop(&mut event(kind)).await);
    let kind = HookEventType::Interrupt;
    assert_unavailable(kind, interrupt(&mut event(kind)).await);
    let kind = HookEventType::StopFailure;
    assert_unavailable(kind, stop_failure(&mut event(kind)).await);
}
