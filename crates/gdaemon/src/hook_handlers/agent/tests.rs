use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::BeforeAgent;
    assert_unavailable(kind, before_agent(&mut event(kind)).await);
    let kind = HookEventType::AfterAgent;
    assert_unavailable(kind, after_agent(&mut event(kind)).await);
    let kind = HookEventType::SubagentStart;
    assert_unavailable(kind, subagent_start(&mut event(kind)).await);
    let kind = HookEventType::SubagentStop;
    assert_unavailable(kind, subagent_stop(&mut event(kind)).await);
}
