use super::*;
use crate::hook_handlers::test_support::{assert_unavailable, event};

#[tokio::test]
async fn scaffold_reports_unavailable() {
    let kind = HookEventType::PreCompact;
    assert_unavailable(kind, pre_compact(&mut event(kind)).await);
    let kind = HookEventType::PostCompact;
    assert_unavailable(kind, post_compact(&mut event(kind)).await);
}
