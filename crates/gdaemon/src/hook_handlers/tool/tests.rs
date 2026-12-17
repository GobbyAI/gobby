use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::BeforeTool;
    assert_unavailable(kind, before_tool(&mut event(kind)).await);
    let kind = HookEventType::AfterTool;
    assert_unavailable(kind, after_tool(&mut event(kind)).await);
}
